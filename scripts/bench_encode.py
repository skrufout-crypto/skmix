"""SKMIX end-to-end video test. See docs/encoding_quality.md for the method."""
import argparse
import csv
import hashlib
import itertools
import json
import os
from pathlib import Path
import queue
import random
import re
import subprocess as sp
import threading
import time

FRAME_BYTES = 1920 * 1080 * 3 // 2
FRAMES = 360
WARMUP = 120
CLIPS = ("crowd", "type", "grain")
PROFILES = (("Nvenc", "p4"), ("Nvenc", "p7"), ("Qsv", None),
            ("X264", "veryfast"), ("X264", "medium"), ("Amf", None))
MODES = ("Low", "Balanced", "MaxQuality")
VMAF = "libvmaf=n_threads=4:log_fmt=json:log_path=vmaf.json:shortest=1"


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def write_csv(path, rows):
    with path.open("w", newline="", encoding="utf-8") as file:
        writer = csv.DictWriter(file, fieldnames=rows[0].keys())
        writer.writeheader()
        writer.writerows(rows)


def lines(path):
    with path.open(encoding="utf-8") as file:
        return list(csv.DictReader(file))


def check(condition, message):
    if not condition:
        raise ValueError(message)


def raw(path):
    return ["-f", "rawvideo", "-pixel_format", "nv12", "-video_size", "1920x1080",
            "-framerate", "60", "-i", path]


def prepare(root, y4m, font):
    """Use one real public motion sample, small score digits and temporal noise."""
    check(font.is_file(), f"missing monospace font {font}")
    base = ["ffmpeg", "-v", "error", "-nostdin", "-threads", "2", "-filter_threads", "1"]
    output = ["-frames:v", str(FRAMES), "-pix_fmt", "nv12", "-f", "rawvideo"]
    # Keep the original six seconds of motion at 50p. Do not speed up the runners.
    sp.run([*base, "-i", y4m, "-vf", "fps=60", *output, "crowd.nv12"], cwd=root, check=True)
    family = font.as_posix().replace(":", "\\:")
    draw = [f"drawtext=fontfile='{family}':text='SPLIT  /  LANE   50 m   100 m   150 m   200 m'"
            f":fontcolor=0x70edc8:fontsize=36:x=64:y=30"]
    for i in range(32):
        color = "0xf9fcff" if i % 2 == 0 else "0xffd571"
        data = "   ".join(f"{(i * 13 + n * 37) % 97:02d}.{(i + n * 19) % 61:02d}"
                          for n in range(12))
        draw.append(f"drawtext=fontfile='{family}':text='{i+1:02d}   {data}'"
                    f":fontcolor={color}:fontsize={14+i%14}:x=65:y={98+i*30}")
    sp.run([*base, "-f", "lavfi", "-i", "color=0x12283e:s=1920x1080:r=60",
            "-vf", ",".join(draw), "-frames:v", "1", "-pix_fmt", "nv12",
            "-f", "rawvideo", "board.nv12"], cwd=root, check=True)
    first = (root / "board.nv12").read_bytes()
    with (root / "type.nv12").open("xb") as file:
        for _ in range(FRAMES):
            file.write(first)
    sp.run([*base, *raw("type.nv12"), "-vf", "format=yuv420p,noise=alls=14:allf=t+u:all_seed=137",
            *output, "grain.nv12"], cwd=root, check=True)
    for name in CLIPS:
        path = root / (name + ".nv12")
        check(path.stat().st_size == FRAMES * FRAME_BYTES, "incomplete clip")
        print(name, sha(path))


def measured_process(command, path):
    from bench_encode_counters import Counters, cpu_reference
    ncpu, mhz = cpu_reference()
    with (path / "log.txt").open("w") as log, sp.Popen(
            command, stdout=sp.PIPE, stderr=log, stdin=sp.PIPE, text=True,
            creationflags=sp.BELOW_NORMAL_PRIORITY_CLASS) as proc:
        pipe = queue.Queue()

        def reader():
            for line in proc.stdout:
                pipe.put(line.strip())
            pipe.put(None)

        threading.Thread(target=reader, daemon=True).start()

        def go():
            proc.stdin.write("go\n")
            proc.stdin.flush()

        try:
            check(pipe.get(timeout=90) == "ready", f"startup failed at {path}")
            counter = Counters(proc.pid)
            try:
                samples = []
                errors = []
                def observe():
                    try:
                        samples.append(counter.gpu())
                    except (OSError, RuntimeError) as error:
                        # Windows removes DX12 counters during software encoder
                        # drain and can rebuild wildcard lists at any time.
                        # Absent data is not a zero-utilization sample.
                        errors.append(str(error))
                start, first, before = counter.usage()
                go()
                for second in range(1, 91):
                    try:
                        result = pipe.get(timeout=max(0, start + second - time.perf_counter()))
                    except queue.Empty:
                        observe()
                    else:
                        stop, last, after = counter.usage()
                        check(result == "done", f"worker failed at {path}")
                        if stop - counter.previous > .05:
                            observe()
                        break
                else:
                    raise TimeoutError("run exceeded 90 s")
            finally:
                counter.close()
            go()
            pressure, depth = map(int, pipe.get(timeout=60).split())
            check(proc.wait(timeout=60) == 0, "benchmark exited abnormally")
        except BaseException:
            proc.kill()
            raise
    seconds, cycles = stop - start, last - first
    check(seconds > 0 and cycles > 0 and samples, "missing counters")
    write_csv(path / "gpu.csv", samples)
    engines = {}
    total = sum(row["span_s"] for row in samples)
    if errors:
        (path / "counter_gaps.txt").write_text("\n".join(errors))
    check(total >= seconds * .70, "insufficient GPU counter coverage")
    for key in ("3d", "encode", "decode"):
        check(any(key in row["supported"].split("|") for row in samples),
              "Missing GPU Engine " + key)
        engines["gpu_" + key + "_pct"] = round(
            sum(row["gpu_" + key] * row["span_s"] for row in samples) / total, 5)
        engines["gpu_other_" + key + "_peak_pct"] = round(
            max(row["other_" + key] for row in samples), 5)
    peak = max(row["other_any"] for row in samples)
    return dict(seconds=round(seconds, 6), priority="BelowNormal", logical_processors=ncpu,
                reference_mhz=mhz,
                cpu_cycles=cycles, cpu_cycle_pct=round(100 * cycles / (seconds * ncpu * mhz * 1e6), 5),
                cpu_time_pct=round(100 * (after - before) / (seconds * ncpu), 5),
                **engines, gpu_other_peak_pct=round(peak, 5), noisy=int(peak > 0),
                gpu_samples=len(samples), full_queue_events=pressure, max_queue=depth)


def bitrate(path, ticks):
    """Include filler in both rates, and show its share in the scoring interval."""
    data = (path / "video.h264").read_bytes()
    cursor = len(data) - sum(int(x["size"]) for x in ticks)
    check(cursor > 0, "missing H.264 extradata")
    scored, filler = 0, 0
    for row in ticks:
        size = int(row["size"])
        if int(row["frame"]) >= WARMUP:
            scored += size
            packet = data[cursor:cursor + size]
            # Annex B filler_data NAL units (type 12), including start code.
            filler += sum(len(x) for x in re.findall(
                rb"\x00?\x00\x00\x01\x0c\xff*\x80", packet))
        cursor += size
    check(cursor == len(data), "packet log and stream disagree")
    n = len(ticks) - WARMUP
    to_kbps = 8 * 60 / 1000
    return dict(actual_kbps=round(len(data) * to_kbps / len(ticks), 3),
                quality_kbps=round(scored * to_kbps / n, 3),
                quality_filler_kbps=round(filler * to_kbps / n, 3), quality_frames=n)


def execute(exe, path, source, backend, preset, mode, trial):
    path.mkdir()
    check(source.stat().st_size == FRAMES * FRAME_BYTES, "unexpected clip length")
    profile = dict(backend=backend, rate_control="Cbr", bitrate_kbps=8000, keyint_sec=2,
                   max_bitrate_kbps=8000, vbv_buffer_kbps=16000)
    if preset:
        profile["preset"] = preset
    settings = dict(stream=profile, latency_preset=mode, recording_mode="SameAsStream")
    cfg = path / "profile.json"
    cfg.write_text(json.dumps(settings))
    info = measured_process([exe, source, cfg, path], path)
    ticks = lines(path / "frames.csv")
    frames = source.stat().st_size // FRAME_BYTES
    check(frames == FRAMES, "unexpected clip length")
    check(sorted(int(x["frame"]) for x in ticks) == list(range(frames)), "frame set mismatch")
    info["cycles_per_frame"] = round(info["cpu_cycles"] / frames)
    info["missed"] = sum(int(x["missed"]) for x in ticks)
    info["frames"] = frames
    info.update(bitrate(path, ticks))
    for field in ("ingress", "tick"):
        delays = sorted(int(r[field + "_us"]) for r in ticks)
        for pct in (50, 95, 99, 100):
            tag = f"p{pct}" if pct != 100 else "max"
            info[field + "_" + tag + "_ms"] = delays[(frames * pct - 1) // 100] / 1000
    idx = MODES.index(mode)
    actual = preset or (("veryfast", "fast", "medium") if backend == "Qsv"
                        else ("speed", "balanced", "quality"))[idx]
    report = dict(backend=backend, mode=mode, preset=actual, scene=source.stem, trial=trial,
                  target_kbps=8000, **info, h264_sha256=sha(path / "video.h264"))
    (path / "run.json").write_text(json.dumps(report, indent=2))
    print(path.name, info["ingress_p99_ms"], info["missed"], info["actual_kbps"],
          info["cpu_cycle_pct"], info["gpu_encode_pct"], flush=True)


def capture(args):
    with (args.root / "probe.log").open("w") as log:
        available = sp.check_output([args.exe, "--probe"], stderr=log, timeout=90, text=True)
    print("available", available.strip(), flush=True)
    enabled = [row for row in PROFILES if row[0] in available]
    check(enabled, "No usable H.264 backend")
    sources = {name: sha(args.root / (name + ".nv12")) for name in CLIPS}
    sources["exe"] = sha(args.exe)
    manifest = args.root / "sources.json"
    probe = args.root / "available.txt"
    if manifest.exists():
        check(args.resume, "use a new directory or --resume")
        check(json.loads(manifest.read_text()) == sources, "source or executable changed")
        check(probe.read_text() == available, "available codecs changed")
    else:
        probe.write_text(available)
        manifest.write_text(json.dumps(sources, indent=2))
    order = random.Random(20261216)
    for trial in range(1, 4):
        cases = list(itertools.product(enabled, MODES, CLIPS))
        order.shuffle(cases)
        for (backend, preset), mode, scene in cases:
            path = args.root / f"{trial}-{backend}-{preset or 'auto'}-{mode}-{scene}"
            if args.resume:
                # A partially written attempt stays in place for investigation.
                attempt = 1
                while path.exists() and not (path / "run.json").is_file():
                    attempt += 1
                    path = args.root / f"{trial}-{backend}-{preset or 'auto'}-{mode}-{scene}-{attempt}"
                if (path / "run.json").is_file():
                    continue
            execute(args.exe, path, args.root / (scene + ".nv12"), backend, preset, mode, trial)


def score(path, ref, vmaf):
    n = 3 if vmaf else 2
    filters = [
        f"[{i}:v]trim=start_frame={WARMUP},settb=AVTB,setpts=N/(60*TB),format=yuv420p,split={n}" +
        "".join(f"[{label}{k}]" for k in range(n)) for i, label in enumerate("dr")]
    metrics = ["ssim=stats_file=ssim.txt:shortest=1", "psnr=stats_file=psnr.txt:shortest=1"]
    if vmaf:
        metrics.append(VMAF)
    filters.extend(f"[d{i}][r{i}]{metric}[out{i}]" for i, metric in enumerate(metrics))
    maps = [arg for i in range(n) for arg in ("-map", f"[out{i}]")]
    cmd = ["ffmpeg", "-nostdin", "-xerror", "-nostats", "-threads", "3", "-r", "60",
           "-i", "video.h264", *raw(ref), "-filter_complex_threads", "2",
           "-filter_complex", ";".join(filters), *maps, "-f", "null", "-"]
    flags = sp.BELOW_NORMAL_PRIORITY_CLASS if os.name == "nt" else 0
    log = sp.run(cmd, check=True, cwd=path, stderr=sp.PIPE, text=True, creationflags=flags).stderr
    (path / "score.log").write_text(log)
    frames = ref.stat().st_size // FRAME_BYTES - WARMUP
    probe = json.loads(sp.check_output([
        "ffprobe", "-v", "error", "-count_frames", "-threads", "2", "-select_streams", "v:0",
        "-show_entries", "stream=codec_name,width,height,color_space,color_range,nb_read_frames,has_b_frames",
        "-of", "json", path / "video.h264"
    ]))["streams"][0]
    check((probe["width"], probe["height"], probe["codec_name"]) == (1920, 1080, "h264"), "format")
    check(int(probe["nb_read_frames"]) == frames + WARMUP, "incorrect decoded frame count")
    (path / "probe.json").write_text(json.dumps(probe))
    for name in ("ssim.txt", "psnr.txt"):
        check(len((path / name).read_text().splitlines()) == frames, "incomplete comparison")
    result = dict(ssim=float(re.search(r"SSIM Y:.* All:([\d.]+)", log)[1]),
                  psnr_db=float(re.search(r"PSNR y:.* average:([\d.]+)", log)[1]), vmaf="")
    if vmaf:
        data = json.loads((path / "vmaf.json").read_text())
        check(len(data["frames"]) == frames, "incomplete VMAF")
        result["vmaf"] = data["pooled_metrics"]["vmaf"]["mean"]
    return result


def compare(args):
    has_vmaf = "libvmaf" in sp.check_output(["ffmpeg", "-v", "quiet", "-filters"], text=True)
    revision = sp.check_output(["ffmpeg", "-version"], text=True).splitlines()[0]
    hashes = {name: sha(args.root / (name + ".nv12")) for name in CLIPS}
    sources = json.loads((args.root / "sources.json").read_text())
    check(all(hashes[key] == sources[key] for key in CLIPS), "reference changed after capture")
    rows, cache = [], {}
    for file in sorted(args.root.glob("[123]-*/run.json")):
        row = json.loads(file.read_text())
        directory = file.parent
        row["gpu_coverage_s"] = round(sum(float(x["span_s"]) for x in lines(directory / "gpu.csv")), 5)
        row["gpu_unobserved_s"] = round(max(0, row["seconds"] - row["gpu_coverage_s"]), 5)
        digest = row["h264_sha256"]
        check(digest == sha(directory / "video.h264"), "changed bitstream")
        key = (digest, hashes[row["scene"]], revision, WARMUP, VMAF if has_vmaf else "")
        saved = directory / "metrics.json"
        if args.resume and saved.exists():
            previous = json.loads(saved.read_text())
            if previous["key"] == list(key):
                cache[key] = previous["values"]
        if key not in cache:
            cache[key] = score(directory, args.root / (row["scene"] + ".nv12"), has_vmaf)
        saved.write_text(json.dumps({"key": key, "values": cache[key]}))
        rows.append(dict(**row, **cache[key], source_sha256=key[1], exe_sha256=sources["exe"]))
        print(len(rows), directory.name, cache[key], flush=True)
    available = (args.root / "available.txt").read_text()
    expected = {(backend, preset, mode, scene, trial)
                for backend, preset in PROFILES if backend in available
                for mode in MODES for scene in CLIPS for trial in (1, 2, 3)}
    seen = {(r["backend"], r["preset"] if r["backend"] in ("Nvenc", "X264") else None,
             r["mode"], r["scene"], r["trial"]) for r in rows}
    check(expected == seen and len(rows) == len(expected), "incomplete matrix")
    write_csv(args.csv, rows)


def parse():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("mode", choices=["prepare", "capture", "compare"])
    cli.add_argument("root", type=Path)
    cli.add_argument("--y4m", type=Path)
    cli.add_argument("--font", type=Path, default=Path("C:/Windows/Fonts/consola.ttf"))
    cli.add_argument("--exe", type=Path, default=Path("target/release/examples/encode_bench.exe"))
    cli.add_argument("--csv", type=Path, default=Path("encoder_latency_quality.csv"))
    cli.add_argument("--resume", action="store_true")
    args = cli.parse_args()
    args.root = args.root.resolve()
    args.root.mkdir(parents=True, exist_ok=True)
    if args.mode == "prepare":
        check(args.y4m and args.y4m.is_file(), "provide CrowdRun via --y4m")
        prepare(args.root, args.y4m.resolve(), args.font.resolve())
    elif args.mode == "capture":
        check(os.name == "nt", "capture requires Windows 11 GPU Engine counters")
        args.exe = args.exe.resolve()
        capture(args)
    else:
        compare(args)


if __name__ == "__main__":
    parse()
