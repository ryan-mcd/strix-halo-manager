#!/usr/bin/env bash
# Exercise the Go driver against a disposable rootless Podman storage and socket.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
[[ "$(podman info --format '{{.Host.Security.Rootless}}')" == true ]]
work=$(mktemp -d /tmp/strix-go-podman.XXXXXXXX)
store=(podman --root "$work/storage" --runroot "$work/run" --storage-driver vfs)
engine=
cleanup() {
    if [[ -n "$engine" ]]; then
        kill "$engine" 2>/dev/null || true
        wait "$engine" 2>/dev/null || true
    fi
    "${store[@]}" rm --all --force --time 1 >/dev/null 2>&1 || true
    podman unshare rm -rf -- "$work"
}
trap cleanup EXIT
mkdir "$work/build"
cp fixtures/podman-provider.rs "$work/build/fixture.rs"
podman run --rm --pull=never --network none --userns keep-id --user "$(id -u):$(id -g)" \
    -v "$work/build:/work:Z" -w /work --entrypoint rustc localhost/strix-builder:musl-fixed \
    --edition 2024 --target x86_64-unknown-linux-musl -O fixture.rs -o llama-server
cat > "$work/build/Containerfile" <<'CONTAINERFILE'
FROM scratch
COPY llama-server /usr/bin/llama-server
ENTRYPOINT ["/usr/bin/llama-server"]
CONTAINERFILE
image=localhost/strix-go-provider
"${store[@]}" build --quiet --network none --tag "$image:test" "$work/build"
digest=$("${store[@]}" image inspect "$image:test" --format '{{.Digest}}')
printf 'Synthetic provider image %s@%s\n' "$image" "$digest"
"${store[@]}" system service --time 0 "unix://$work/podman.sock" > "$work/engine.log" 2>&1 &
engine=$!
for attempt in {1..50}; do
    [[ -S "$work/podman.sock" ]] && break
    sleep 0.1
done
if ! (
    cd driver
    STRIX_GO_PODMAN_SOCKET="$work/podman.sock" STRIX_GO_PODMAN_IMAGE="$image@$digest" \
        go test -mod=readonly -v -count=1 -timeout=4m ./internal/podman -run '^TestRealRootlessLifecycle$'
); then
    cat "$work/engine.log"
    "${store[@]}" ps --all
    exit 1
fi
