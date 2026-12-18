"""Opt-in loopback network bench. No hardware ports or external receivers.

cargo build --locked --release -p outputs --features srt --example network_bench
python scripts/network_lab.py rtmp --work .local/rtmp-new
python scripts/network_lab.py srt --work .local/srt-new

Run from the workspace root with ffmpeg, ffprobe and openssl on PATH.
--work must be a NEW folder. All raw local data stays there.
"""
import argparse
import asyncio
import json
import os
from pathlib import Path
import re
import secrets
import socket
import ssl
import struct
import subprocess as sp
import tempfile
import time

HOST = "127.0.0.1"
FLAGS = getattr(sp, "CREATE_NO_WINDOW", 0)


def checked(*cmd):
    return sp.run(cmd, check=True, stdout=sp.PIPE, stderr=sp.PIPE, creationflags=FLAGS).stdout


def write_units(path, units):
    with path.open("xb") as f:
        for unit in units:
            f.write(struct.pack("<I", len(unit)))
            f.write(unit)


def fixture(work):
    """Eight seconds, 480 V and 375 AAC frames, both exactly 720000 ticks."""
    video, audio = work / "test.h264", work / "tone.aac"
    pre = ["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i"]
    checked(*pre, "testsrc2=s=1920x1080:r=60", "-frames:v", "480",
            "-c:v", "libx264", "-threads", "3", "-preset", "veryfast",
            "-profile:v", "high", "-bf", "0", "-g", "60", "-keyint_min", "60",
            "-b:v", "8M", "-maxrate", "8M", "-bufsize", "16M",
            "-x264-params", "nal-hrd=cbr:aud=1:scenecut=0:repeat-headers=1",
            "-f", "h264", video)
    checked(*pre, "sine=frequency=1000:sample_rate=48000:duration=8", "-ac", "2",
            "-c:a", "aac", "-b:a", "192k", "-f", "adts", audio)
    v = video.read_bytes()
    aus = [m.start() for m in re.finditer(rb"\x00\x00\x00\x01\x09", v)]
    assert len(aus) == 480 and aus[0] == 0
    frames = [v[p:q] for p, q in zip(aus, aus[1:] + [len(v)])]
    headers = [x for x in re.split(rb"\x00\x00\x00?\x01", frames[0])
               if x and x[0] & 31 in (7, 8)]
    assert len(headers) == 2
    write_units(work / "video.bin", [b"".join(b"\0\0\0\1" + x for x in headers)] + frames)
    data = audio.read_bytes()
    i, blocks = 0, []
    while i < len(data):
        assert data[i:i+2] == b"\xff\xf1"
        length = (int.from_bytes(data[i+3:i+6], "big") >> 5) & 8191
        assert length > 7 and i + length <= len(data)
        blocks.append(data[i+7:i+length])
        i += length
    assert len(blocks) == 376  # drop one AAC priming packet
    write_units(work / "audio.bin", blocks[1:])


def listen_socket(kind):
    s = socket.socket(socket.AF_INET, kind)
    s.bind((HOST, 0))
    return s


def receiver(work, label, port):
    # A private synthetic publish path. No access tokens are passed to FFmpeg.
    with (work / f"{label}.err").open("xb") as err:
        return sp.Popen(["ffmpeg", "-nostdin", "-v", "error", "-listen", "1",
                         "-i", f"rtmp://{HOST}:{port}/live/probe",
                         "-c", "copy", "-f", "flv", work / f"{label}.flv"],
                        stderr=err, stdout=sp.DEVNULL, creationflags=FLAGS)


def inspect(path):
    streams = json.loads(checked("ffprobe", "-v", "error", "-count_packets",
                                "-show_streams", "-of", "json", path))["streams"]
    counts = {s["codec_name"]: int(s["nb_read_packets"]) for s in streams}
    # Stream timing is checked against every packet, not FLV duration metadata.
    expected = [1500, 1920]
    ticks = [0, 0]
    observed = [0, 0]
    max_error = [0, 0]
    lines = checked("ffprobe", "-v", "error", "-show_entries", "packet=stream_index,pts,dts",
                    "-of", "csv=p=0", path)
    for line in lines.splitlines():
        stream, ms, dts = map(int, line.split(b","))
        assert ms == dts  # no B-frames in this fixture
        i = 0 if streams[stream]["codec_type"] == "video" else 1
        max_error[i] = max(max_error[i], abs(ms * 90 - ticks[i]))
        ticks[i] += expected[i]
        observed[i] += 1
    assert [counts["h264"], counts["aac"]] == observed
    return dict(counts=counts, bytes=path.stat().st_size,
                max_pts_error_ms=[round(t / 90, 4) for t in max_error],
                av_duration_diff_ms=round((ticks[0] - ticks[1]) / 90, 4))


async def relay(src, dst, facts, key):
    facts[key] = 0
    try:
        while chunk := await src.read(65536):
            dst.write(chunk)
            await dst.drain()
            facts[key] += len(chunk)
    finally:
        dst.close()


async def rtmp(opts):
    work = opts.work
    tls_secs = min(opts.seconds, opts.tls_seconds)
    facts = {}
    finished = asyncio.Event()
    a, b = [listen_socket(socket.SOCK_STREAM) for _ in range(2)]
    plain, backend = a.getsockname()[1], b.getsockname()[1]
    a.close()
    b.close()

    async def proxy(src, dst):
        try:
            facts["cipher"], facts["protocol"], _ = dst.get_extra_info("cipher")
            r, w = await asyncio.open_connection(HOST, backend)
            results = await asyncio.gather(relay(src, w, facts, "in"), relay(r, dst, facts, "out"),
                                           return_exceptions=True)
            facts["relay_errors"] = [type(x).__name__ for x in results if x is not None]
        finally:
            finished.set()

    with tempfile.TemporaryDirectory(prefix="skmix-network-") as tmp:
        key, cert = Path(tmp) / "local.key", Path(tmp) / "local.crt"
        checked(opts.openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                "-keyout", key, "-out", cert, "-subj", "/CN=localhost",
                "-addext", "subjectAltName=IP:127.0.0.1")
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.minimum_version = ssl.TLSVersion.TLSv1_3
        ctx.load_cert_chain(cert, key)
        async with await asyncio.start_server(proxy, HOST, 0, ssl=ctx) as server:
            tls = server.sockets[0].getsockname()[1]
            sinks = []
            try:
                sinks.append(receiver(work, "rtmp", plain))
                sinks.append(receiver(work, "rtmps", backend))
                await asyncio.sleep(0.7)
                assert all(p.poll() is None for p in sinks)
                env = dict(os.environ, SKMIX_RTMPS_CA_FILE=str(cert))
                args = [opts.binary, "rtmp", work, str(opts.seconds), str(plain), str(tls), str(tls_secs)]
                now = time.monotonic()
                with (work / "tx.log").open("xb") as log:
                    tx = await asyncio.create_subprocess_exec(*args, env=env, stdout=log,
                                                              stderr=log, creationflags=FLAGS)
                    try:
                        rc = await asyncio.wait_for(tx.wait(), opts.seconds + 25)
                        if rc != 0:
                            raise RuntimeError(f"Publisher exited with {rc}, see tx.log")
                    finally:
                        if tx.returncode is None:
                            tx.kill()
                            await tx.wait()
                facts["sender_wall_s"] = round(time.monotonic() - now, 3)
                await asyncio.wait_for(finished.wait(), 5)
                for p in sinks:
                    p.wait(timeout=10)
                assert facts.get("protocol") == "TLSv1.3" and not facts["relay_errors"]
            finally:
                for p in sinks:
                    if p.poll() is None:
                        p.kill()
                        p.wait()
    for label, seconds in [("rtmp", opts.seconds), ("rtmps", tls_secs)]:
        facts[label] = info = inspect(work / f"{label}.flv")
        assert info["counts"] == {"h264": 60 * seconds, "aac": 375 * seconds // 8}
        assert max(info["max_pts_error_ms"]) <= 1
    result = json.dumps(facts, indent=2)
    (work / "received.json").write_text(result, encoding="utf-8")
    print(result, flush=True)


def main():
    if not __debug__:
        raise RuntimeError("Run without -O so packet and timing checks are active")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["rtmp", "srt"])
    parser.add_argument("--work", type=Path, required=True)
    default = "network_bench.exe" if os.name == "nt" else "network_bench"
    parser.add_argument("--binary", type=Path, default=Path("target/release/examples") / default)
    parser.add_argument("--seconds", type=int, default=1800)
    parser.add_argument("--tls-seconds", type=int, default=608)
    parser.add_argument("--openssl", default="openssl")
    opts = parser.parse_args()
    if not opts.binary.is_file():
        parser.error("Build the example first or pass --binary PATH")
    opts.work.mkdir(parents=True, exist_ok=False)
    opts.work = opts.work.resolve()
    opts.binary = opts.binary.resolve()
    fixture(opts.work)
    if opts.mode == "rtmp":
        if not all(0 < t <= 86400 and t % 8 == 0 for t in (opts.seconds, opts.tls_seconds)):
            parser.error("Use positive multiples of 8 seconds, at most 24 hours")
        asyncio.run(rtmp(opts))
    else:
        from srt_impair import srt
        srt(opts, secrets.token_hex(12))


if __name__ == "__main__":
    main()
