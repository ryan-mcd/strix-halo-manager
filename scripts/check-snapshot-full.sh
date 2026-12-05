#!/usr/bin/env bash
# The carrier needs Python 3 and is only a network-disabled test fixture.
set -euo pipefail
if [[ $# != 3 ]]; then
    printf 'Usage: %s PATCHED_HOST_CHECKOUT LOCAL_PYTHON_IMAGE EVIDENCE_DIRECTORY\n' "$0" >&2
    exit 2
fi
host=$(realpath "$1")
image=$2
evidence=$(realpath -m "$3")
root=$(cd "$(dirname "$0")/.." && pwd)
site=/usr/lib/ai-toolbox-cockpit/lib/python3.15/site-packages
native=/usr/lib/ai-toolbox-cockpit/lib64/python3.15/site-packages
[[ -d "$site/huggingface_hub" && -d "$native/yaml" ]]
mkdir -p "$evidence"
podman run --rm --pull=never --network none --security-opt label=disable \
    --tmpfs /scratch:rw,size=620m --memory=1g --memory-swap=1g --pids-limit=100 \
    -v "$root/scripts/check-snapshot-full.py:/probe.py:ro" -v "$host:/host-source:ro" \
    -v "$site:/fixture-site:ro" -v "$native:/fixture-native:ro" -v "$evidence:/evidence:rw" \
    --entrypoint /usr/bin/python3 "$image" /probe.py 2>&1 | tee "$evidence/verification.log"
