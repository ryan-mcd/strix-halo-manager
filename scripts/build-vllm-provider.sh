#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
output=${1:?Usage: build-vllm-provider.sh OUTPUT_DIRECTORY}
recipe="$root/runtimes/vllm/Containerfile"
mkdir -p "$output"
image="$output/image"

# Compose the metadata-only recipe without unpacking the large ROCm base.
if awk 'NF && $1 !~ /^#/ && $1 !~ /^(FROM|USER|ENV|LABEL|ENTRYPOINT)$/ { bad = 1 } END { exit !bad }' "$recipe"; then
    echo 'The vLLM recipe contains a filesystem instruction that the OCI build cannot apply.' >&2
    exit 1
fi
base=$(awk '$1 == "FROM" {print $2}' "$recipe")
repository=${base%@*}
if [[ ${repository##*/} == *:* ]]; then
    repository=${repository%:*}
fi
user=$(awk '$1 == "USER" {print $2}' "$recipe")
command=$(sed -n 's/^ENTRYPOINT //p' "$recipe" | jq -er '.[]')
args=()
while IFS= read -r argument; do
    args+=("--config.entrypoint=$argument")
done <<< "$command"
while read -r -a fields; do
    directive=${fields[0]}
    for value in "${fields[@]:1}"; do
        args+=("--config.${directive,,}=$value")
    done
done < <(sed -n '/^ENV \|^LABEL /p' "$recipe")

skopeo --override-os linux --override-arch amd64 copy --retry-times 3 --preserve-digests \
    "docker://$repository@${base##*@}" "oci:$image:test"
umoci config --image "$image:test" --no-history --clear=config.cmd --clear=config.entrypoint \
    --config.user "$user" "${args[@]}"
umoci gc --layout "$image"
skopeo inspect --config "oci:$image:test" | jq -er \
    '.config | select(.Env | index("PYTHON_VERSION=3.14")) | .Labels["org.opencontainers.image.version"]' \
    > "$output/version.txt"
python3 "$root/scripts/oci_manifest.py" --runtime --ref test "$image" > "$output/manifest.json"
