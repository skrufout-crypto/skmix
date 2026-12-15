"""Measure real frames from a light/independent run. Use the same raw clip as outputs_lab.py."""
import argparse
import csv
import json
import os
from pathlib import Path
import re
import statistics
import subprocess as sp


def compare(path, raw, frames):
    # Reject gaps instead of concealing lost frames by duplicating the previous
    # picture. This is a pixel comparison after the separate cadence check.
    graph = (
        "[0:v]settb=1/60,setpts=N,format=yuv420p,split[r1][r2];"
        "[1:v]settb=1/60,setpts=N,format=yuv420p,split[d1][d2];"
        "[d1][r1]ssim=shortest=1[o];[d2][r2]psnr=shortest=1[p]"
    )
    args = ["ffmpeg", "-nostdin", "-hide_banner", "-nostats", "-filter_complex_threads", "4",
            "-stream_loop", "-1", "-f", "rawvideo", "-pixel_format", "nv12",
            "-video_size", "1920x1080", "-framerate", "60", "-i", str(raw),
            "-i", str(path), "-filter_complex", graph, "-map", "[o]", "-map", "[p]",
            "-f", "null", "-"]
    run = sp.run(args, stdout=sp.DEVNULL, stderr=sp.PIPE, check=True, text=True,
                 creationflags=getattr(sp, "CREATE_NO_WINDOW", 0))
    n = int(re.findall(r"frame=\s*(\d+)", run.stderr)[-1])
    if n != frames:
        raise ValueError(f"{n} of {frames} compared, check source and cadence")
    return dict(ssim=float(re.search(r"SSIM .*?All:([\d.]+)", run.stderr).group(1)),
                psnr_db=float(re.search(r"PSNR .*?average:([\d.]+)", run.stderr).group(1)),
                frames=n)


def measure(directory, raw):
    data = json.loads((directory / "result.json").read_text())
    run = json.loads((directory / "run.json").read_text())
    if run["mode"] not in ("light", "independent"):
        raise ValueError("the reference is valid only for light and independent runs")
    info = data["outputs"]
    archive = run["mode"] == "independent"
    name = "rtmp1_0.flv" if archive else info["rec"]["path"]
    n = run["seconds"] * 60
    if not (data["source"]["video"] == info["stream"]["video"] == n
            and info["rtmp1" if archive else "rec"]["video"] == n):
        raise ValueError("missing frames, frame-index comparison would not be valid")
    result = compare(directory / name, raw, n)
    resources = directory / "resources.csv"
    if resources.exists():
        with resources.open(newline="") as f:
            rows = [r for r in csv.DictReader(f) if 5 < int(r["second"]) <= run["seconds"]]
        for field in ("cpu_pct", "gpu_pct", "encoder_pct", "cycles_per_second"):
            if rows and field in rows[0]:
                result[field] = round(statistics.mean(float(r[field]) for r in rows), 4)
        result["samples"] = len(rows)
        result["cpus"] = os.cpu_count()
    result.update(preset=run["preset"], mode=run["mode"], file=name)
    (directory / "quality.json").write_text(json.dumps(result, indent=2))
    print(directory.name, result, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--raw", required=True, type=Path)
    parser.add_argument("directory", nargs="+", type=Path)
    opts = parser.parse_args()
    for folder in opts.directory:
        measure(folder, opts.raw)
