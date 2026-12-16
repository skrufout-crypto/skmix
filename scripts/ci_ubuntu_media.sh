#!/usr/bin/env bash
# The Ubuntu 24.04 runner also has unrelated vendor feeds. Use only its
# distribution archives, keeping the image's Ubuntu keyring and signature checks.
set -euo pipefail
ubuntu=/etc/apt/sources.list.d/ubuntu.sources
test -s "$ubuntu"
options=(-o "Dir::Etc::sourcelist=$ubuntu" -o 'Dir::Etc::sourceparts=-' -o Acquire::Retries=3)
sudo apt-get "${options[@]}" update --error-on=any
sudo apt-get "${options[@]}" install -y --no-install-recommends \
    clang libclang-dev pkg-config ffmpeg libavformat-dev libavcodec-dev \
    libavutil-dev libswresample-dev libasound2-dev linux-libc-dev \
    libwayland-dev libxkbcommon-dev libx11-dev libsrt-openssl-dev libssl-dev
