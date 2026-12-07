#!/usr/bin/env bash
# Opt-in hardware diagnostic. Uses a disposable rootless Podman store by default,
# or a uniquely named temporary container in the current user's store when
# explicitly configured. Uses the fixed SmolLM2 GGUF digest; downloads nothing.
set -euo pipefail
: "${STRIX_GPU_MODEL:?set STRIX_GPU_MODEL to the verified SmolLM2 GGUF}"
: "${STRIX_GPU_IMAGE:?set STRIX_GPU_IMAGE to an already-cached llama image}"
work=$(mktemp -d)
service_pid=
log_pid=
store=(podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs)
installation="gpufix-$(basename "$work" | tr '[:upper:]' '[:lower:]' | tr -cd 'a-z0-9')"
container="strix-$installation"
web_installation="${installation}web"
shared_store=${STRIX_GPU_SHARED_STORE:-0}
if [[ "$shared_store" == 1 ]]; then
    store=(podman)
    for candidate in "$container" "strix-$web_installation"; do
        if "${store[@]}" container exists "$candidate"; then
            printf 'Temporary container name already exists: %s\n' "$candidate" >&2
            exit 1
        fi
    done
elif [[ "$shared_store" != 0 ]]; then
    printf 'STRIX_GPU_SHARED_STORE must be 0 or 1\n' >&2
    exit 1
fi
cleanup() {
    [[ -z "$log_pid" ]] || { kill "$log_pid" 2>/dev/null || true; wait "$log_pid" 2>/dev/null || true; }
    [[ -z "$service_pid" ]] || { kill "$service_pid" 2>/dev/null || true; wait "$service_pid" 2>/dev/null || true; }
    if [[ "$shared_store" == 1 ]]; then
        "${store[@]}" rm --force --time 1 "$container" >/dev/null 2>&1 || true
        "${store[@]}" rm --force --time 1 "strix-$web_installation" >/dev/null 2>&1 || true
    elif [[ -d "$work/storage" && -d "$work/runroot" ]]; then
        "${store[@]}" rm --force --all --time 1 >/dev/null 2>&1 || true
    fi
    if [[ -d "$work/console-storage" && -d "$work/console-runroot" ]]; then
        podman --root "$work/console-storage" --runroot "$work/console-runroot" --storage-driver vfs rm --force --all --time 1 >/dev/null 2>&1 || true
    fi
    podman unshare rm -rf "$work" 2>/dev/null || true
}
trap cleanup EXIT
chmod 755 "$work"
mkdir -p "$work/storage" "$work/runroot" "$work/code/cargo"
printf '%s  %s\n' '2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d' "$STRIX_GPU_MODEL" | sha256sum -c -
podman image inspect "$STRIX_GPU_IMAGE" >/dev/null
if [[ "$shared_store" == 0 ]]; then
    podman save --format docker-archive -o "$work/runtime.tar" "$STRIX_GPU_IMAGE" >/dev/null
    "${store[@]}" load -i "$work/runtime.tar" >/dev/null
    rm "$work/runtime.tar"
fi
digest=$("${store[@]}" image inspect "$STRIX_GPU_IMAGE" --format '{{.Digest}}')
repository=${STRIX_GPU_IMAGE%:*}
digest=${STRIX_GPU_PLATFORM_DIGEST:-$digest}
[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]
tag_id=$("${store[@]}" image inspect "$STRIX_GPU_IMAGE" --format '{{.Id}}')
digest_id=$("${store[@]}" image inspect "$repository@$digest" --format '{{.Id}}')
[[ "$tag_id" == "$digest_id" ]]
"${store[@]}" system service --time 0 "unix://$work/api.sock" > "$work/service.log" 2>&1 &
service_pid=$!
for attempt in {1..50}; do
    [[ -S "$work/api.sock" ]] && break
    sleep 0.1
done
cp Cargo.toml Cargo.lock rust-toolchain.toml "$work/code/"
cp -a src web fixtures "$work/code/"
cp -a /tmp/strix-manager-toolchain/cargo/registry "$work/code/cargo/"
podman run --rm --network none --userns keep-id --user "$(id -u):$(id -g)" \
    -v "$work/code:/work:z" -w /work -e CARGO_HOME=/work/cargo \
    -e "STRIX_GPU_CONSOLE_TEST=${STRIX_GPU_CONSOLE_TEST:-0}" \
    -e "STRIX_GPU_CONSOLE_IMAGE=${STRIX_GPU_CONSOLE_IMAGE:-}" --entrypoint /bin/sh \
    localhost/strix-builder:musl-fixed -c 'cargo test --locked --offline --lib --no-run --message-format=json > /work/messages.json && if [ "$STRIX_GPU_CONSOLE_TEST" = 1 ] && [ -z "$STRIX_GPU_CONSOLE_IMAGE" ]; then cargo build --locked --offline --bin strix-manager --bin strix-gateway --bin strix-admission; fi'
test_binary=$(python3 - "$work/code/messages.json" "$work/code" <<'PY'
import json, sys
from pathlib import Path
for line in Path(sys.argv[1]).read_text().splitlines():
    item = json.loads(line)
    if item.get('reason') == 'compiler-artifact' and item.get('profile', {}).get('test') and item.get('target', {}).get('name') == 'strix_manager' and item.get('executable'):
        print(str(Path(sys.argv[2]) / item['executable'].removeprefix('/work/')))
        break
else:
    raise SystemExit('test binary not found')
PY
)
(
    for attempt in {1..1800}; do
        if "${store[@]}" container exists "$container"; then
            "${store[@]}" logs --follow "$container" > "$work/runtime.log" 2>&1 || true
            exit
        fi
        sleep 0.1
    done
) &
log_pid=$!
if STRIX_REAL_WORKDIR="$work" STRIX_REAL_PODMAN_SOCKET="$work/api.sock" \
    STRIX_REAL_IMAGE="$repository@$digest" STRIX_REAL_MODEL="$STRIX_GPU_MODEL" \
    STRIX_REAL_INSTALLATION_ID="$installation" \
    "$test_binary" --ignored --exact podman_backend::tests::real_podman_backend_lifecycle --nocapture; then
    result=0
else
    result=$?
    service_evidence=$(mktemp /tmp/strix-podman-gpu-service.XXXXXX.log)
    cp "$work/service.log" "$service_evidence"
    printf 'Podman service log copied to %s\n' "$service_evidence"
    if "${store[@]}" container exists "$container"; then
        "${store[@]}" inspect --format '{{json .State}}' "$container" >&2 || true
        "${store[@]}" logs "$container" > "$work/runtime.log" 2>&1 || true
    fi
fi
kill "$log_pid" 2>/dev/null || true
wait "$log_pid" 2>/dev/null || true
log_pid=
if [[ -f "$work/runtime.log" ]]; then
    evidence=$(mktemp /tmp/strix-podman-gpu-runtime.XXXXXX.log)
    cp "$work/runtime.log" "$evidence"
    printf 'Runtime log copied to %s\n' "$evidence"
    if [[ "$result" == 0 && "${STRIX_GPU_TEST_TRACE:-0}" == 1 && "${STRIX_EXPECT_RUNTIME_FAILURE:-0}" != 1 ]]; then
        if grep -Eiq '(Vulkan|ROCm|HIP|CUDA)[0-9]+.*(Radeon|gfx1151|RADV)' "$evidence" && \
           grep -Eiq 'offloaded [1-9][0-9]*/[0-9]+ layers to GPU' "$evidence"; then
            printf 'PASS: runtime reported a Radeon GPU device and layer offload\n'
        else
            printf 'GPU offload was not established by the runtime log\n' >&2
            result=1
        fi
    fi
elif [[ "$result" == 0 && "${STRIX_GPU_TEST_TRACE:-0}" == 1 && "${STRIX_EXPECT_RUNTIME_FAILURE:-0}" != 1 ]]; then
    printf 'GPU offload was not established: runtime log is missing\n' >&2
    result=1
fi
if [[ "$result" == 0 && "${STRIX_GPU_CONSOLE_TEST:-0}" == 1 ]]; then
    [[ "$shared_store" == 1 && "${STRIX_EXPECT_RUNTIME_FAILURE:-0}" == 0 ]]
    STRIX_GPU_FIXTURE_WORK="$work" STRIX_GPU_FIXTURE_IMAGE="$repository@$digest" \
        STRIX_GPU_FIXTURE_INSTALLATION="$web_installation" \
        bash scripts/check-podman-gpu-console.sh || result=$?
fi
exit "$result"
