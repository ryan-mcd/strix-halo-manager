#!/usr/bin/env bash
set -euo pipefail

stage=${1:?Usage: bash scripts/stage-strata-provider.sh BUILD_CONTEXT [ASSET_DIRECTORY]}
assets=${2:-}
legacy_engine=${3:-}
root=$(cd "$(dirname "$0")/.." && pwd)
recipe="$root/runtimes/strata"
mkdir -p "$stage/launchers"
cp "$recipe/Containerfile" "$recipe/inputs.tsv" "$stage/"
cp "$recipe/launchers/"launch-*.py "$stage/launchers/"
cp "$root/scripts/probe-strata-image.py" "$stage/"
awk -F '\t' '{ print $2 "  " $1 }' "$stage/inputs.tsv" > "$stage/SHA256SUMS"

while IFS=$'\t' read -r name digest url; do
    source="$assets/$name"
    if [[ -n $legacy_engine && $name == "$legacy_engine-hip.tar.gz" && ! -f $source ]]; then
        source="$assets/hip.tar.gz"
    fi
    if [[ -n $assets && -f $source ]]; then
        if [[ ! $source -ef "$stage/$name" ]]; then
            cp --reflink=auto "$source" "$stage/$name"
        fi
    else
        curl --fail --show-error --silent --location --retry 3 \
            --proto '=https' --proto-redir '=https' "$url" -o "$stage/$name"
    fi
    printf '%s  %s\n' "$digest" "$stage/$name" | sha256sum --check -
done < "$stage/inputs.tsv"
