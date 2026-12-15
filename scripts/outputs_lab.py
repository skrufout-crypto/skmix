"""SKMIX end-to-end harness. Binds only loopback, uses synthetic credentials.
Run under Python >=3.10 from the workspace. See docs/encoding_quality.md.
"""
import argparse
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess as sp
import sys
import time

FLAGS = getattr(sp, "CREATE_NO_WINDOW", 0)


def spawn(cmd, env, log):
    with open(log, "wb") as target:
        return sp.Popen(cmd, stdin=sp.DEVNULL, stdout=target, stderr=sp.STDOUT,
                        env=env, creationflags=FLAGS)


def reap(process, grace=3):
    if process is None:
        return
    try:
        process.wait(grace)
    except sp.TimeoutExpired:
        process.kill()
        process.wait(5)


def run(opt):
    d = opt.directory.resolve()
    d.mkdir(parents=True, exist_ok=False)
    env = os.environ.copy()
    secrets_local = [secrets.token_hex(12) for _ in range(3)]
    for key, value in zip(["KEY0", "KEY1", "PASSPHRASE"], secrets_local):
        env["SKMIX_LAB_" + key] = value
    env.update(SKMIX_LAB_PORT=str(opt.port), SKMIX_LAB_PRESET=opt.preset,
               SKMIX_LAB_MODE=opt.mode, SKMIX_LAB_SECONDS=str(opt.seconds),
               SKMIX_LAB_DIR=str(d), SKMIX_LAB_MP4=str(opt.clip.resolve()),
               SKMIX_LAB_RAW=str(opt.raw.resolve()),
               SKMIX_LAB_SENDER="SKMIX Lab " + secrets.token_hex(4))
    children = []

    def start(args, log, child_env=None):
        proc = spawn(args, child_env if child_env is not None else env, d / log)
        children.append(proc)
        return proc

    def receive(index, generation=0):
        name = f"rtmp{index+1}_{generation}"
        url = f"rtmp://127.0.0.1:{opt.port+index}/live/{secrets_local[index]}"
        return start(ff + ["-listen", "1", "-i", url, "-map", "0", "-c", "copy",
                           "-flvflags", "no_duration_filesize", "-flush_packets", "1",
                           "-f", "flv", str(d / (name + ".flv"))], name + ".log")

    def srt():
        state = "caller" if opt.mode == "listener" else "listener"
        url = (f"srt://127.0.0.1:{opt.port+2}?mode={state}&latency=120000&pbkeylen=16"
               f"&passphrase={secrets_local[2]}&timeout=30000000")
        return start(ff + ["-i", url, "-map", "0", "-c", "copy", "-mpegts_copyts", "1",
                           "-flush_packets", "1", "-f", "mpegts", str(d / "receive.ts")], "srt.log")

    ff = ["ffmpeg", "-nostdin", "-loglevel", "quiet", "-hide_banner", "-copyts",
          "-probesize", "256k", "-analyzeduration", "300000"]
    test = [str(opt.exe.resolve()), "--ignored", "--exact", "--nocapture"]
    hold = peer = None
    events = []
    try:
        if opt.mode not in ("clip", "mp4", "mkv", "listener"):
            if opt.mode == "stuck":
                hold = socket.socket()
                hold.bind(("127.0.0.1", opt.port))
                hold.listen(2)
            else:
                r1 = receive(0)
            receive(1)
            if opt.mode != "stuck":
                srt()
        if opt.mode in ("full", "chaos", "smoke"):
            peer = start(test + ["ndi_receive"], "peer.log")
        time.sleep(.5)
        assert all(p.poll() is None for p in children), "check receiver availability"
        engine = start(test + ["broadcast"], "engine.log")
        if opt.resources:
            start([sys.executable, str(opt.resources), str(engine.pid),
                   str(d / "resources.csv"), str(d / "go")], "observer.log")
        before = time.monotonic()
        while not (d / "go").exists() and engine.poll() is None:
            if time.monotonic()-before > 40:
                raise RuntimeError("sender startup timeout")
            time.sleep(.01)
        started = time.monotonic()
        if opt.mode == "listener":
            srt()
        if opt.mode == "chaos" and engine.poll() is None:
            for i, t in enumerate([6, 15, 24], 1):
                while time.monotonic() - started < t and engine.poll() is None:
                    time.sleep(.01)
                if engine.poll() is not None:
                    break
                assert r1.poll() is None, "receiver exited before requested fault"
                when = time.monotonic()
                r1.kill()
                r1.wait(2)
                time.sleep(.26)
                r1 = receive(0, i)
                capture = d / f"rtmp1_{i}.flv"
                while time.monotonic()-when < 7 and engine.poll() is None:
                    if capture.exists() and capture.stat().st_size > 2048:
                        break
                    time.sleep(.01)
                events.append({"at":t, "recovery_ms":round((time.monotonic()-when)*1000,3),
                               "new_receiver_data":capture.exists() and capture.stat().st_size > 2048})
        if opt.kill and engine.poll() is None:
            assert opt.mode in ("mkv", "mp4")
            time.sleep(opt.kill)
            assert engine.poll() is None
            engine.kill()
        code = engine.wait(timeout=opt.seconds+50)
        if peer:
            time.sleep(.45)
            (d / "done").touch()
            reap(peer, 5)
    finally:
        if hold:
            hold.close()
        for p in reversed(children):
            reap(p)
        leaks = 0
        for log in d.glob("*.log"):
            data = log.read_bytes()
            for item in secrets_local:
                leaks += data.count(item.encode())
                data = data.replace(item.encode(), b"[REDACTED]")
            log.write_bytes(data)
        info = dict(mode=opt.mode, seconds=opt.seconds, preset=opt.preset, events=events,
                    kill=opt.kill, secret_matches=leaks, exits=[p.returncode for p in children])
        (d / "run.json").write_text(json.dumps(info, indent=2))
        print(d.name, info, flush=True)
    if leaks or (code and not opt.kill) or (peer and peer.returncode):
        raise SystemExit(1)
    if opt.mode == "chaos" and (len(events) != 3 or any(
            not e["new_receiver_data"] or e["recovery_ms"] > 5000 for e in events)):
        raise SystemExit("RTMP recovery failed")
    if opt.mode in ("cycling", "cycle_shared") and len(list(d.glob("*.mkv"))) != 3:
        raise SystemExit("expected three recording segments")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--clip", type=Path, default=Path(".local/bench5/loop.mp4"))
    parser.add_argument("--raw", type=Path, default=Path(".local/bench6/loop.nv12"))
    parser.add_argument("--resources", type=Path)
    parser.add_argument("--preset", default="p4", choices=["p4", "p7", "p5", "qsv", "medium", "veryfast", "slow", "fast"])
    parser.add_argument("--mode", default="smoke", choices=["smoke", "full", "chaos", "cycling", "cycle_shared",
                        "mkv", "mp4", "clip", "stuck", "listener", "light", "independent", "tls"])
    parser.add_argument("--seconds", type=int, default=15)
    parser.add_argument("--kill", type=int, default=0)
    parser.add_argument("--port", type=int, default=29450)
    run(parser.parse_args())
