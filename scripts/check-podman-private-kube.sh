#!/usr/bin/env bash
# Called only by check-podman-backend.sh with its disposable store and service.
# Exercises console and gateway from the kube-play template. With an explicit
# local nginx archive, it also uses nginx and a disposable TLS certificate.
set -euo pipefail
: "${STRIX_KUBE_WORK:?}" "${STRIX_KUBE_NETWORK:?}" "${STRIX_KUBE_NETWORK_ID:?}"
: "${STRIX_KUBE_PROVIDER_IP:?}" "${STRIX_KUBE_PROVIDER_IMAGE:?}"
work=$STRIX_KUBE_WORK
store=(podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs)
app_external=0
if [[ -n "${STRIX_TEST_APP_PARENT:-}" ]]; then
    [[ "$STRIX_TEST_APP_PARENT" == /* && -d "$STRIX_TEST_APP_PARENT" ]]
    app=$(mktemp -d "$STRIX_TEST_APP_PARENT/strix-app.XXXXXX")
    app_external=1
else
    app="$work/kube-app"
fi
api="$work/kube-api"
mkdir -p "$app/config" "$app/models" "$app/offline" "$app/journal" "$app/state" "$app/secrets" "$api" "$work/kube-image"
chmod 700 "$app" "$app/config" "$app/models" "$app/offline" "$app/journal" "$app/state" "$app/secrets" "$api"
service_pid=
cleanup() {
    [[ ! -f "$work/kube-fixture.yaml" ]] || "${store[@]}" kube down "$work/kube-fixture.yaml" >/dev/null 2>&1 || true
    if [[ -n "$service_pid" ]]; then
        kill "$service_pid" 2>/dev/null || true
        wait "$service_pid" 2>/dev/null || true
    fi
    if [[ "$app_external" == 1 ]]; then
        podman unshare rm -rf "$app" 2>/dev/null || true
    fi
}
trap cleanup EXIT
"${store[@]}" system service --time 0 "unix://$api/api.sock" > "$work/kube-service.log" 2>&1 &
service_pid=$!
for attempt in {1..100}; do [[ -S "$api/api.sock" ]] && break; sleep 0.1; done
[[ -S "$api/api.sock" ]]
if [[ "${STRIX_TEST_RELEASE_IMAGE:-0}" == 1 ]]; then
    [[ -n "${STRIX_TEST_NGINX_ARCHIVE:-}" ]]
    cp "$work/code/target/release/strix-manager" "$work/code/target/release/strix-gateway" \
        "$work/code/target/release/strix-admission" "$work/kube-image/"
    console_base=$(awk '$1 == "FROM" && $3 == "AS" && $4 == "console" {print $2}' Containerfile)
    [[ "$console_base" == *@sha256:* ]]
    podman save --format docker-archive -o "$work/kube-base.tar" "$console_base" >/dev/null
    "${store[@]}" load -i "$work/kube-base.tar" >/dev/null
    STRIX_FIXTURE_BASE="$console_base" STRIX_FIXTURE_CONTAINERFILE="$work/kube-image/Containerfile" python3 - <<'PY'
import os, pathlib
source = pathlib.Path('Containerfile').read_text().split(' AS console\n')
assert len(source) == 2
copy = 'COPY --from=builder /source/target/release/'
assert source[1].count(copy) == 3
pathlib.Path(os.environ['STRIX_FIXTURE_CONTAINERFILE']).write_text(
    'FROM ' + os.environ['STRIX_FIXTURE_BASE'] + ' AS console\n' + source[1].replace(copy, 'COPY '))
PY
else
cp "$work/code/target/debug/strix-manager" "$work/code/target/debug/strix-gateway" "$work/kube-image/"
cat > "$work/kube-image/proxy.rs" <<'RS'
use std::{io::{self, Read, Write}, net::{TcpListener, TcpStream}, thread, time::Duration};
fn main() {
    if let Some(address) = std::env::args().nth(1) {
        let address = format!("{address}:8080").parse().unwrap();
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(b"GET /health HTTP/1.1\r\nHost: fixture\r\nAuthorization: Bearer xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\r\nConnection: close\r\n\r\n").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        println!("synthetic provider direct probe: {reply}");
        return;
    }
    let listener = TcpListener::bind("0.0.0.0:8443").unwrap();
    for client in listener.incoming().flatten() {
        thread::spawn(move || {
            if let Ok(server) = TcpStream::connect("127.0.0.1:8090") {
                let mut a = client.try_clone().unwrap();
                let mut b = server.try_clone().unwrap();
                thread::spawn(move || { let _ = io::copy(&mut a, &mut b); });
                let _ = io::copy(&mut &server, &mut &client);
            }
        });
    }
}
RS
podman run --rm --network none --userns keep-id --user "$(id -u):$(id -g)" \
    -v "$work/kube-image:/work:z" -w /work --entrypoint rustc localhost/strix-builder:musl-fixed \
    --target x86_64-unknown-linux-musl -O proxy.rs -o proxy
cat > "$work/kube-image/Containerfile" <<'EOF'
FROM scratch
COPY strix-manager /strix-manager
COPY strix-gateway /strix-gateway
COPY proxy /proxy
ENTRYPOINT ["/strix-manager"]
EOF
fi
"${store[@]}" build --quiet --network none -t localhost/strix-kube-fixture:test "$work/kube-image" >/dev/null
if [[ "${STRIX_TEST_RELEASE_IMAGE:-0}" == 1 ]]; then
    "${store[@]}" image inspect localhost/strix-kube-fixture:test --format 'Release-profile fixture image configuration ID: {{.Id}}'
fi
if [[ -n "${STRIX_TEST_NGINX_ARCHIVE:-}" ]]; then
    : "${STRIX_TEST_NGINX_CONFIG_ID:?set the expected full nginx image configuration ID}"
    "${store[@]}" load -i "$STRIX_TEST_NGINX_ARCHIVE" >/dev/null
    "${store[@]}" image inspect "$STRIX_TEST_NGINX_CONFIG_ID" >/dev/null
    "${store[@]}" tag "$STRIX_TEST_NGINX_CONFIG_ID" localhost/strix-nginx-fixture:test
    mkdir -p "$app/tls" "$app/nginx-tmp"
    cp deploy/strix-nginx.conf "$app/nginx.conf"
    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=localhost' \
        -addext 'subjectAltName=IP:127.0.0.1' -keyout "$app/tls/privkey.pem" \
        -out "$app/tls/fullchain.pem" >/dev/null 2>&1
fi
read -r console_port gateway_port < <(python3 - <<'PY'
import socket
sockets = [socket.socket() for _ in range(2)]
for sock in sockets: sock.bind(('127.0.0.1', 0))
print(*(sock.getsockname()[1] for sock in sockets))
PY
)
provider_mac=$(python3 - "$STRIX_KUBE_PROVIDER_IP" <<'PY'
import sys
print('02:53:' + ':'.join(f'{int(octet):02x}' for octet in sys.argv[1].split('.')))
PY
)
STRIX_KUBE_APP="$app" STRIX_KUBE_API="$api" python3 - <<'PY'
import json, os, pathlib, secrets
root = pathlib.Path(os.environ['STRIX_KUBE_APP'])
catalog = json.loads(pathlib.Path('fixtures/catalog.json').read_text())
model, runtime = catalog['models'][0], catalog['runtimes'][0]
model['format'] = 'gguf'; model['files'][0]['path'] = 'model.gguf'
runtime['adapter'] = 'ai_box_gguf_v1'; runtime['formats'] = ['gguf']
runtime['image'] = os.environ['STRIX_KUBE_PROVIDER_IMAGE']
profile = {'schema':1, 'id':'fixture', 'model':model['reference'], 'runtime':runtime['reference'],
           'alias':'fixture', 'settings':{k:v['default'] for k,v in runtime['parameters'].items()}}
source = root / 'offline' / model['reference']['id'] / model['reference']['revision']
source.mkdir(parents=True)
(source / 'model.gguf').write_bytes(pathlib.Path('fixtures/model.bin').read_bytes())
for name in ('operator', 'viewer', 'gateway'): (root / 'secrets' / name).write_text(secrets.token_hex(32))
(root / 'secrets/provider').write_text('x' * 32)
config = {'socket':os.environ['STRIX_KUBE_API'] + '/api.sock', 'installation_id':'kube-fixture',
          'artifact_store':str(root / 'models'), 'offline_source':str(root / 'offline'), 'hub_ca_bundle':None,
          'journal':str(root / 'journal'), 'serving_credential':str(root / 'secrets/provider'),
          'gateway_credential':str(root / 'secrets/gateway'), 'gateway_control':'127.0.0.1:9091',
          'provider':os.environ['STRIX_KUBE_PROVIDER_IP'] + ':8080', 'artifact_owner_uid':os.getuid(),
          'selinux_shared_relabel':True, 'memory_reserve_bytes':2147483648, 'runtime_overhead_bytes':0,
          'gpu':{'kind':'direct','render_node':'/dev/dri/renderD128'}, 'api_mode':'rootless', 'network':'bridge',
          'private_network':{'name':os.environ['STRIX_KUBE_NETWORK'], 'id':os.environ['STRIX_KUBE_NETWORK_ID'],
                             'provider_ip':os.environ['STRIX_KUBE_PROVIDER_IP']},
          'plans':[{'profile':profile,'model':model,'runtime':runtime}]}
if os.environ.get('STRIX_TEST_CONSOLE_HUB') == '1':
    if os.environ.get('STRIX_TEST_CONSOLE_HUB_SNAPSHOT') == '1':
        hub_model = json.loads(pathlib.Path('deploy/vllm.model.example.json').read_text())
        hub_runtime = json.loads(pathlib.Path('deploy/vllm.runtime.example.json').read_text())
        hub_profile = json.loads(pathlib.Path('deploy/vllm.profile.example.json').read_text())
    else:
        hub_model = json.loads(json.dumps(model))
        hub_runtime = json.loads(json.dumps(runtime))
        hub_model['reference'] = {'id':'hub-config-fixture','revision':'d'*64}
        hub_model['source'] = {'kind':'hugging_face','repo':'HuggingFaceTB/SmolLM2-135M-Instruct',
                               'commit':'12fd25f77366fa6b3b4b768ec3050bf629380bac','first':'config.json'}
        hub_model['files'] = [{'path':'config.json','bytes':861,'digest':'8eb740e8bbe4cff95ea7b4588d17a2432deb16e8075bc5828ff7ba9be94d982a','role':'weights'}]
        hub_model['compatibility'] = []
        hub_runtime['reference'] = {'id':'hub-fixture','revision':'e'*64}
        hub_runtime['adapter'] = 'mock_v1'
        hub_profile = {'schema':1,'id':'hub-fixture','model':hub_model['reference'],'runtime':hub_runtime['reference'],
                       'alias':'hub-fixture','settings':{k:v['default'] for k,v in hub_runtime['parameters'].items()}}
    catalog['models'].append(hub_model); catalog['runtimes'].append(hub_runtime)
    config['plans'].append({'profile':hub_profile,'model':hub_model,'runtime':hub_runtime})
    (root / 'hub-ca.pem').write_bytes(pathlib.Path('/etc/ssl/certs/ca-certificates.crt').read_bytes())
    config['hub_ca_bundle'] = str(root / 'hub-ca.pem')
for path, value in [('catalog.json',catalog), ('profile.json',profile), ('config/backend.json',config)]:
    (root / path).write_text(json.dumps(value))
if os.environ.get('STRIX_TEST_NATIVE_CONFIG') == '1':
    (root / 'backend.json').write_text(json.dumps(config))
PY
STRIX_KUBE_APP="$app" STRIX_KUBE_API="$api" python3 - <<'PY'
import os, pathlib, yaml
root = os.environ['STRIX_KUBE_APP']; api = os.environ['STRIX_KUBE_API']
doc = yaml.safe_load(pathlib.Path('deploy/strix-direct.kube.yaml').read_text())
doc['metadata']['name'] = 'strix-kube-fixture'
doc['spec']['securityContext']['runAsUser'] = os.getuid()
doc['spec']['securityContext']['runAsGroup'] = os.getgid()
for container in doc['spec']['containers']:
    container['image'] = 'localhost/strix-kube-fixture:test'
    if container['name'] == 'nginx':
        if os.environ.get('STRIX_TEST_NGINX_ARCHIVE'):
            container['image'] = 'localhost/strix-nginx-fixture:test'
            container['imagePullPolicy'] = 'Never'
        else:
            container['name'] = 'fixture-proxy'
            container['command'] = ['/proxy']
            container['args'] = []
            container['volumeMounts'] = []
            continue
    for entry in container.get('env', []):
        entry['value'] = entry['value'].replace('/var/home/REPLACE/strix-direct', root).replace('10.89.1.42', os.environ['STRIX_KUBE_PROVIDER_IP'])
        if entry['name'] == 'STRIX_ORIGIN': entry['value'] = 'https://fixture.invalid'
        if entry['name'] == 'STRIX_PODMAN_CONFIG' and os.environ.get('STRIX_TEST_NATIVE_CONFIG') != '1': entry['value'] = '/config/backend.json'
    for mount in container['volumeMounts']:
        mount['mountPath'] = mount['mountPath'].replace('/var/home/REPLACE/strix-direct', root).replace('/run/user/REPLACE/strix-direct-api', api)
if os.environ.get('STRIX_TEST_NATIVE_CONFIG') != '1':
    doc['spec']['containers'][0]['volumeMounts'].append({'name':'fixture-config','mountPath':'/config','readOnly':True})
allowed = ('app','api','gateway-key','provider-key','nginx-config','nginx-tmp','tls') if os.environ.get('STRIX_TEST_NGINX_ARCHIVE') else ('app','api','gateway-key','provider-key')
doc['spec']['volumes'] = [v for v in doc['spec']['volumes'] if v['name'] in allowed]
for volume in doc['spec']['volumes']:
    volume['hostPath']['path'] = volume['hostPath']['path'].replace('/var/home/REPLACE/strix-direct', root).replace('/run/user/REPLACE/strix-direct-api', api)
if os.environ.get('STRIX_TEST_NATIVE_CONFIG') != '1':
    doc['spec']['volumes'].append({'name':'fixture-config','hostPath':{'path':root+'/config','type':'Directory'}})
pathlib.Path(os.environ['STRIX_KUBE_WORK'], 'kube-fixture.yaml').write_text(yaml.safe_dump(doc))
PY
network_args=(--network "$STRIX_KUBE_NETWORK")
if [[ -n "${STRIX_KUBE_EGRESS:-}" ]]; then network_args+=(--network "$STRIX_KUBE_EGRESS"); fi
"${store[@]}" kube play "${network_args[@]}" \
    --publish "127.0.0.1:$console_port:8443" --publish "127.0.0.1:$gateway_port:8081" "$work/kube-fixture.yaml" >/dev/null
if ! STRIX_FIXTURE_ROOT="$app" STRIX_FIXTURE_SECRETS=secrets \
STRIX_FIXTURE_HTTPS_CA="${STRIX_TEST_NGINX_ARCHIVE:+$app/tls/fullchain.pem}" \
STRIX_FIXTURE_PODMAN_ROOT="$work/storage" STRIX_FIXTURE_PODMAN_RUNROOT="$work/runroot" \
STRIX_FIXTURE_CONSOLE_PORT="$console_port" STRIX_FIXTURE_GATEWAY_PORT="$gateway_port" \
STRIX_FIXTURE_GATEWAY_NAME=strix-kube-fixture-gateway STRIX_FIXTURE_CONSOLE_NAME=strix-kube-fixture-console \
STRIX_FIXTURE_INSTALLATION_ID=kube-fixture STRIX_FIXTURE_PROVIDER_MAC="$provider_mac" \
STRIX_FIXTURE_HUB_TEST="${STRIX_TEST_CONSOLE_HUB:-0}" \
STRIX_FIXTURE_HUB_SNAPSHOT="${STRIX_TEST_CONSOLE_HUB_SNAPSHOT:-0}" \
STRIX_FIXTURE_HUB_CANCEL="${STRIX_TEST_CONSOLE_HUB_CANCEL:-0}" python3 scripts/check-podman-console-api.py; then
    "${store[@]}" logs strix-kube-fixture-console >&2 || true
    "${store[@]}" logs strix-kube-fixture-gateway >&2 || true
    "${store[@]}" logs strix-kube-fixture >&2 || true
    if [[ -z "${STRIX_TEST_NGINX_ARCHIVE:-}" ]]; then
        "${store[@]}" exec strix-kube-fixture-fixture-proxy /proxy "$STRIX_KUBE_PROVIDER_IP" >&2 || true
    else
        "${store[@]}" logs strix-kube-fixture-nginx >&2 || true
    fi
    exit 1
fi
if [[ "${STRIX_TEST_RELEASE_IMAGE:-0}" == 1 ]]; then
    "${store[@]}" image inspect localhost/strix-kube-fixture:test --format 'Tested release-profile fixture: {{.Id}} {{.Digest}}'
fi
