#!/usr/bin/env bash
# Start the prepared rootless POC. The Podman API must already be running.
set -euo pipefail

if [[ $# != 2 ]]; then
    printf 'Usage: %s /absolute/path/to/strix-direct https://console-host\n' "$0" >&2
    exit 2
fi
root=$(realpath -e -- "$1")
origin=$2
image=${STRIX_POC_IMAGE:-localhost/strix-manager:test}
gateway_port=${STRIX_POC_GATEWAY_PORT:-18081}
if [[ "$root" == *','* || "$root" == *$'\n'* || "$origin" != https://* ]]; then
    printf 'Use a path without commas or newlines and an HTTPS origin.\n' >&2
    exit 2
fi

settings=$(python3 - "$root/backend.json" "$gateway_port" <<'PY'
import ipaddress, json, pathlib, re, sys
config = json.loads(pathlib.Path(sys.argv[1]).read_text())
port = int(sys.argv[2])
if not 1 <= port <= 65535:
    raise SystemExit('invalid gateway port')
if config['api_mode'] != 'rootless' or config['network'] != 'pasta':
    raise SystemExit('this helper expects the prepared rootless pasta configuration')
socket = pathlib.Path(config['socket'])
if not socket.is_absolute() or not socket.is_socket():
    raise SystemExit('start the configured Podman API before running this helper')
if ',' in str(socket) or '\n' in str(socket):
    raise SystemExit('socket path cannot contain commas or newlines')
render = config['gpu'].get('render_node', '')
if config['gpu'].get('kind') != 'direct' or not re.fullmatch(r'/dev/dri/renderD[0-9]+', render):
    raise SystemExit('this helper expects a configured direct render device')
for key in ('provider', 'gateway_control'):
    address, separator, number = config[key].rpartition(':')
    if not separator or not ipaddress.ip_address(address).is_loopback or not 1 <= int(number) <= 65535:
        raise SystemExit(f'{key} must be a loopback address and valid port')
print(socket.parent)
print(config['provider'])
print(config['gateway_control'])
print(render)
PY
)
mapfile -t values <<< "$settings"
api_dir=${values[0]}
provider=${values[1]}
control=${values[2]}
render_node=${values[3]}
for name in strix-direct-gateway strix-direct-console; do
    if podman container exists "$name"; then
        printf '%s already exists; use podman start or remove it first.\n' "$name" >&2
        exit 1
    fi
done

gateway_created=0
console_created=0
cleanup() {
    if [[ $console_created == 1 ]]; then
        podman rm -f strix-direct-console >/dev/null 2>&1 || true
    fi
    if [[ $gateway_created == 1 ]]; then
        podman rm -f strix-direct-gateway >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT
podman run -d --name strix-direct-gateway --network host \
    --userns keep-id --user "$(id -u):$(id -g)" --read-only \
    --cap-drop=all --security-opt no-new-privileges --security-opt label=disable \
    --mount "type=bind,src=$root/secrets/gateway,dst=$root/secrets/gateway,ro" \
    --mount "type=bind,src=$root/secrets/provider,dst=$root/secrets/provider,ro" \
    -e "STRIX_GATEWAY_LISTEN=127.0.0.1:$gateway_port" -e "STRIX_GATEWAY_CONTROL=$control" \
    -e "STRIX_GATEWAY_TARGET=$provider" -e "STRIX_GATEWAY_TOKEN_FILE=$root/secrets/gateway" \
    -e "STRIX_GATEWAY_SERVING_CREDENTIAL=$root/secrets/provider" --entrypoint /strix-gateway "$image" >/dev/null
gateway_created=1
podman run -d --name strix-direct-console --network host \
    --userns keep-id --user "$(id -u):$(id -g)" --group-add keep-groups \
    --read-only --cap-drop=all --security-opt no-new-privileges --security-opt label=disable \
    --device /dev/kfd --device "$render_node" \
    --mount "type=bind,src=$root,dst=$root" --mount "type=bind,src=$api_dir,dst=$api_dir,ro" \
    -e STRIX_BACKEND=podman-experimental -e "STRIX_PODMAN_CONFIG=$root/backend.json" \
    -e "STRIX_CATALOG_FILE=$root/catalog.json" -e "STRIX_STATE=$root/state" \
    -e "STRIX_OPERATOR_FILE=$root/secrets/operator" -e "STRIX_VIEWER_FILE=$root/secrets/viewer" \
    -e STRIX_LISTEN=0.0.0.0:8090 -e "STRIX_ORIGIN=$origin" "$image" >/dev/null
console_created=1
if ! python3 - <<'PY'
import http.client, time
for _ in range(50):
    try:
        conn = http.client.HTTPConnection('127.0.0.1', 8090, timeout=1)
        conn.request('GET', '/healthz')
        response = conn.getresponse()
        if response.status == 204:
            response.read()
            conn.close()
            break
    except OSError:
        pass
    time.sleep(.2)
else:
    raise SystemExit('console did not become healthy; see container logs above')
PY
then
    podman logs strix-direct-console >&2 || true
    podman logs strix-direct-gateway >&2 || true
    exit 1
fi
if [[ $(podman inspect --format '{{.State.Running}}' strix-direct-console) != true ||
      $(podman inspect --format '{{.State.Running}}' strix-direct-gateway) != true ]]; then
    printf 'A POC container exited; check its logs.\n' >&2
    podman logs strix-direct-console >&2 || true
    podman logs strix-direct-gateway >&2 || true
    exit 1
fi
gateway_created=0
console_created=0
printf 'Started console and gateway. Operator token: %s/secrets/operator\n' "$root"
