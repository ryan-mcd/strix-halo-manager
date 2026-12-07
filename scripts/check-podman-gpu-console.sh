#!/usr/bin/env bash
# Called by check-podman-gpu.sh with a disposable work directory and service.
set -euo pipefail
: "${STRIX_GPU_FIXTURE_WORK:?}"
: "${STRIX_GPU_FIXTURE_IMAGE:?}"
: "${STRIX_GPU_FIXTURE_INSTALLATION:?}"
: "${STRIX_GPU_MODEL:?}"
work=$STRIX_GPU_FIXTURE_WORK
store=(podman --root "$work/console-storage" --runroot "$work/console-runroot" --storage-driver vfs)
mkdir -p "$work/console-storage" "$work/console-runroot" "$work/console-image"
if [[ "${STRIX_GPU_GENERATOR_TEST:-0}" == 1 ]]; then
    [[ "$STRIX_GPU_FIXTURE_IMAGE" == 'docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20' ]]
    python3 scripts/prepare-podman-smollm.py --root "$work/console-app" --model "$STRIX_GPU_MODEL" \
        --socket "$work/api.sock" --installation "$STRIX_GPU_FIXTURE_INSTALLATION"
    mkdir "$work/console-app/config"
    cp "$work/console-app/backend.json" "$work/console-app/config/backend.json"
    secret_dir="$work/console-app/secrets"
    fixture_secrets=secrets
else
    mkdir -p "$work/console-app/config" "$work/console-app/journal" "$work/console-app/models" \
        "$work/console-app/offline" "$work/console-app/state"
    secret_dir="$work/console-app"
    fixture_secrets=.
fi
chmod 700 "$work/console-app" "$work/console-app/config" "$work/console-app/journal" \
    "$work/console-app/models" "$work/console-app/offline" "$work/console-app/state"
fixture_image=localhost/strix-gpu-console-fixture:test
if [[ -n "${STRIX_GPU_CONSOLE_IMAGE:-}" ]]; then
    source_id=$(podman image inspect "$STRIX_GPU_CONSOLE_IMAGE" --format '{{.Id}}')
    podman save --format docker-archive -o "$work/console-image.tar" "$STRIX_GPU_CONSOLE_IMAGE" >/dev/null
    "${store[@]}" load -i "$work/console-image.tar" >/dev/null
    [[ "$("${store[@]}" image inspect "$STRIX_GPU_CONSOLE_IMAGE" --format '{{.Id}}')" == "$source_id" ]]
    fixture_image=$STRIX_GPU_CONSOLE_IMAGE
else
cp "$work/code/target/debug/strix-manager" "$work/code/target/debug/strix-gateway" \
    "$work/code/target/debug/strix-admission" "$work/console-image/"
console_base=$(awk '$1 == "FROM" && $3 == "AS" && $4 == "console" {print $2}' Containerfile)
[[ "$console_base" == *@sha256:* ]]
base_id=$(podman image inspect "$console_base" --format '{{.Id}}')
podman save --format docker-archive -o "$work/console-base.tar" "$console_base" >/dev/null
"${store[@]}" load -i "$work/console-base.tar" >/dev/null
"${store[@]}" image inspect "$base_id" >/dev/null
STRIX_FIXTURE_BASE_ID="$base_id" STRIX_FIXTURE_CONTAINERFILE="$work/console-image/Containerfile" python3 - <<'PY'
import os
from pathlib import Path
stages = Path('Containerfile').read_text().split(' AS console\n')
if len(stages) != 2:
    raise SystemExit('expected exactly one console stage')
source = 'COPY --from=builder /source/target/release/'
if stages[1].count(source) != 3:
    raise SystemExit('unexpected console executable copies')
Path(os.environ['STRIX_FIXTURE_CONTAINERFILE']).write_text('FROM ' + os.environ['STRIX_FIXTURE_BASE_ID'] + ' AS console\n' + stages[1].replace(source, 'COPY '))
PY
"${store[@]}" build --quiet --network none -t localhost/strix-gpu-console-fixture:test "$work/console-image" >/dev/null
fi
read -r console_port gateway_port control_port provider_port < <(python3 - <<'PY'
import socket
sockets = [socket.socket() for _ in range(4)]
for sock in sockets: sock.bind(('127.0.0.1', 0))
print(*(sock.getsockname()[1] for sock in sockets))
PY
)
if [[ "${STRIX_GPU_GENERATOR_TEST:-0}" == 1 ]]; then
    STRIX_FIXTURE_CONTROL_PORT="$control_port" STRIX_FIXTURE_PROVIDER_PORT="$provider_port" \
        python3 - "$work/console-app/config/backend.json" <<'PY'
import json, os, sys
from pathlib import Path
p = Path(sys.argv[1])
config = json.loads(p.read_text())
config['gateway_control'] = '127.0.0.1:' + os.environ['STRIX_FIXTURE_CONTROL_PORT']
config['provider'] = '127.0.0.1:' + os.environ['STRIX_FIXTURE_PROVIDER_PORT']
p.write_text(json.dumps(config))
PY
else
STRIX_FIXTURE_ROOT="$work/console-app" STRIX_FIXTURE_SOCKET="$work/api.sock" \
STRIX_FIXTURE_CONTROL_PORT="$control_port" STRIX_FIXTURE_PROVIDER_PORT="$provider_port" python3 - <<'PY'
import json, os, pathlib, secrets, shutil
root = pathlib.Path(os.environ['STRIX_FIXTURE_ROOT'])
catalog = json.loads(pathlib.Path('fixtures/catalog.json').read_text())
model, runtime = catalog['models'][0], catalog['runtimes'][0]
model['format'] = 'gguf'
model['files'][0].update(path='model.gguf', bytes=105454432, digest='2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d')
runtime['adapter'] = 'llama_cpp_local_v1' if os.environ.get('STRIX_GPU_ADAPTER') == 'local' else 'ai_box_gguf_v1'
runtime['formats'] = ['gguf']
runtime['image'] = os.environ['STRIX_GPU_FIXTURE_IMAGE']
profile = {'schema':1, 'id':'fixture', 'model':model['reference'], 'runtime':runtime['reference'], 'alias':'fixture', 'settings':{k:v['default'] for k,v in runtime['parameters'].items()}}
catalog = {'models':[model], 'runtimes':[runtime]}
source = root / 'offline' / model['reference']['id'] / model['reference']['revision']
source.mkdir(parents=True)
shutil.copyfile(os.environ['STRIX_GPU_MODEL'], source / 'model.gguf')
for name in ('operator', 'viewer', 'gateway'):
    (root / name).write_text(secrets.token_hex(32))
(root / 'provider').write_text('x' * 32)
config = {'socket':os.environ['STRIX_FIXTURE_SOCKET'], 'installation_id':os.environ['STRIX_GPU_FIXTURE_INSTALLATION'], 'artifact_store':str(root / 'models'), 'offline_source':str(root / 'offline'), 'hub_ca_bundle':None, 'journal':str(root / 'journal'), 'serving_credential':str(root / 'provider'), 'gateway_credential':str(root / 'gateway'), 'gateway_control':'127.0.0.1:' + os.environ['STRIX_FIXTURE_CONTROL_PORT'], 'provider':'127.0.0.1:' + os.environ['STRIX_FIXTURE_PROVIDER_PORT'], 'artifact_owner_uid':os.getuid(), 'selinux_shared_relabel':True, 'memory_reserve_bytes':2147483648, 'runtime_overhead_bytes':0, 'gpu':{'kind':'direct','render_node':'/dev/dri/renderD128'}, 'api_mode':'rootless', 'network':'pasta', 'plans':[{'profile':profile,'model':model,'runtime':runtime}]}
for name, value in [('catalog.json',catalog), ('profile.json',profile), ('config/backend.json',config)]:
    (root / name).write_text(json.dumps(value))
PY
fi
"${store[@]}" run -d --name strix-fixture-gateway --network host --userns keep-id \
    --user "$(id -u):$(id -g)" --read-only --cap-drop all --security-opt no-new-privileges \
    --security-opt label=disable --mount "type=bind,src=$work/console-app,dst=$work/console-app,ro" \
    -e "STRIX_GATEWAY_LISTEN=127.0.0.1:$gateway_port" -e "STRIX_GATEWAY_CONTROL=127.0.0.1:$control_port" \
    -e "STRIX_GATEWAY_TARGET=127.0.0.1:$provider_port" -e "STRIX_GATEWAY_TOKEN_FILE=$secret_dir/gateway" \
    -e "STRIX_GATEWAY_SERVING_CREDENTIAL=$secret_dir/provider" --entrypoint /strix-gateway "$fixture_image" >/dev/null
"${store[@]}" run -d --name strix-fixture-console --network host --userns keep-id \
    --user "$(id -u):$(id -g)" --group-add keep-groups --read-only --cap-drop all \
    --security-opt no-new-privileges --security-opt label=disable --device /dev/kfd --device /dev/dri/renderD128 \
    --mount "type=bind,src=$work,dst=$work" --mount "type=bind,src=$work/console-app/config,dst=/config,ro" \
    -e STRIX_BACKEND=podman-experimental -e STRIX_PODMAN_CONFIG=/config/backend.json \
    -e "STRIX_CATALOG_FILE=$work/console-app/catalog.json" -e "STRIX_STATE=$work/console-app/state" \
    -e "STRIX_OPERATOR_FILE=$secret_dir/operator" -e "STRIX_VIEWER_FILE=$secret_dir/viewer" \
    -e "STRIX_LISTEN=127.0.0.1:$console_port" -e STRIX_ORIGIN=https://fixture.invalid \
    "$fixture_image" >/dev/null
if ! STRIX_FIXTURE_ROOT="$work/console-app" STRIX_FIXTURE_PODMAN_ROOT="$work/console-storage" \
    STRIX_FIXTURE_PODMAN_RUNROOT="$work/console-runroot" STRIX_FIXTURE_CONSOLE_PORT="$console_port" \
    STRIX_FIXTURE_GATEWAY_PORT="$gateway_port" STRIX_FIXTURE_PROVIDER_SHARED=1 STRIX_FIXTURE_REAL_MODEL=1 \
    STRIX_FIXTURE_BIFROST="${STRIX_GPU_BIFROST_TEST:-0}" \
    STRIX_FIXTURE_SECRETS="$fixture_secrets" \
    STRIX_FIXTURE_INSTALLATION_ID="$STRIX_GPU_FIXTURE_INSTALLATION" python3 scripts/check-podman-console-api.py; then
    "${store[@]}" logs strix-fixture-console >&2 || true
    "${store[@]}" logs strix-fixture-gateway >&2 || true
    exit 1
fi
for name in strix-fixture-console strix-fixture-gateway; do
    "${store[@]}" stop --time 4 "$name" >/dev/null
    exit_code=$("${store[@]}" inspect --format '{{.State.ExitCode}}' "$name")
    [[ "$exit_code" == 0 ]] || { printf 'fixture %s exited with %s\n' "$name" "$exit_code" >&2; exit 1; }
done
