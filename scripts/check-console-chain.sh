#!/usr/bin/env bash
set -euo pipefail

mode=()
if [[ ${1:-} == --import-only || ${1:-} == --idle-closed || ${1:-} == --idle-viewer || ${1:-} == --vision || ${1:-} == --draft || ${1:-} == --extension || ${1:-} == --extension-browser ]]; then
    mode=("$1")
    shift
fi
if [[ $# != 6 ]]; then
    printf 'Usage: %s [--import-only|--idle-closed|--idle-viewer|--vision|--draft|--extension|--extension-browser] PATCHED_HOST_CHECKOUT GGUF REVIEWED_METADATA CONSOLE_OCI BROKER EVIDENCE_DIR\n' "$0" >&2
    exit 2
fi
host="$(realpath "$1")"
model="$(realpath "$2")"
metadata="$(realpath "$3")"
archive="$(realpath "$4")"
broker="$(realpath "$5")"
evidence="$(realpath -m "$6")"
cd "$(dirname "$0")/.."
work="$(mktemp -d)"
fixture="$work/fixture"
caddy_container=
console_container=
carrier_container=
isolated_store() {
    podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs "$@"
}
cleanup() {
    if [[ -n "$carrier_container" ]]; then podman rm --force "$carrier_container" >/dev/null 2>&1 || true; fi
    if [[ -n "$caddy_container" ]]; then podman rm --force "$caddy_container" >/dev/null; fi
    if [[ -n "$console_container" ]]; then isolated_store rm --force "$console_container" >/dev/null; fi
    podman unshare rm -rf -- "$work"
}
trap cleanup EXIT
install -d -m 0755 "$fixture/host/system_files/usr" "$fixture/tls" "$evidence"
cp -R "$host/system_files/usr/share" "$host/system_files/usr/bin" "$fixture/host/system_files/usr/"
cp scripts/check-console-chain.py scripts/check-cancel-transport.py scripts/qualify_hardware.py scripts/measure_linux.py "$fixture/"
cp "$model" "$fixture/model.gguf"
if [[ ${mode[0]:-} == --vision ]]; then
    cp "${STRIX_TEST_PROJECTOR:?set STRIX_TEST_PROJECTOR to the reviewed projector GGUF}" "$fixture/projector.gguf"
fi
if [[ ${mode[0]:-} == --draft ]]; then
    cp "${STRIX_TEST_DRAFT:?set STRIX_TEST_DRAFT to the reviewed draft GGUF}" "$fixture/draft.gguf"
fi
cp "$metadata" "$fixture/model-metadata.json"
cp "$broker" "$fixture/strix-host"
cp "${STRIX_TEST_BIFROST_BINARY:-/usr/libexec/ai-box-bifrost}" "$fixture/bifrost"
cp deploy/runtime.example.json "$fixture/runtime.json"
cp "$fixture/host/system_files/usr/share/ai-box/bifrost/empty-catalog.json" "$fixture/empty-catalog.json"

digest="$(python3 scripts/oci_manifest.py "$archive" | jq -er .digest)"
console_image="$(isolated_store pull --quiet "oci-archive:$archive")"
console_container="$(isolated_store create --pull=never "$console_image")"
test "$(isolated_store inspect "$console_container" --format '{{.ImageDigest}}')" = "$digest"
isolated_store cp "$console_container:/strix-manager" "$fixture/strix-manager"
proxy=docker.io/library/caddy@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0
caddy_container="$(podman create "$proxy")"
podman cp "$caddy_container:/usr/bin/caddy" "$fixture/caddy"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
    -subj '/CN=localhost' -addext 'subjectAltName=DNS:localhost' \
    -keyout "$fixture/tls/key.pem" -out "$fixture/tls/cert.pem" 2>/dev/null

base="$(jq -er .image "$fixture/runtime.json")"
printf 'FROM %s\nRUN dnf -y install openssh-server shadow-utils && dnf clean all\n' "$base" > "$work/Containerfile"
mkdir "$work/build-context"
carrier="$(podman build --quiet --pull=missing --format oci --file "$work/Containerfile" "$work/build-context")"
printf '%s\n' "$digest" > "$evidence/console-digest.txt"
(cd "$fixture" && sha256sum strix-manager strix-host bifrost) > "$evidence/executables.sha256"

if [[ ${mode[0]:-} == --extension-browser ]]; then
    mkdir -m 0777 "$work/browser-control"
    carrier_container="strix-extension-${work##*.}"
    podman run -d --name "$carrier_container" --init --pull=never --network none --device /dev/dri/renderD128 \
        --memory=6g --memory-swap=6g --pids-limit=300 -v "$fixture:/fixture:ro,Z" \
        -v "$work/browser-control:/control:Z" -v "$evidence:/evidence:Z" --entrypoint /usr/bin/python3 \
        "$carrier" /fixture/check-console-chain.py "${mode[@]}" >/dev/null
    for _ in {1..180}; do
        [[ -f "$work/browser-control/ready" ]] && break
        [[ $(podman inspect "$carrier_container" --format '{{.State.Running}}') == true ]] || break
        sleep 1
    done
    if [[ ! -f "$work/browser-control/ready" ]]; then podman logs "$carrier_container"; exit 1; fi
    podman run --rm --network "container:$carrier_container" --security-opt label=disable \
        -v "$PWD/scripts/browser-extension-live.mjs:/opt/browser/extension.mjs:ro" \
        -v "$work/browser-control:/control:rw" -v "$evidence:/evidence:rw" \
        --entrypoint /usr/bin/node "${STRIX_BROWSER_IMAGE:-localhost/strix-browser-fixture:qualification}" /opt/browser/extension.mjs \
        2>&1 | tee "$evidence/browser.log"
    status=$(podman wait "$carrier_container")
    podman logs "$carrier_container" 2>&1 | tee "$evidence/verification.log"
    [[ "$status" == 0 ]]
else
    podman run --rm --init --pull=never --network none --device /dev/dri/renderD128 \
        --memory=6g --memory-swap=6g --pids-limit=300 \
        -v "$fixture:/fixture:ro,Z" -v "$evidence:/evidence:Z" --entrypoint /usr/bin/python3 \
        "$carrier" /fixture/check-console-chain.py "${mode[@]}" 2>&1 | tee "$evidence/verification.log"
fi
