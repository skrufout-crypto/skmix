#!/usr/bin/env bash
# Build the app on the target Ubuntu/Debian baseline and pass the same features here.
set -euo pipefail
pack=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
exec python3 "$pack/bundle.py" --binary "${1:-$pack/../target/release/skmix}" \
    --destination "${2:-$pack/../artifacts/packages}" \
    --features "${3:-gui,gpl-codecs,capture,ndi,srt}"
