#!/usr/bin/env bash
# One local x264 rate-change run under Heaptrack, with no GUI, capture device or WAN.
# Emit only the text summary. The raw allocation trace stays in RUNNER_TEMP.
set -euo pipefail
tmp=$(mktemp -d "${RUNNER_TEMP:-/tmp}/skmix-heaptrack.XXXXXXXX")
cargo test --locked -p encode --features gpl-codecs --test pipeline --no-run \
    --message-format=json > "$tmp/build.jsonl"
exe=$(python3 - "$tmp/build.jsonl" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as lines:
    tests = [m["executable"] for m in map(json.loads, lines)
             if m["reason"] == "compiler-artifact" and m["target"]["name"] == "pipeline" and m["executable"]]
assert len(tests) == 1
print(tests[0])
PY
)
cd "$tmp"
heaptrack "$exe" --exact live_rate_changes_preserve_subscribers_and_independent_timestamps \
    --test-threads=1 >session.log 2>&1 || { tail -n 40 session.log; exit 1; }
grep -F '1 passed; 0 failed' session.log
traces=(heaptrack.*)
test "${#traces[@]}" -eq 1
heaptrack_print "${traces[0]}" >report.txt
sed -n '1,45p' report.txt
tail -n 15 report.txt
