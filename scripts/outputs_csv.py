"""Merge the lab's tick snapshots with the Windows process observer by second."""
import argparse
import csv
import json
from pathlib import Path


def flatten(data, prefix=""):
    for name, value in data.items():
        key = prefix + name
        if isinstance(value, dict):
            yield from flatten(value, key + "_")
        elif name == "pools":
            yield prefix + "pool_in_use", value[0]
            yield prefix + "pool_failures", value[1]
        elif name != "path":
            yield key, value


def merge(folder, target):
    with (folder / "resources.csv").open(newline="") as f:
        observed = {int(row["second"]): row for row in csv.DictReader(f)}
    final = json.loads((folder / "result.json").read_text())
    rows = []
    with (folder / "ticks.jsonl").open(encoding="utf-8") as file:
        for i, line in enumerate(file, 1):
            tick = json.loads(line)
            if tick["source"]["frames"] != 60 * i or i not in observed:
                raise ValueError(f"missing or out-of-order sample at second {i}")
            row = {**observed[i], **dict(flatten(tick))}
            rows.append(row)
    if len(rows) != final["seconds"]:
        raise ValueError("the clock stopped before the end of the run")
    # Keep the original last live sample intact. Flushed totals get separate
    # columns only on that row. They do not form another second of media.
    rows[-1].update(dict(flatten(final["outputs"], "final_")))
    rows[-1].update(dict(flatten({"source": final["source"], "pools": final["pools"]}, "final_")))
    for name in ("stop_us", "cleanup_us", "clean_stop"):
        rows[-1][name] = final[name]
    with target.open("w", encoding="utf-8", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=list(rows[-1]))
        writer.writeheader()
        writer.writerows(rows)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("target", type=Path)
    options = parser.parse_args()
    merge(options.directory, options.target)
