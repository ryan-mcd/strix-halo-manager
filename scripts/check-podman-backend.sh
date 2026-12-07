#!/usr/bin/env bash
# Run the Rust backend against a disposable rootless Podman service and a
# synthetic OpenAI-compatible server. No real models or inference are used.
set -euo pipefail
work=$(mktemp -d)
service_pid=
store=(podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs)
cleanup() {
    if [[ -n "$service_pid" ]]; then
        kill "$service_pid" 2>/dev/null || true
        wait "$service_pid" 2>/dev/null || true
    fi
    if [[ -d "$work/storage" && -d "$work/runroot" ]]; then
        "${store[@]}" rm --force --all --time 1 >/dev/null 2>&1 || true
    fi
    podman unshare rm -rf "$work" 2>/dev/null || true
}
trap cleanup EXIT
chmod 755 "$work"
mkdir -p "$work/build" "$work/code/cargo" "$work/storage" "$work/runroot"
cat > "$work/build/fixture.rs" <<'RS'
use std::{fs, io::{Read, Write}, net::TcpListener};
fn main() {
    assert!(!fs::read("/models/model.gguf").unwrap().is_empty());
    assert_eq!(fs::read("/run/secrets/ai-box-api-key").unwrap(), b"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
    let listener = TcpListener::bind("0.0.0.0:8080").unwrap();
    for connection in listener.incoming() {
        let mut connection = connection.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
            let mut byte = [0];
            if connection.read_exact(&mut byte).is_err() { break; }
            request.push(byte[0]);
        }
        let request = String::from_utf8_lossy(&request);
        if request.starts_with("POST ") {
            let length = request.lines().find_map(|line| line.strip_prefix("content-length: ")).and_then(|value| value.trim().parse::<usize>().ok()).unwrap_or(0);
            assert!(length <= 8192);
            let mut body = vec![0; length];
            connection.read_exact(&mut body).unwrap();
        }
        let authenticated = request.lines().any(|line| line.eq_ignore_ascii_case("authorization: Bearer xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"));
        let (status, content_type, body) = if !authenticated {
            ("401 Unauthorized", "application/json", "")
        } else if request.starts_with("GET /health ") {
            ("200 OK", "application/json", "{\"status\":\"ok\"}")
        } else if request.starts_with("GET /v1/models ") {
            ("200 OK", "application/json", "{\"data\":[{\"id\":\"fixture\"}]}")
        } else if request.starts_with("GET /metrics ") {
            ("200 OK", "text/plain", "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n")
        } else if request.starts_with("POST /v1/chat/completions ") {
            ("200 OK", "text/event-stream", "data: {\"model\":\"fixture\",\"choices\":[{\"delta\":{\"content\":\"discarded\"}}]}\n\ndata: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n")
        } else { ("404 Not Found", "application/json", "") };
        let _ = write!(connection, "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    }
}
RS
podman run --rm --network none --userns keep-id --user "$(id -u):$(id -g)" \
    -v "$work/build:/work:z" -w /work --entrypoint rustc localhost/strix-builder:musl-fixed \
    --target x86_64-unknown-linux-musl -O fixture.rs -o fixture
cat > "$work/build/Containerfile" <<'EOF'
FROM scratch
COPY fixture /usr/bin/llama-server
ENTRYPOINT ["/usr/bin/llama-server"]
EOF
"${store[@]}" build --quiet --network none -t localhost/strix-backend-fixture:test "$work/build" > /dev/null
digest=$("${store[@]}" image inspect localhost/strix-backend-fixture:test --format '{{.Digest}}')
"${store[@]}" system service --time 0 "unix://$work/api.sock" > "$work/service.log" 2>&1 &
service_pid=$!
for attempt in {1..50}; do
    [[ -S "$work/api.sock" ]] && break
    sleep 0.1
done
cp Cargo.toml Cargo.lock rust-toolchain.toml "$work/code/"
cp -a src web fixtures "$work/code/"
cp -a /tmp/strix-manager-toolchain/cargo/registry "$work/code/cargo/"
if [[ -n "${STRIX_TEST_CARGO_CACHE:-}" ]]; then
    cp -a --reflink=auto "$STRIX_TEST_CARGO_CACHE" "$work/code/target"
fi
podman run --rm --network none --userns keep-id --user "$(id -u):$(id -g)" \
    -v "$work/code:/work:z" -w /work -e CARGO_HOME=/work/cargo --entrypoint /bin/sh \
    -e "STRIX_TEST_RELEASE_IMAGE=${STRIX_TEST_RELEASE_IMAGE:-0}" \
    localhost/strix-builder:musl-fixed -c 'cargo test --locked --offline --lib --no-run --message-format=json > /work/messages.json && if [ "$STRIX_TEST_RELEASE_IMAGE" = 1 ]; then cargo build --locked --offline --release --bin strix-manager --bin strix-gateway --bin strix-admission; else cargo build --locked --offline --bin strix-manager --bin strix-gateway --bin strix-admission; fi'
test_binary=$(python3 - "$work/code/messages.json" "$work/code" <<'PY'
import json
import sys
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
if [[ "${STRIX_TEST_PRIVATE_NETWORK:-0}" == 1 ]]; then
    network="strix-fixture-$(basename "$work" | tr '[:upper:]' '[:lower:]' | tr -cd 'a-z0-9')"
    "${store[@]}" network create --internal "$network" >/dev/null
    egress=
    if [[ "${STRIX_TEST_CONSOLE_HUB:-0}" == 1 ]]; then
        egress="$network-egress"
        "${store[@]}" network create "$egress" >/dev/null
    elif [[ "${STRIX_TEST_CONSOLE_HUB:-0}" != 0 ]]; then
        printf 'STRIX_TEST_CONSOLE_HUB must be 0 or 1\n' >&2
        exit 1
    fi
    "${store[@]}" network inspect "$network" > "$work/network.json"
    read -r network_id provider_ip < <(python3 - "$work/network.json" <<'PY'
import ipaddress, json, sys
network = json.load(open(sys.argv[1]))[0]
print(network['id'], ipaddress.ip_network(network['subnets'][0]['subnet']).network_address + 42)
PY
)
    mkdir "$work/test-runner"
    cp "$test_binary" "$work/test-runner/test"
    cat > "$work/test-runner/Containerfile" <<'EOF'
FROM scratch
COPY test /test
ENTRYPOINT ["/test"]
EOF
    "${store[@]}" build --quiet --network none -t localhost/strix-private-test:test "$work/test-runner" >/dev/null
    "${store[@]}" run --rm --network "$network" --userns keep-id --user "$(id -u):$(id -g)" \
        --group-add keep-groups --read-only --cap-drop all --security-opt no-new-privileges \
        --security-opt label=disable --device /dev/kfd --device /dev/dri/renderD128 \
        -v "$work:$work" -e "STRIX_REAL_WORKDIR=$work" -e "STRIX_REAL_PODMAN_SOCKET=$work/api.sock" \
        -e "STRIX_REAL_IMAGE=localhost/strix-backend-fixture@$digest" \
        -e "STRIX_REAL_PRIVATE_NETWORK_NAME=$network" -e "STRIX_REAL_PRIVATE_NETWORK_ID=$network_id" \
        -e "STRIX_REAL_PRIVATE_PROVIDER_IP=$provider_ip" localhost/strix-private-test:test \
        --ignored --exact podman_backend::tests::real_podman_backend_lifecycle --nocapture
    STRIX_KUBE_WORK="$work" STRIX_KUBE_NETWORK="$network" STRIX_KUBE_NETWORK_ID="$network_id" \
    STRIX_KUBE_EGRESS="$egress" STRIX_KUBE_PROVIDER_IP="$provider_ip" STRIX_KUBE_PROVIDER_IMAGE="localhost/strix-backend-fixture@$digest" \
        bash scripts/check-podman-private-kube.sh
    exit 0
elif [[ "${STRIX_TEST_PRIVATE_NETWORK:-0}" != 0 ]]; then
    printf 'STRIX_TEST_PRIVATE_NETWORK must be 0 or 1\n' >&2
    exit 1
else
    STRIX_REAL_WORKDIR="$work" STRIX_REAL_PODMAN_SOCKET="$work/api.sock" \
    STRIX_REAL_IMAGE="localhost/strix-backend-fixture@$digest" \
        "$test_binary" --ignored --exact podman_backend::tests::real_podman_backend_lifecycle --nocapture
fi

# Exercise the actual console and gateway containers against the same isolated
# service. All model data and credentials below are disposable fixtures.
mkdir -p "$work/console-image" "$work/console-app/config" "$work/console-app/journal" \
    "$work/console-app/models" "$work/console-app/offline" "$work/console-app/state"
chmod 700 "$work/console-app" "$work/console-app/config" "$work/console-app/journal" \
    "$work/console-app/models" "$work/console-app/offline" "$work/console-app/state"
cp "$work/code/target/debug/strix-manager" "$work/code/target/debug/strix-gateway" \
    "$work/code/target/debug/strix-admission" "$work/console-image/"
console_base=$(awk '$1 == "FROM" && $3 == "AS" && $4 == "console" {print $2}' Containerfile)
[[ "$console_base" == *@sha256:* ]]
base_id=$(podman image inspect "$console_base" --format '{{.Id}}')
podman save --format docker-archive -o "$work/console-base.tar" "$console_base" > /dev/null
"${store[@]}" load -i "$work/console-base.tar" > /dev/null
"${store[@]}" image inspect "$base_id" > /dev/null
STRIX_FIXTURE_BASE_ID="$base_id" STRIX_FIXTURE_CONTAINERFILE="$work/console-image/Containerfile" python3 - <<'PY'
import os
from pathlib import Path
text = Path('Containerfile').read_text()
stages = text.split(' AS console\n')
if len(stages) != 2:
    raise SystemExit('expected exactly one console stage')
stage = stages[1]
source = 'COPY --from=builder /source/target/release/'
if stage.count(source) != 3:
    raise SystemExit('unexpected console executable copies')
stage = stage.replace(source, 'COPY ')
Path(os.environ['STRIX_FIXTURE_CONTAINERFILE']).write_text('FROM ' + os.environ['STRIX_FIXTURE_BASE_ID'] + ' AS console\n' + stage)
PY
"${store[@]}" build --quiet --network none -t localhost/strix-console-fixture:test "$work/console-image" > /dev/null
read -r console_port gateway_port control_port provider_port < <(python3 - <<'PY'
import socket
sockets = [socket.socket() for _ in range(4)]
for sock in sockets: sock.bind(('127.0.0.1', 0))
print(*(sock.getsockname()[1] for sock in sockets))
PY
)
STRIX_FIXTURE_ROOT="$work/console-app" STRIX_FIXTURE_IMAGE="localhost/strix-backend-fixture@$digest" \
STRIX_FIXTURE_SOCKET="$work/api.sock" STRIX_FIXTURE_CONTROL_PORT="$control_port" \
STRIX_FIXTURE_PROVIDER_PORT="$provider_port" python3 - <<'PY'
import json, os, pathlib, secrets
root = pathlib.Path(os.environ['STRIX_FIXTURE_ROOT'])
catalog = json.loads(pathlib.Path('fixtures/catalog.json').read_text())
model, runtime = catalog['models'][0], catalog['runtimes'][0]
model['format'] = 'gguf'
model['files'][0]['path'] = 'model.gguf'
runtime['adapter'] = 'ai_box_gguf_v1'
runtime['formats'] = ['gguf']
runtime['image'] = os.environ['STRIX_FIXTURE_IMAGE']
profile = {'schema':1, 'id':'fixture', 'model':model['reference'], 'runtime':runtime['reference'], 'alias':'fixture', 'settings':{k:v['default'] for k,v in runtime['parameters'].items()}}
catalog = {'models':[model], 'runtimes':[runtime]}
source = root / 'offline' / model['reference']['id'] / model['reference']['revision']
source.mkdir(parents=True)
(source / 'model.gguf').write_bytes(pathlib.Path('fixtures/model.bin').read_bytes())
for name in ('operator', 'viewer', 'gateway'):
    (root / name).write_text(secrets.token_hex(32))
(root / 'provider').write_text('x' * 32)
config = {'socket':os.environ['STRIX_FIXTURE_SOCKET'], 'installation_id':'console-fixture', 'artifact_store':str(root / 'models'), 'offline_source':str(root / 'offline'), 'hub_ca_bundle':None, 'journal':str(root / 'journal'), 'serving_credential':str(root / 'provider'), 'gateway_credential':str(root / 'gateway'), 'gateway_control':'127.0.0.1:' + os.environ['STRIX_FIXTURE_CONTROL_PORT'], 'provider':'127.0.0.1:' + os.environ['STRIX_FIXTURE_PROVIDER_PORT'], 'artifact_owner_uid':os.getuid(), 'selinux_shared_relabel':True, 'memory_reserve_bytes':2147483648, 'runtime_overhead_bytes':0, 'gpu':{'kind':'direct','render_node':'/dev/dri/renderD128'}, 'api_mode':'rootless', 'network':'pasta', 'plans':[{'profile':profile,'model':model,'runtime':runtime}]}
for name, value in [('catalog.json',catalog), ('profile.json',profile), ('config/backend.json',config)]:
    (root / name).write_text(json.dumps(value))
PY
"${store[@]}" run -d --name strix-fixture-gateway --network host --userns keep-id \
    --user "$(id -u):$(id -g)" --read-only --cap-drop all --security-opt no-new-privileges \
    --security-opt label=disable --mount "type=bind,src=$work/console-app,dst=$work/console-app,ro" \
    -e "STRIX_GATEWAY_LISTEN=127.0.0.1:$gateway_port" -e "STRIX_GATEWAY_CONTROL=127.0.0.1:$control_port" \
    -e "STRIX_GATEWAY_TARGET=127.0.0.1:$provider_port" -e "STRIX_GATEWAY_TOKEN_FILE=$work/console-app/gateway" \
    -e "STRIX_GATEWAY_SERVING_CREDENTIAL=$work/console-app/provider" --entrypoint /strix-gateway localhost/strix-console-fixture:test >/dev/null
"${store[@]}" run -d --name strix-fixture-console --network host --userns keep-id \
    --user "$(id -u):$(id -g)" --group-add keep-groups --read-only --cap-drop all \
    --security-opt no-new-privileges --security-opt label=disable --device /dev/kfd --device /dev/dri/renderD128 \
    --mount "type=bind,src=$work,dst=$work" --mount "type=bind,src=$work/console-app/config,dst=/config,ro" \
    -e STRIX_BACKEND=podman-experimental -e STRIX_PODMAN_CONFIG=/config/backend.json \
    -e "STRIX_CATALOG_FILE=$work/console-app/catalog.json" -e "STRIX_STATE=$work/console-app/state" \
    -e "STRIX_OPERATOR_FILE=$work/console-app/operator" -e "STRIX_VIEWER_FILE=$work/console-app/viewer" \
    -e "STRIX_LISTEN=127.0.0.1:$console_port" -e STRIX_ORIGIN=https://fixture.invalid \
    localhost/strix-console-fixture:test >/dev/null
if ! STRIX_FIXTURE_ROOT="$work/console-app" STRIX_FIXTURE_PODMAN_ROOT="$work/storage" \
    STRIX_FIXTURE_PODMAN_RUNROOT="$work/runroot" STRIX_FIXTURE_CONSOLE_PORT="$console_port" \
    STRIX_FIXTURE_GATEWAY_PORT="$gateway_port" python3 scripts/check-podman-console-api.py; then
    "${store[@]}" logs strix-fixture-console >&2 || true
    "${store[@]}" logs strix-fixture-gateway >&2 || true
    exit 1
fi
for container in strix-fixture-console strix-fixture-gateway; do
    "${store[@]}" stop --time 4 "$container" > /dev/null
    exit_code=$("${store[@]}" inspect --format '{{.State.ExitCode}}' "$container")
    [[ "$exit_code" == 0 ]] || { printf 'fixture %s exited with %s\n' "$container" "$exit_code" >&2; exit 1; }
done
