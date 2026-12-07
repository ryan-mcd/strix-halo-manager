#!/usr/bin/env bash
# Disposable rootless Podman networking diagnostic. It downloads nothing,
# publishes no ports and does not use GPU devices or the user's API service.
# Live Hub access occurs only with the explicit STRIX_TEST_HUB_EGRESS=1 option.
set -euo pipefail
image='docker.io/library/python@sha256:f57c4c23b985d95deea5bc5249e2f9c8a512b4cc9d5d3fd31900cbd2f5f0a604'
podman image exists "$image"
work=$(mktemp -d /tmp/strix-private-network.XXXXXX)
name="strixnet$(basename "$work" | tr '[:upper:]' '[:lower:]' | tr -cd 'a-z0-9')"
server="$name-server"
egress="$name-egress"
egress_server="$name-egress-server"
service_pid=
if podman network exists "$name" || podman network exists "$egress" || podman container exists "$server" || podman container exists "$egress_server" || podman pod exists "$name-pod"; then
    rm -rf "$work"
    printf 'Temporary name already exists; refusing to modify it\n' >&2
    exit 1
fi
cleanup() {
    [[ ! -f "$work/pod.yaml" ]] || podman kube down "$work/pod.yaml" >/dev/null 2>&1 || true
    podman rm -f "$server" >/dev/null 2>&1 || true
    podman rm -f "$egress_server" >/dev/null 2>&1 || true
    if [[ -n "$service_pid" ]]; then
        kill "$service_pid" 2>/dev/null || true
        wait "$service_pid" 2>/dev/null || true
    fi
    podman network rm "$name" >/dev/null 2>&1 || true
    podman network rm "$egress" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT
podman network create --internal "$name" >/dev/null
network_args=(--network "$name")
if [[ "${STRIX_TEST_DUAL_NETWORK:-0}" == 1 ]]; then
    podman network create "$egress" >/dev/null
    podman run -d --name "$egress_server" --network "$egress" --read-only --cap-drop ALL \
        --security-opt no-new-privileges --entrypoint python3 "$image" -m http.server 8080 >/dev/null
    egress_ip=$(podman inspect "$egress_server" --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}')
    network_args+=(--network "$egress")
elif [[ "${STRIX_TEST_DUAL_NETWORK:-0}" != 0 ]]; then
    printf 'STRIX_TEST_DUAL_NETWORK must be 0 or 1\n' >&2
    exit 1
fi
if [[ "${STRIX_TEST_HUB_EGRESS:-0}" != 0 && ( "${STRIX_TEST_HUB_EGRESS:-0}" != 1 || "${STRIX_TEST_DUAL_NETWORK:-0}" != 1 ) ]]; then
    printf 'STRIX_TEST_HUB_EGRESS requires STRIX_TEST_DUAL_NETWORK=1\n' >&2
    exit 1
fi
if [[ -n "${STRIX_TEST_HUB_BINARY:-}" ]]; then
    [[ "${STRIX_TEST_HUB_EGRESS:-0}" == 1 && -f "$STRIX_TEST_HUB_BINARY" ]]
    mkdir "$work/runner"
    cp "$STRIX_TEST_HUB_BINARY" "$work/runner/hub-test"
    cp -L /etc/ssl/certs/ca-certificates.crt "$work/runner/ca.pem"
    chmod 755 "$work/runner" "$work/runner/hub-test"
fi
if [[ "${STRIX_TEST_HUB_WEIGHTS:-0}" != 0 && ( "${STRIX_TEST_HUB_WEIGHTS:-0}" != 1 || -z "${STRIX_TEST_HUB_BINARY:-}" ) ]]; then
    printf 'STRIX_TEST_HUB_WEIGHTS requires an explicit Hub test binary and egress\n' >&2
    exit 1
fi
podman network inspect "$name" > "$work/network.json"
ip=$(python3 - "$work/network.json" <<'PY'
import ipaddress, json, sys
network = json.load(open(sys.argv[1]))[0]
print(ipaddress.ip_network(network['subnets'][0]['subnet']).network_address + 42)
PY
)
network_id=$(python3 - "$work/network.json" <<'PY'
import json, sys
print(json.load(open(sys.argv[1]))[0]['id'])
PY
)
podman system service --time 0 "unix://$work/api.sock" > "$work/service.log" 2>&1 &
service_pid=$!
for attempt in {1..100}; do
    [[ -S "$work/api.sock" ]] && break
    sleep 0.1
done
[[ -S "$work/api.sock" ]]
python3 - "$work/api.sock" "$server" "$name" "$ip" "$image" "$network_id" <<'PY'
import http.client, json, socket, sys
class Client(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(sys.argv[1])
mac = '02:53:' + ':'.join(f'{int(octet):02x}' for octet in sys.argv[4].split('.'))
body = {'name': sys.argv[2], 'image': sys.argv[5], 'entrypoint': ['python3'],
        'command': ['-m', 'http.server', '8080'], 'netns': {'nsmode': 'bridge'},
        'networks': {sys.argv[3]: {'static_ips': [sys.argv[4]], 'static_mac': mac}},
        'read_only_filesystem': True, 'no_new_privileges': True, 'cap_drop': ['ALL']}
client = Client('localhost')
client.request('GET', '/v4.0.0/libpod/networks/' + sys.argv[6] + '/json')
response = client.getresponse()
network = json.loads(response.read())
assert response.status == 200
assert network['name'] == sys.argv[3] and network['id'] == sys.argv[6]
assert network['driver'] == 'bridge' and network['internal'] is True
client.close()
client = Client('localhost')
client.request('POST', '/v4.0.0/libpod/containers/create', json.dumps(body),
               {'Content-Type': 'application/json'})
response = client.getresponse()
data = response.read()
if response.status != 201:
    raise SystemExit(f'container create failed: {response.status} {data!r}')
PY
podman start "$server" >/dev/null
podman inspect "$server" > "$work/inspect.json"
python3 - "$work/inspect.json" "$name" "$ip" <<'PY'
import json, sys
container = json.load(open(sys.argv[1]))[0]
networks = container['NetworkSettings']['Networks']
assert list(networks) == [sys.argv[2]]
assert networks[sys.argv[2]]['IPAddress'] == sys.argv[3]
assert networks[sys.argv[2]]['MacAddress'] == '02:53:' + ':'.join(f'{int(octet):02x}' for octet in sys.argv[3].split('.'))
assert not container['HostConfig']['PortBindings']
PY
cat > "$work/pod.yaml" <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $name-pod
  annotations: {io.podman.annotations.userns: keep-id}
spec:
  terminationGracePeriodSeconds: 1
  containers:
  - name: probe
    image: $image
    command: ["python3", "-c", "import time; time.sleep(90)"]
EOF
for phase in first recreated; do
    podman kube play "${network_args[@]}" "$work/pod.yaml" >/dev/null
    podman exec "$name-pod-probe" python3 -c \
        'import sys,urllib.request; assert urllib.request.urlopen("http://"+sys.argv[1]+":8080/",timeout=5).status == 200' "$ip"
    if [[ "${STRIX_TEST_DUAL_NETWORK:-0}" == 1 ]]; then
        podman exec "$name-pod-probe" python3 -c \
            'import sys,urllib.request; assert urllib.request.urlopen("http://"+sys.argv[1]+":8080/",timeout=5).status == 200' "$egress_ip"
        podman exec "$egress_server" python3 -c \
            'import socket,sys; s=socket.socket(); s.settimeout(3); result=s.connect_ex((sys.argv[1],8080)); s.close(); assert result != 0, "egress-only container reached private provider"' "$ip"
        if [[ "${STRIX_TEST_HUB_EGRESS:-0}" == 1 && "$phase" == first ]]; then
            podman exec "$name-pod-probe" python3 -c \
                'import hashlib,urllib.request; url="https://huggingface.co/HuggingFaceTB/SmolLM2-135M-Instruct/resolve/12fd25f77366fa6b3b4b768ec3050bf629380bac/config.json"; opener=urllib.request.build_opener(urllib.request.ProxyHandler({})); data=opener.open(url,timeout=15).read(862); assert len(data)==861 and hashlib.sha256(data).hexdigest()=="8eb740e8bbe4cff95ea7b4588d17a2432deb16e8075bc5828ff7ba9be94d982a"; print("PASS: direct HTTPS fetched the exact pinned public Hub config")'
            if [[ -n "${STRIX_TEST_HUB_BINARY:-}" ]]; then
                printf 'Running the Rust Hub import\n'
                podman run --rm --network "$name" --network "$egress" --userns keep-id --user "$(id -u):$(id -g)" \
                    --read-only --tmpfs /tmp:rw,nosuid,nodev,size=1g --cap-drop ALL --security-opt no-new-privileges \
                    -v "$work/runner:/fixture:ro,z" -e STRIX_TEST_HUB_CA=/fixture/ca.pem --entrypoint /fixture/hub-test "$image" \
                    --ignored --exact hub::tests::live_public_hub_import_verifies_pinned_file --nocapture
                if [[ "${STRIX_TEST_HUB_WEIGHTS:-0}" == 1 ]]; then
                    printf 'Downloading approximately 257 MiB of pinned public model weights\n'
                    podman run --rm --network "$name" --network "$egress" --userns keep-id --user "$(id -u):$(id -g)" \
                        --read-only --tmpfs /tmp:rw,nosuid,nodev,size=1g --cap-drop ALL --security-opt no-new-privileges \
                        -v "$work/runner:/fixture:ro,z" -e STRIX_TEST_HUB_CA=/fixture/ca.pem --entrypoint /fixture/hub-test "$image" \
                        --ignored --exact hub::tests::live_public_hub_import_verifies_pinned_weights --nocapture
                fi
            fi
        fi
    fi
    [[ "$(podman inspect "$server" --format '{{.State.Running}}')" == true ]]
    podman kube down "$work/pod.yaml" >/dev/null
    printf 'PASS: %s kube-play pod reached the independent API-created provider\n' "$phase"
    if [[ "$phase" == first ]]; then
        podman kill "$server" >/dev/null
        podman start "$server" >/dev/null
        podman inspect "$server" > "$work/inspect-restarted.json"
        python3 - "$work/inspect-restarted.json" "$name" "$ip" <<'PY'
import json, sys
endpoint = json.load(open(sys.argv[1]))[0]['NetworkSettings']['Networks'][sys.argv[2]]
assert endpoint['IPAddress'] == sys.argv[3]
assert endpoint['MacAddress'] == '02:53:' + ':'.join(f'{int(octet):02x}' for octet in sys.argv[3].split('.'))
PY
    fi
done
