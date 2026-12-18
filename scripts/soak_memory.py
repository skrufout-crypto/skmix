"""Analyze a finished 8-hour SKMIX qualification with Python 3.10+.

Usage: python scripts/soak_memory.py DIRECTORY
Input timestamps are project seconds. Results use binary MiB, slopes in MiB/h.
Never substitute a zero for missing telemetry, or use post-stop in a live window.
"""
import argparse
import csv
import json
import statistics as st
from pathlib import Path

MIB = 1 << 20
HOUR = 3600
END = 8 * HOUR


def require(condition, label):
    if not condition:
        raise ValueError(label)


def rows(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        yield from csv.DictReader(stream)


def output(path, data, fields=None):
    with path.open("w", newline="", encoding="utf-8") as stream:
        writer = csv.DictWriter(stream, fieldnames=fields or list(data[0]))
        writer.writeheader()
        writer.writerows(data)


def series(data, column, expected):
    samples = [(int(r["second"]), int(r[column])) for r in data]
    require([x for x, _ in samples] == list(expected), f"missing/duplicate {column}")
    return dict(samples)


def sen(data, start, end, unit=MIB):
    """Median of all pairwise slopes, with actual time differences and ties."""
    points = sorted((x, y) for x, y in data.items() if start <= x <= end)
    require(len(points) >= 2 and points[0][0] == start and points[-1][0] == end,
            f"missing window endpoints {start}..{end}")
    return st.median((b - a) / (j - i) for k, (i, a) in enumerate(points)
                     for j, b in points[k + 1:]) * HOUR / unit


def steps(streams, commands):
    for source, values in streams.items():
        prev = None
        for second, value in values.items():
            if prev is not None and abs(value - values[prev]) > MIB / 2:
                at, event, target = min(commands, key=lambda x: abs(x[0] - second))
                yield dict(source=source, start=prev, second=second,
                           delta_mib=(value - values[prev]) / MIB, nearest=event,
                           event_second=at, target=target, lag_s=second - at,
                           events_in_interval=sum(prev < e[0] <= second for e in commands))
            prev = second


def collect(folder):
    live = [r for r in rows(folder / "metrics.csv") if r["kind"] == "tick"]
    seconds = [int(r["second"]) for r in live]
    require(seconds == sorted(set(seconds)) and seconds[0] == 1 and seconds[-1] == END,
            "unordered, repeated or missing edge of live telemetry")
    # The controller may skip a second during a stall. Preserve the gap,
    # still requiring *every* sample on the synchronized 10-second grid.
    missing = sorted(set(range(1, END + 1)).difference(seconds))
    internal = series(live, "private_bytes", seconds)
    handles = series(live, "handles", seconds)
    external = series(rows(folder / "external10.csv"), "private_bytes", range(10, END + 1, 10))
    require(internal.keys() >= external.keys(), "missing paired 10-second sample")
    memory = list(rows(folder / "memory.csv"))
    require([r["phase"] for r in memory[-3:]] == ["pre_stop", "post_stop", "post_compact"],
            "missing stop phases")
    period = int(memory[1]["second"])
    require(period in (600, 900), "unexpected snapshot period")
    grid = [1, *range(period, END + 1, period)]
    heaps = list(rows(folder / "heaps.csv"))
    stops = []
    for r in memory:
        group = [h for h in heaps if (h["phase"], h["unix_us"]) == (r["phase"], r["unix_us"])]
        require(len(group) == int(r["heap_count"]) and r["enum_status"] == "0",
                f"heap enumeration at {r['second']}")
        require(all(h["error"] == h["walk_error"] == "0" for h in group), "heap probe failed")
        for role in ("process", "msvcrt"):
            h, = (h for h in group if h["role"] == role)
            for key in ("busy", "committed"):
                r[f"{role}_{key}"] = h[key]
        require(int(r["private_commit"]) == int(r["heap_private"]) + int(r["nonheap"])
                and int(r["nonheap"]) == int(r["large"]) + int(r["other"]),
                "inconsistent private map")
        if r["phase"] != "live":
            stops.append(r)
    compact = [h for h in heaps if h["phase"] == "compact"]
    require(len(compact) == int(stops[1]["heap_count"])
            and all(h["compact_error"] == "0" for h in compact), "HeapCompact incomplete")
    output(folder / "stop_memory.csv", stops)
    sources = {"internal": {t: internal[t] for t in external}, "external": external}
    for field in ("rust_live", "msvcrt_busy", "msvcrt_committed", "nonheap", "dxgi_local",
                  "dxgi_nonlocal", "process_busy", "process_committed", "exact32", "heap_private",
                  "large", "other", "wgpu_alloc", "wgpu_reserved"):
        sources[field] = series(memory[:-2], field, grid)
    events = list(rows(folder / "events.csv"))
    commands = [(int(r["ticks"]) / 60, r["event"], int(r["value"])) for r in events
                if r["event"] in ("cut", "rate")]
    require(commands, "missing event log")
    # Keep one-second discontinuities as well as common-grid and sparse changes.
    output(folder / "steps.csv", steps({"per_second": internal, **sources}, commands),
           ["source", "start", "second", "delta_mib", "nearest", "event_second",
            "target", "lag_s", "events_in_interval"])
    return sources, handles, missing


def analyze(folder):
    sources, handles, missing = collect(folder)
    slopes = []
    # Matching 10-second grids avoid giving the two private series different
    # weights. Sparse heap/driver samples stay on their original time grids.
    for left, right in [*((h, h+1) for h in range(1, 8)), (4, 8)]:
        slopes.append(dict(start_hour=left, end_hour=right,
                           **{k: sen(v, left*HOUR, right*HOUR) for k, v in sources.items()}))
    output(folder / "hourly.csv", slopes)
    last = slopes[-1]
    warmup = {k: (v[HOUR] - v[min(v)]) / MIB for k, v in sources.items()}
    growth = {k: (v[END] - v[HOUR]) / MIB for k, v in sources.items()}
    limits = {"internal": 1.0, "external": 1.0, "rust_live": 0.5, "msvcrt_busy": 0.5}
    checks = {k: last[k] <= limit for k, limit in limits.items()}
    for key in ("internal", "external"):
        checks[f"growth_{key}"] = growth[key] <= 35.0
    plateau = [n for s, n in handles.items() if s >= HOUR]
    q = st.quantiles(plateau, n=100, method="inclusive")
    # Equal-duration bins suppress transient handle churn. Report the slope
    # and medians separately for review, without inventing a handle tolerance.
    def handle_median(start, width):
        return st.median(handles[t] for t in range(start, start + width) if t in handles)

    bins = {t: handle_median(t, 300) for t in range(HOUR, END, 300)}
    result = dict(warmup_mib=warmup, growth_mib=growth, checks=checks, missing_seconds=missing,
                  handles=dict(p1=q[0], p99=q[-1], low=min(plateau), high=max(plateau),
                               slope_h=sen(bins, HOUR, END-300, 1),
                               hourly=[handle_median(t, HOUR) for t in range(HOUR, END, HOUR)]))
    (folder / "memory_result.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    print(json.dumps(analyze(parser.parse_args().directory), indent=2))
