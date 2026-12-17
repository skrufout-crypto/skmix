"""Compare a received 1080p50/25 recording with the original ice_reference.py clip.

The primary (distorted) input drives all three FFmpeg filters. Each received
picture is compared to its own decoded source ID. Repeated pictures are scored
again, missing pictures are counted separately and never invented. For Blend,
compare against the first source picture of the pair, not a pre-blurred source.

Example:
  python scripts/ice_quality.py --reference ice.mp4 --candidate received.flv \
    --mode blend --out results --ffmpeg ffmpeg --name nv4

Requires NumPy and FFmpeg with libvmaf, SSIM, PSNR and a sibling ffprobe.
"""
import argparse
from collections import Counter
import csv
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess

import numpy as np


# Frame 500 catches player 46 moving about 16 pixels per tick. The scoreboard
# and the gradient panel are stationary throughout the test. Units are pixels.
CROPS = (
    ("motion", 500, "192:108:790:584"),
    ("text", 1500, "192:108:426:32"),
    ("gradient", 2500, "192:108:1554:32"),
)


def video_info(ffprobe, path, rate):
    args = [ffprobe, "-v", "error", "-protocol_whitelist", "file",
            "-select_streams", "v:0", "-show_entries",
            "stream=width,height,r_frame_rate,avg_frame_rate,nb_frames",
            "-of", "json", "-i", path]
    stream, = json.loads(subprocess.check_output(args))["streams"]
    if (stream["width"], stream["height"]) != (1920, 1080):
        raise ValueError(f"{path.name}: expected 1920x1080")
    rates = {stream.get("r_frame_rate"), stream.get("avg_frame_rate")}
    if f"{rate}/1" not in rates:
        raise ValueError(f"{path.name}: expected {rate}p, found {rates}")
    return stream


def read_markers(ffmpeg, path, threads):
    # Keep 12 central lines of the 32-pixel high code. extractplanes preserves
    # studio-swing Y codes. No frame rate conversion, including on broken PTS.
    cmd = [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-protocol_whitelist",
           "file", "-threads", str(threads), "-i", path, "-map", "0:v:0",
           "-filter_threads", "1", "-vf", "crop=480:12:54:1030,extractplanes=y",
           "-fps_mode", "passthrough", "-pix_fmt", "gray", "-f", "rawvideo", "-"]
    raw = subprocess.check_output(cmd)
    if not raw:
        raise ValueError("No decoded frames")
    cells = np.frombuffer(raw, np.uint8).reshape(-1, 12, 24, 20)
    return cells[:, :, :, 3:16].mean(axis=(1, 3))


def decode_markers(cells, blend):
    # Direct and inverted cells are navy (Y=38) and white (Y=234).
    # For each bit decode the sum of its values across the two source frames.
    # A carried bit is a half-level in BOTH cells. This works even at 2047/2048,
    # where *all* cells are grey and a binary threshold loses the source ID.
    direct, inverse = cells[:, :12], cells[:, 12:]
    delta = direct - inverse
    trits = np.rint(1 + delta / 196).astype(np.int32)
    valid = ((np.abs(direct + inverse - 272) < 48)
             & (np.abs(delta - (trits - 1) * 196) < 60)).all(axis=1)
    weights = 1 << np.arange(12)
    sums = trits @ weights
    masks = (trits == 1) @ weights
    result = []
    for ok, total, mask in zip(valid, sums.tolist(), masks.tolist()):
        # total = a+b, mask = a XOR b. A nonzero mask with an even
        # sum indicates a gap within the pair. Do not silently round it.
        if not ok or (not blend and mask):
            result.append((None, None, "invalid"))
        elif not mask:
            result.append((total // 2, total // 2, "repeat_pair" if blend else "single"))
        else:
            # Choose the closest possible pair. The largest differing bit
            # belongs to b and every lower differing bit to a.
            high = 1 << (mask.bit_length() - 1)
            b = (total - mask) // 2 + high
            a = total - b
            result.append((a, b, "pair" if b == a + 1 else "gap_pair"))
    return result


def confirm_loop_pairs(markers, frame_count):
    """Disambiguate a Blend pair across the end of one known reference loop.

    The ternary cells for 3199 + 0 are identical to 1151 + 2048. Require
    *both* the exact bit sums and two ordinary consecutive pairs on each
    side before changing any ID. Leave all other discontinuities visible.
    """
    fixed = list(markers)
    if not 6 <= frame_count < 4096:
        return fixed
    last = frame_count - 1
    before = [(last - 4, last - 3, "pair"), (last - 2, last - 1, "pair")]
    after = [(1, 2, "pair"), (3, 4, "pair")]
    for i in range(2, len(markers) - 2):
        a, b, kind = markers[i]
        if (kind in ("pair", "gap_pair") and a + b == last and (a ^ b) == last
                and markers[i-2:i] == before and markers[i+1:i+3] == after):
            fixed[i] = (last, 0, "loop_pair_checked")
    return fixed


def segments(markers):
    """Keep independent playbacks apart when capture crosses the loop boundary."""
    previous = None
    start = 0
    for i, (frame, _, _) in enumerate(markers):
        if frame is None:
            continue
        if previous is not None and frame < previous - 2048:
            yield start, i
            start = i
        previous = frame
    yield start, len(markers)


def align(markers, mode, start, length):
    step = 1 if mode == "native" else 2
    # Select one continuous pass through the chart. Ignore leading slates and
    # the partial loop at either edge when voting on the dominant offset.
    lo, hi = max(segments(markers), key=lambda bounds: sum(
        m is not None and start <= m < start + length for m, _, _ in markers[slice(*bounds)]
    ))
    trusted = [(i, markers[i][0]) for i in range(lo, hi)
               if markers[i][2] in ("pair", "single")]
    if not trusted:
        raise ValueError("No valid markers for the selected mode")
    offsets = Counter(m - step * i for i, m in trusted)
    phase = Counter(m % step for _, m in trusted).most_common(1)[0][0]
    offset = next(value for value, _ in offsets.most_common() if value % step == phase)
    first = start + (phase - start) % step
    stop = first + length
    rows = [(i, markers[i][0]) for i in range(lo, hi)
            if markers[i][0] is not None and first <= markers[i][0] < stop]
    if not rows:
        raise ValueError("No decoded markers in the requested source window")
    indices, actual = zip(*rows)
    delta = [b - a for a, b in zip(actual, actual[1:])]
    measured = markers[indices[0]:indices[-1] + 1]
    kinds = Counter(kind for _, _, kind in measured)
    grid = set(range(first, stop, step))
    missing = len(grid - set(actual))
    stats = {
        "mode": mode, "fps": 50 // step, "step": step,
        "offset": offset, "offset_definition": "source_id - step * candidate_index",
        "phase": phase, "phase_counts": dict(Counter(m % step for m in actual)),
        "phase_changes": sum(d % step != 0 for d in delta),
        "source_start": first, "source_end": stop - 1,
        "candidate_start": indices[0], "candidate_end": indices[-1],
        "candidate_frames": len(markers), "expected_rows": length // step,
        "rows": len(rows), "unique_markers": len(set(actual)),
        "invalid_markers": kinds["invalid"],
        "invalid_in_file": sum(m is None for m, _, _ in markers),
        "loop_pair_indices": [i for i, (_, _, k) in enumerate(markers) if k == "loop_pair_checked"],
        "repeat_pairs": kinds["repeat_pair"], "gap_pairs": kinds["gap_pair"],
        "repeats": delta.count(0),
        "skips": sum(max(0, d // step - 1) for d in delta),
        "extra_source_steps": sum(max(0, d - step) for d in delta),
        "short_source_steps": sum(max(0, step - d) for d in delta),
        "grid_missing": missing,
        "grid_coverage_pct": 100 * (len(grid) - missing) / len(grid),
        "offset_histogram": dict(Counter(m - step * i for i, m in rows)),
    }
    return rows, stats


def check_window(rows, stats):
    indices, actual = zip(*rows)
    if stats["invalid_markers"] or indices[-1] - indices[0] + 1 != len(indices):
        raise ValueError("Unreadable marker or discontinuous candidate window")
    if any(b < a for a, b in zip(actual, actual[1:])):
        raise ValueError("Source markers run backwards")
    if stats["unique_markers"] < 0.95 * stats["expected_rows"]:
        raise ValueError("Less than 95% of the requested source window is present")
    if len(rows) > 1.05 * stats["expected_rows"]:
        raise ValueError("Excessive repeated pictures in the requested source window")
    if stats["repeat_pairs"] + stats["gap_pairs"] > 0.05 * len(rows):
        raise ValueError("Too many irregular blend pairs for a reliable comparison")


def reference_chain(actual, step, rate):
    """One reference per unique ID. Hold the matching ID over duplicate PTS."""
    unique = list(dict.fromkeys(actual))
    chain = f"trim=start_frame={unique[0]}:end_frame={unique[-1] + 1},"
    if unique == list(range(unique[0], unique[-1] + 1, step)):
        if step == 2:
            chain += "select='not(mod(n,2))',"
    else:
        # Represent runs compactly. FFmpeg never resamples, interpolates, or
        # compares a shifted tail after the first missing source picture.
        runs = []
        begin = end = 0
        for marker in unique[1:] + [None]:
            if marker is not None and marker - unique[0] == end + step:
                end += step
                continue
            if begin == end:
                runs.append(f"eq(n,{begin})")
            else:
                span = f"between(n,{begin},{end})"
                if step == 2:
                    span += f"*not(mod(n-{begin},2))"
                runs.append(span)
            if marker is not None:
                begin = end = marker - unique[0]
        chain += "select='" + "+".join(runs) + "',"
    counts = Counter(actual)
    timestamp = "N" + "".join(
        f"+{counts[m]-1}*gt(N,{i})" for i, m in enumerate(unique) if counts[m] > 1
    )
    return chain + f"settb=1/{rate},setpts='{timestamp}'"


def compare(args, rows, stats):
    name = args.name
    rate = stats["fps"]
    actual = [m for _, m in rows]
    ref = reference_chain(actual, stats["step"], rate)
    test = (f"trim=start_frame={rows[0][0]}:end_frame={rows[-1][0] + 1},"
            f"settb=1/{rate},setpts=N")
    # Framesync selects the latest reference timestamp <= the candidate's.
    # Only a verified repeated ID can span multiple candidate timestamps.
    sync = "ts_sync_mode=default:repeatlast=1"
    graph = [
        f"[0:v:0]{ref},format=yuv420p,split=6[rv][rs][rp][r0][r1][r2]",
        f"[1:v:0]{test},format=yuv420p,split=6[tv][ts][tp][t0][t1][t2]",
        f"[tv][rv]libvmaf={sync}:n_threads={args.threads}:log_fmt=csv:log_path={name}_vmaf.csv[v]",
        f"[ts][rs]ssim={sync}:stats_file={name}_ssim.log[s]",
        f"[tp][rp]psnr={sync}:stats_file={name}_psnr.log[p]",
    ]
    outputs = ["-map", "[v]", "-map", "[s]", "-map", "[p]", "-f", "null", "-"]
    stats["crops"] = {}
    for i, (label, frame, region) in enumerate(CROPS):
        target = frame + stats["phase"]
        if args.start != 100 or args.source_frames != 3000:
            target = stats["source_start"] + (2 * i + 1) * args.source_frames // 6
        index = min(range(len(rows)), key=lambda j: abs(actual[j] - target))
        candidate, marker = rows[index]
        image = f"{name}_{label}_{marker}_400pct.png"
        stats["crops"][label] = dict(
            file=image, target=target, source=marker, candidate=candidate, region=region,
        )
        for side in "rt":
            graph.append(f"[{side}{i}]select='eq(pts,{index})',setpts=PTS-STARTPTS,"
                         f"crop={region}[{side}crop{i}]")
        graph.append(f"[rcrop{i}][tcrop{i}]hstack=inputs=2:shortest=1,"
                     f"scale=iw*4:ih*4:flags=neighbor:in_color_matrix=bt709,format=rgb24[c{i}]")
        outputs.extend(["-map", f"[c{i}]", "-c:v", "png", "-threads", "1",
                        "-frames:v", "1", "-update", "1", image])
    cmd = [args.ffmpeg, "-nostdin", "-hide_banner", "-nostats", "-n", "-xerror",
           "-filter_complex_threads", str(args.threads)]
    for clip in [args.reference, args.candidate]:
        cmd += ["-protocol_whitelist", "file", "-threads", str(args.threads), "-i", clip]
    # Keep dynamic filter expressions out of the platform's command line limit.
    filters = args.out / f"{name}_filters.txt"
    filters.write_text(";\n".join(graph), encoding="ascii")
    run = subprocess.run(cmd + ["-filter_complex_script", filters] + outputs, cwd=args.out,
                         stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                         text=True, errors="replace")
    if run.returncode:
        raise RuntimeError(run.stderr[-1800:])
    for suffix, header in [("vmaf.csv", 1), ("ssim.log", 0), ("psnr.log", 0)]:
        with (args.out / f"{name}_{suffix}").open(encoding="ascii") as f:
            count = sum(1 for line in f if line.strip()) - header
        if count != len(rows):
            raise ValueError(f"{suffix}: expected {len(rows)} samples, got {count}")
    for crop in stats["crops"].values():
        if not (args.out / crop["file"]).stat().st_size:
            raise ValueError("Empty crop image")
    for key, pattern in [("vmaf", r"VMAF score:\s*([\d.]+)"),
                         ("ssim", r"SSIM .*?All:([-\d.]+)"),
                         ("psnr", r"PSNR .*?average:([\d.]+|inf)")]:
        match = re.search(pattern, run.stderr)
        if not match:
            raise ValueError(f"Missing {key} summary")
        value = float(match[1])
        stats[key] = value if math.isfinite(value) else "inf"
    stats["psnr_db"] = stats["psnr"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--mode", choices=("native", "blend", "decimate"), required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--ffmpeg", default="ffmpeg")
    parser.add_argument("--threads", type=int, default=min(8, os.cpu_count() or 2))
    parser.add_argument("--start", type=int, default=100, help="first 50p source ID")
    parser.add_argument("--source-frames", type=int, default=3000, help="window duration in 50p ticks")
    parser.add_argument("--markers-only", action="store_true", help="diagnose partial captures without scoring")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]*", args.name):
        parser.error("Use a short alphanumeric name with optional dash or underscore")
    if args.threads < 1 or args.start < 0 or args.source_frames < 6 or args.source_frames % 2:
        parser.error("Use positive threads, a nonnegative start and an even window >= 6")
    args.reference = args.reference.resolve(strict=True)
    args.candidate = args.candidate.resolve(strict=True)
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    args.ffmpeg = Path(shutil.which(args.ffmpeg) or args.ffmpeg).resolve(strict=True)
    ffprobe = args.ffmpeg.with_name("ffprobe" + args.ffmpeg.suffix)
    ref_info = video_info(ffprobe, args.reference, 50)
    video_info(ffprobe, args.candidate, 50 if args.mode == "native" else 25)
    prefix = args.name + ("_markers" if args.markers_only else "")
    if (args.out / f"{prefix}.json").exists() or (args.out / f"{prefix}_alignment.csv").exists():
        parser.error("Use a new name or output directory to avoid mixing runs")
    markers = decode_markers(read_markers(args.ffmpeg, args.candidate, args.threads), args.mode == "blend")
    if args.mode == "blend" and ref_info.get("nb_frames"):
        markers = confirm_loop_pairs(markers, int(ref_info["nb_frames"]))
    rows, stats = align(markers, args.mode, args.start, args.source_frames)
    stats.update(name=args.name, scored=False)
    with (args.out / f"{prefix}_alignment.csv").open("x", encoding="utf-8", newline="") as f:
        writer = csv.writer(f)
        writer.writerow(["candidate", "source", "second", "kind", "offset", "row"])
        lookup = {i: j for j, (i, _) in enumerate(rows)}
        for i, (m, b, kind) in enumerate(markers):
            writer.writerow([i, m, b, kind, m - stats["step"] * i if m is not None else "", lookup.get(i)])
    if not args.markers_only:
        check_window(rows, stats)
        if ref_info.get("nb_frames") and rows[-1][1] >= int(ref_info["nb_frames"]):
            raise ValueError("Source ID exceeds reference length")
        compare(args, rows, stats)
        stats["scored"] = True
    report = json.dumps(stats, indent=2, allow_nan=False)
    (args.out / f"{prefix}.json").write_text(report + "\n", encoding="utf-8")
    print(report)


if __name__ == "__main__":
    main()
