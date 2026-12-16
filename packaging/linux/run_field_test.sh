#!/usr/bin/env bash
# Usage: bash run_field_test.sh [quick|weak|soak8h|hardware] [results-parent]
set -euo pipefail
umask 077
export LC_ALL=C
die() { printf '%s\n' "$*" >&2; exit 1; }

profile=${1:-quick}
case $profile in
  quick)    preset=01_quick_smoke ;;
  weak)     preset=02_weak_pc_profile ;;
  soak8h)   preset=03_soak_8h ;;
  hardware) preset=04_hardware_sdi_uvc ;;
  *) die "Expected quick, weak, soak8h or hardware." ;;
esac
(( $# <= 2 )) || die "Too many arguments."
parent=${2:-${XDG_STATE_HOME:-$HOME/.local/state}/skmix/field-tests}
mkdir -p -- "$parent"
parent=$(cd -- "$parent" && pwd -P)
cd -- "$(dirname -- "$0")"
export PATH="$PWD:$PATH"
for f in skmix ffprobe ffmpeg media/slate.png media/loop.mp4 "profiles/$preset.toml"; do
  [[ -f $f && ! -L $f ]] || die "Missing or linked field file: $f"
done
for tool in skmix ffprobe ffmpeg; do
  [[ -x $tool ]] || die "Not executable: $tool"
done
dir=$(mktemp -d -- "$parent/SKMIX-$profile-$(date +%Y%m%d-%H%M%S)-XXXXXXXX")
printf 'Local results: %s\n' "$dir"
status=0
./skmix --field-test "$profile" --field-dir "$dir" || status=$?
printf 'SKMIX exit code: %s\n' "$status"
cd -- "$dir"
manifest=SHA256SUMS.txt
if [[ ! -f $manifest ]]; then
  (( status != 0 )) || die "No checksum manifest from SKMIX."
  printf 'No manifest. Results remain local.\n' >&2
  exit "$status"
fi
[[ ! -L $manifest ]] || die "Refusing a linked checksum manifest."
files=("$manifest")
declare -A hashes
hashes[$manifest]=$(sha256sum -- "$manifest" | cut -d' ' -f1)
pattern='^([0-9a-f]{64})  ([a-zA-Z0-9][a-zA-Z0-9_.-]{0,100}\.(csv|txt|svg|log|jsonl))$'
blocked='[a-z][a-z0-9+.-]*(:|%3a)(/|\\/|%2f){2}|stream[_-]?key|passphrase|password|authorization|access[_-]?token|bearer[[:space:]]|private key|github_pat_|gh[pousr]_[a-z0-9]{15,}'
while IFS= read -r line || [[ -n $line ]]; do
  line=${line%$'\r'}
  [[ $line =~ $pattern ]] || die "Invalid checksum record or disallowed file type."
  digest=${BASH_REMATCH[1]}
  name=${BASH_REMATCH[2]}
  [[ -z ${hashes[$name]+x} && $name != *..* ]] || die "Duplicate or invalid report name."
  [[ -f $name && ! -L $name ]] || die "Expected a regular report file."
  [[ $(sha256sum -- "$name" | cut -d' ' -f1) == "$digest" ]] || die "Result checksum mismatch."
  # Byte-level NUL checks are independent of awk's binary string support.
  cmp -s -- "$name" <(tr -d '\000' < "$name") || die "Binary content in a report file."
  # Only allow the fixed SVG namespace. Consume the entire stream even on failure.
  if [[ $name == *.svg ]]; then
    sed 's@xmlns="http://www.w3.org/2000/svg"@@g' -- "$name"
  else
    cat -- "$name"
  fi | BLOCKED="$blocked" awk 'tolower($0) ~ ENVIRON["BLOCKED"] { bad=1 } END { exit bad }' ||
    die "Unsafe text or URL in results. Nothing archived."
  files+=("$name")
  hashes[$name]=$digest
done < "$manifest"
(( ${#files[@]} > 1 )) || die "No reports to collect."
archive="$dir.tar.gz"
pending="$dir.pending.tar.gz"
[[ ! -e $archive && ! -e $pending ]] || die "Archive path collision."
tar -czf "$pending" -- "${files[@]}"
[[ $(tar -tzf "$pending") == "$(printf '%s\n' "${files[@]}")" ]] || die "Unexpected archive entries."
for name in "${files[@]}"; do
  [[ $(tar -xOzf "$pending" -- "$name" | sha256sum | cut -d' ' -f1) == "${hashes[$name]}" ]] ||
    die "Checksum mismatch inside the archive."
done
mv -- "$pending" "$archive"
printf 'Validated archive: %s\n' "$archive"
sha256sum -- "$archive"
exit "$status"
