"""Loopback-only datagram impairment for scripts/network_lab.py.

Never sets filters, QoS or routing anywhere on the host. A single bound
ephemeral socket relays the test publisher and listener in both directions.
No raw packets, keys or peer addresses are written to the report.
"""
from collections import Counter
import heapq
import json
import os
import random
import select
import socket
import subprocess as sp
import time

HOST = "127.0.0.1"
FLAGS = getattr(sp, "CREATE_NO_WINDOW", 0)


def relay(proc, sock, receiver, loss, outage, duration):
    seed = 907001 + loss * 100 + outage
    rng = random.Random(seed)
    q, metrics = [], Counter()
    delays_us = []
    seen, missed, redelivered = set(), set(), set()
    publisher, origin = None, None
    dials = []
    first_resumed = None
    wall = None
    limit = time.perf_counter() + duration + 12
    while proc.poll() is None:
        now = time.perf_counter()
        if now > limit:
            raise TimeoutError("SRT lab worker did not exit")
        while q and q[0][0] <= now:
            target, _, data, dest, added, impaired = heapq.heappop(q)
            sock.sendto(data, dest)
            sent = time.perf_counter()
            if impaired:
                delays_us.append(round((sent - added) * 1e6))
            if dest == receiver and data[:4] in missed:
                redelivered.add(data[:4])
            metrics["max_relay_overshoot_us"] = max(metrics["max_relay_overshoot_us"],
                                                     round((sent - target) * 1e6))
        wait = 0.005 if not q else min(0.005, max(0, q[0][0] - now))
        if not select.select([sock], [], [], wait)[0]:
            continue
        try:
            data, src = sock.recvfrom(65536)
        except (ConnectionResetError, ConnectionRefusedError):
            continue
        if src[0] != HOST or len(data) < 16:
            continue
        upstream = src == receiver
        if not upstream:
            if origin is not None and src != publisher:
                dials.append(round(now-origin, 4))
            publisher = src
        if publisher is None:
            continue
        dest = publisher if upstream else receiver
        now = time.perf_counter()
        is_media = not upstream and not data[0] & 0x80
        # perf_counter uses QPC on Windows. The wall timestamp only joins
        # this relay to the independent Rust observer for recovery estimates.
        if origin is None and is_media:
            origin = now
            wall = time.time_ns() // 1000
        elapsed = now - origin if origin is not None else -1
        metrics["datagrams"] += 1
        if outage and 8 <= elapsed < 8 + outage:
            metrics["blackout_packets"] += 1
            continue
        delay = 0.0
        impaired = bool(loss and 4 <= elapsed < duration - 6)
        drop = False
        if impaired:
            metrics["exposed"] += 1
            drop = rng.random() < loss / 100
            # Nominal one-way delay 20 ms, jitter uniform +/-20 ms per
            # datagram, including ACK/NAK and retries in the reverse path.
            delay = rng.uniform(0, 0.040)
            metrics["discarded"] += int(drop)
            if is_media:
                metrics["media_exposed"] += 1
                metrics["media_dropped"] += int(drop)
        if is_media:
            if outage and first_resumed is None and elapsed >= 8 + outage:
                first_resumed = round(elapsed, 4)
            seq = data[:4]  # SRT data sequence; count unique first-send gaps
            if seq not in seen:
                seen.add(seq)
                if drop:
                    missed.add(seq)
        if drop:
            continue
        heapq.heappush(q, (now + delay, metrics["datagrams"], data, dest, now, impaired))
        if len(q) > 2048:
            raise RuntimeError("local relay saturated")
    assert wall is not None
    if delays_us:
        delays_us.sort()
        for p in (1, 50, 95, 99):
            metrics[f"actual_delay_p{p}_us"] = delays_us[p * len(delays_us) // 100]
    return dict(metrics, seed=seed, new_dial_s=dials, resumed_s=first_resumed, first_send_lost=len(missed),
                retransmitted_through_relay=len(redelivered),
                origin_us=wall, outage_s=outage, loss_percent=loss)


def track(frames, kind, after):
    step = 1500 if kind == "v" else 1920
    f = [x for x in frames if x[1] == kind and x[0] >= after]
    assert len(f) >= 20
    # Compare PTS to elapsed source media time, not the last observed packet
    # in the opposite lane. A slow poller's skipped slot does not shift phase.
    residual = [(x[2] - f[0][2]) - (x[3] - f[0][3]) * step for x in f]
    return dict(observed=len(f), worst_phase_ticks=max(map(abs, residual)),
                end_phase_ticks=residual[-1],
                nonmonotone=sum(a[2] >= b[2] for a, b in zip(f, f[1:])),
                pts_discontinuities=sum(a != b for a, b in zip(residual, residual[1:])),
                missed_slots=f[-1][3] - f[0][3] + 1 - len(f),
                first_after_ms=round((f[0][0] - after) / 1000, 3),
                first_pts=f[0][2], last_pts=f[-1][2])


def analyse(info, data, password):
    assert password not in data
    rows = [json.loads(line) for line in data.splitlines() if line.startswith("{")]
    tx = [r for r in rows if "tx" in r]
    rx = [r for r in rows if "rx" in r]
    epoch = next(r["epoch_us"] for r in rows if "epoch_us" in r)
    scene = next(r for r in rows if "frames" in r)
    frames = scene.pop("frames")
    end = next(r for r in rows if "tx_video" in r)
    begin = info["origin_us"] - epoch
    outage = info["outage_s"]
    restored = begin + (8 + outage) * 1_000_000 if outage else 0
    v, a = track(frames, "v", restored), track(frames, "a", restored)
    if outage:
        assert any(not r["live"] and begin + 8e6 < r["rx"] < restored for r in rx)
        assert any(r["live"] and r["rx"] > restored for r in rx)
        assert end["retries"] > 0
    assert end["in_use"] == v["nonmonotone"] == a["nonmonotone"] == 0
    assert rx[-1]["live"] and rx[-1]["packets"] > 0
    # With no B-frames the first nonnegative AAC timestamp can be almost
    # one AAC frame later than the initial IDR. Measure that offset separately.
    offset_ms = round((a["first_pts"] - v["first_pts"]) / 90, 4)
    return dict(relay=info, sender=tx[-1], receiver=rx[-1], final=end,
                video=v, audio=a, observer=scene, first_audio_minus_video_ms=offset_ms,
                av_phase_drift_ms=round((v["end_phase_ticks"] - a["end_phase_ticks"]) / 90, 4),
                rx_max_rtt_ms=round(max(r["rtt"] for r in rx), 3),
                rx_lost_signal=any(not r["live"] and r["rx"] > begin + 4e6 for r in rx))


def srt(opts, password):
    for loss, outage in [(1, 0), (3, 0), (5, 0), (0, 5), (0, 15)]:
        label = f"loss{loss}-outage{outage}"
        seconds = 40
        path = opts.work / (label + ".log")
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.bind((HOST, 0))
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
                probe.bind((HOST, 0))
                receiver = probe.getsockname()
            args = [opts.binary, "srt", opts.work, str(seconds), str(sock.getsockname()[1]),
                    str(receiver[1]), "250"]
            env = dict(os.environ, SKMIX_LAB_PASSPHRASE=password)
            with path.open("xb") as log:
                proc = sp.Popen(args, env=env, stdout=log, stderr=sp.STDOUT, creationflags=FLAGS)
                try:
                    info = relay(proc, sock, receiver, loss, outage, seconds)
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
            assert proc.returncode == 0
        path.with_suffix(".relay.json").write_text(json.dumps(info, indent=2), encoding="utf-8")
        result = analyse(info, path.read_text(encoding="utf-8", errors="replace"), password)
        print(label, json.dumps(result), flush=True)
        (opts.work / (label + ".json")).write_text(json.dumps(result, indent=2), encoding="utf-8")
