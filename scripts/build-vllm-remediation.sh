#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
output="${1:?usage: build-vllm-remediation.sh OUTPUT_DIRECTORY}"
mkdir -p "$output"
output="$(cd "$output" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
recipe="$root/runtimes/vllm/remediation"
base="$(awk '$1 == "FROM" { print $2; exit }' "$recipe/Containerfile")"
engine="${STRIX_CONTAINER_ENGINE:-docker}"
mount_options=rw
if [[ "$engine" == podman ]]; then
    mount_options=rw,Z
fi
mkdir -p "$work/build/inputs"
while IFS=$'\t' read -r filename checksum url; do
    curl -fsSL --proto '=https' --proto-redir '=https' -o "$work/$filename" "$url"
    printf '%s  %s\n' "$checksum" "$work/$filename" | sha256sum -c -
done < "$recipe/inputs.tsv"

"$engine" run --rm --platform linux/amd64 --network none -v "$work:/build:$mount_options" --entrypoint /bin/sh "$base" -ec '
    export PIP_NO_INDEX=1 PIP_DISABLE_PIP_VERSION_CHECK=1
    export ENABLE_HEADLESS=1 CMAKE_BUILD_PARALLEL_LEVEL=4
    export CMAKE_ARGS="-DWITH_FFMPEG=OFF -DWITH_GSTREAMER=OFF -DWITH_IPP=OFF -DWITH_OPENCL=OFF -DWITH_ITT=OFF -DWITH_QUIRC=OFF -DCPU_BASELINE=SSE3 -DCPU_DISPATCH= -DBUILD_LIST=core,features,imgproc,imgcodecs,videoio,python3"
    /opt/venv/bin/python -m pip install --no-deps /build/scikit_build-0.19.0-py3-none-any.whl /build/distro-1.9.0-py3-none-any.whl
    /opt/venv/bin/python -m pip wheel --no-deps --no-build-isolation --wheel-dir /build/build/inputs /build/opencv_python_headless-5.1.0.95.tar.gz
'
cp "$work"/dnspython-*.whl "$work"/jaraco_context-*.whl "$work/build/inputs/"
cp "$recipe/patch-environment.py" "$work/build/"
opencv="$(sha256sum "$work"/build/inputs/opencv_python_headless-*.whl | cut -d' ' -f1)"
archive="$output/strix-vllm-remediation.oci.tar"
tag=localhost/strix-manager/vllm-rocm:qualification
args=(--platform linux/amd64 --file "$recipe/Containerfile" --tag "$tag" --build-arg "OPENCV_SHA256=$opencv")
if [[ "$engine" == podman ]]; then
    podman build --format oci "${args[@]}" "$work/build"
    podman push --format oci "$tag" "oci-archive:$archive:$tag"
else
    "$engine" buildx build --provenance=false "${args[@]}" --output "type=oci,dest=$archive" "$work/build"
fi
python3 "$root/scripts/oci_manifest.py" --runtime "$archive" > "$output/manifest.json"
printf '%s\n' "$opencv" > "$output/opencv-wheel.sha256"
