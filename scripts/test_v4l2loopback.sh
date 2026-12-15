#!/usr/bin/env bash
# Only for disposable, GitHub-hosted ubuntu-24.04 VMs. The CI job already
# installed FFmpeg, ALSA and bindgen prerequisites after apt-get update.
set -euo pipefail

if [[ ${GITHUB_ACTIONS:-} != true || ${RUNNER_ENVIRONMENT:-} != github-hosted ||
      ${RUNNER_OS:-} != Linux || ${SKMIX_CI_V4L2LOOPBACK:-} != 1 ]]; then
    echo 'SKIP v4l2loopback: requires an opted-in GitHub-hosted Linux runner'
    exit 0
fi

skip() {
    echo "::warning title=V4L2 loopback unavailable::SKIP $1"
    echo "V4L2 loopback **SKIP** — $1" >> "$GITHUB_STEP_SUMMARY"
    echo 'result=skipped' >> "$GITHUB_OUTPUT"
    exit 0
}

# shellcheck source=/dev/null
source /etc/os-release
[[ $ID == ubuntu && $VERSION_ID == 24.04 ]] || skip 'expected Ubuntu 24.04'
kernel=$(uname -r)
echo "V4L2 loopback on $PRETTY_NAME, kernel $kernel"
number=42
node=/dev/video$number
sys=/sys/devices/virtual/video4linux/video$number
label=SKMIX-CI
[[ ! -e /sys/module/v4l2loopback && ! -e $node && ! -L $node ]] ||
    skip 'pre-existing module or device, leaving it untouched'
sudo -n true || skip 'runner does not permit non-interactive sudo'

install_packages() {
    sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "$@"
}

install_packages kmod v4l-utils acl
# Prefer a packaged module for the running kernel. Azure VMs may also need
# modules-extra for videodev. Never install a different kernel or reboot.
for package in "linux-modules-v4l2loopback-$kernel" "linux-modules-extra-$kernel"; do
    if modinfo v4l2loopback >/dev/null 2>&1 && modinfo videodev >/dev/null 2>&1; then
        break
    fi
    if apt-cache show "$package" >/dev/null 2>&1; then
        install_packages "$package" || echo "Could not install optional $package"
    fi
done
if ! modinfo v4l2loopback >/dev/null 2>&1; then
    if [[ ! -f /lib/modules/$kernel/build/Makefile ]]; then
        install_packages "linux-headers-$kernel" || skip "no matching headers for $kernel"
    fi
    apt-cache policy v4l2loopback-dkms
    if ! install_packages dkms v4l2loopback-dkms; then
        sudo -n dkms status || true
        skip "Ubuntu v4l2loopback DKMS installation failed for $kernel"
    fi
    sudo -n dkms status
    modinfo v4l2loopback >/dev/null 2>&1 || skip "DKMS did not provide a module for $kernel"
fi
modinfo -F filename v4l2loopback
modinfo -F version v4l2loopback

producer=
loaded=0
cleanup() {
    if [[ -n $producer ]]; then
        kill "$producer" 2>/dev/null || true
        wait "$producer" 2>/dev/null || true
    fi
    if (( loaded )); then
        sudo -n modprobe -r v4l2loopback || echo '::warning::Cannot unload the CI loopback module'
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

sudo -n modprobe --first-time v4l2loopback devices=1 video_nr="$number" \
    card_label="$label" exclusive_caps=1 || skip "kernel refused v4l2loopback on $kernel"
loaded=1
sudo -n udevadm settle --timeout=10 || true
[[ -c $node && ! -L $node && -r $sys/name && $(<"$sys/name") == "$label" ]] ||
    skip "could not verify the new virtual device $node"
sudo -n setfacl -m "u:$(id -u):rw" "$node" || skip "cannot grant runner access to $node"

# Compile before feeding the camera so the compiler cannot starve the producer.
test_command=(cargo test --locked --release -p inputs --features capture --test capture)
"${test_command[@]}" --no-run
ffmpeg -nostdin -hide_banner -loglevel warning -re -f lavfi \
    -i 'testsrc2=size=1920x1080:rate=50' -filter_threads 1 -threads 1 \
    -t 180 -an -c:v rawvideo -pix_fmt yuyv422 -f v4l2 "$node" &
producer=$!

# The node advertises capture capabilities only once the writer has opened it.
for ((i=0; i<100; i++)); do
    kill -0 "$producer" || { echo '::error::FFmpeg producer exited early'; exit 1; }
    if v4l2-ctl -d "$node" --get-fmt-video 2>/dev/null | grep -q "'YUYV'"; then
        break
    fi
    sleep 0.1
done
v4l2-ctl -d "$node" --get-fmt-video
v4l2-ctl -d "$node" --set-parm=50 --get-parm

export SKMIX_CAPTURE_DEVICE=$node SKMIX_CAPTURE_WIDTH=1920 SKMIX_CAPTURE_HEIGHT=1080
export SKMIX_CAPTURE_FPS=50 SKMIX_CAPTURE_FORMAT=AUTO SKMIX_CAPTURE_REQUIRE_RAW=1
export SKMIX_CAPTURE_SECONDS=20 SKMIX_CAPTURE_REQUIRE_AUDIO=0
unset SKMIX_CAPTURE_AUDIO
for test_name in capture_five_restarts capture_live; do
    log="$RUNNER_TEMP/$test_name.log"
    "${test_command[@]}" -- --ignored --exact "$test_name" --nocapture | tee "$log"
    grep -q 'test result: ok. 1 passed' "$log"
    grep -q 'native=Some(Yuy2)' "$log"
    kill -0 "$producer"
done
echo 'V4L2 loopback **PASS** — synthetic YUYV 1920×1080p50, 5 restarts and 20 s live' >> "$GITHUB_STEP_SUMMARY"
echo 'result=passed' >> "$GITHUB_OUTPUT"
