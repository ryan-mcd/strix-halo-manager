#!/usr/bin/env bash
set -euo pipefail

stage=${1:?Usage: bash scripts/stage-strata-qwen4-provider.sh BUILD_CONTEXT [ARCHIVE_DIRECTORY]}
archives=${2:-}
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$stage"
for file in Containerfile launch-qwen4.py; do
    cp "$root/runtimes/strata-qwen4/$file" "$stage/$file"
done
cp "$root/scripts/probe-strata-image.py" "$stage/probe-strata-image.py"

stage_archive() {
    local name=$1 version=$2 asset=$3 hash=$4
    if [[ -z $archives ]]; then
        curl --fail --show-error --silent --location --retry 3 \
            "https://github.com/Niko1221/Strata/releases/download/$version/$asset" -o "$stage/$name"
    else
        cp --reflink=auto "$archives/$name" "$stage/$name"
    fi
    printf '%s  %s\n' "$hash" "$stage/$name" | sha256sum --check -
}

stage_archive control.tar.gz v0.2.29 strata-control-0.1.78-linux-x86_64.tar.gz \
    5b240a63b304ef15f5d02eb7997ff4a3a58aaa01675b412de74243d9f169eaa8
stage_archive hip.tar.gz v0.2.28 strata-q4-lite-0.1.76-linux-x86_64-hip-halo.tar.gz \
    15a72613dab8e0f1fc2f5d87419933feb55c82fe94e4f101ad9dd0f98f7d4255
