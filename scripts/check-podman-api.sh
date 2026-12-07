#!/usr/bin/env bash
# Compare the experimental workload request with a real rootless Podman API.
# Uses a disposable store and synthetic files; performs no GPU inference.
set -euo pipefail
work=$(mktemp -d)
service_pid=
cleanup() {
    if [[ -n "$service_pid" ]]; then
        kill "$service_pid" 2>/dev/null || true
        wait "$service_pid" 2>/dev/null || true
    fi
    podman unshare rm -rf "$work" 2>/dev/null || true
}
trap cleanup EXIT
chmod 755 "$work"
mkdir -p "$work/build" "$work/model" "$work/storage" "$work/runroot"
printf '%s' 'synthetic model' > "$work/model/model.gguf"
printf '%s' 'synthetic key' > "$work/key"
cat > "$work/build/fixture.rs" <<'RS'
use std::{fs, thread, time::Duration};
fn main() {
    assert_eq!(fs::read("/models/model.gguf").unwrap(), b"synthetic model");
    assert_eq!(fs::read("/run/secrets/ai-box-api-key").unwrap(), b"synthetic key");
    let status = fs::read_to_string("/proc/self/status").unwrap();
    for field in ["CapEff:", "CapBnd:"] {
        let value = status.lines().find_map(|line| line.strip_prefix(field)).unwrap().trim();
        assert_eq!(u64::from_str_radix(value, 16).unwrap(), 0, "{field}");
    }
    println!("fixture process has empty effective and bounding capability sets");
    thread::sleep(Duration::from_secs(60));
}
RS
podman run --rm --network none --userns keep-id --user "$(id -u):$(id -g)" \
    -v "$work/build:/work:z" -w /work --entrypoint rustc localhost/strix-builder:musl-fixed \
    --target x86_64-unknown-linux-musl -O fixture.rs -o fixture
cat > "$work/build/Containerfile" <<'EOF'
FROM scratch
COPY fixture /fixture
ENTRYPOINT ["/fixture"]
EOF
store=(podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs)
"${store[@]}" build --quiet --network none -t localhost/strix-api-fixture:test "$work/build" > /dev/null
"${store[@]}" image inspect localhost/strix-api-fixture:test --format '{{.Digest}}' > "$work/digest"
"${store[@]}" system service --time 0 "unix://$work/api.sock" > "$work/service.log" 2>&1 &
service_pid=$!
for attempt in {1..50}; do
    [[ -S "$work/api.sock" ]] && break
    sleep 0.1
done
python3 - "$work" <<'PY'
import http.client
import json
import os
from pathlib import Path
import socket
import sys
import time

work = Path(sys.argv[1])
class Connection(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(str(work / 'api.sock'))

def call(method, path, body=None):
    connection = Connection('localhost', timeout=20)
    connection.request(method, path, json.dumps(body) if body is not None else None,
                       {'Content-Type': 'application/json'})
    response = connection.getresponse()
    result = response.status, response.read().decode()
    connection.close()
    return result

with socket.socket() as reservation:
    reservation.bind(('127.0.0.1', 0))
    port = reservation.getsockname()[1]
digest = (work / 'digest').read_text().strip()
spec = {
    'name': 'strix-api-fixture', 'image': 'localhost/strix-api-fixture@' + digest,
    'entrypoint': ['/fixture'], 'command': ['--fixture'],
    'labels': {'io.strix-manager.installation': 'fixture', 'io.strix-manager.operation': 'a' * 64},
    'no_new_privileges': True, 'cap_drop': ['ALL'], 'read_only_filesystem': True,
    'read_write_tmpfs': True, 'netns': {'nsmode': 'pasta'},
    'portmappings': [{'host_ip': '127.0.0.1', 'host_port': port, 'container_port': 8080,
                      'range': 1, 'protocol': 'tcp'}],
    'env': {'HOME':'/tmp', 'HF_HUB_OFFLINE':'1', 'TRANSFORMERS_OFFLINE':'1',
            'PYTHONNOUSERSITE':'1'}, 'shm_size': 1073741824,
    'mounts': [
        {'type':'bind', 'source':str(work / 'model'), 'destination':'/models',
         'options':['rbind','ro','nosuid','nodev']},
        {'type':'bind', 'source':str(work / 'key'), 'destination':'/run/secrets/ai-box-api-key',
         'options':['bind','ro','nosuid','nodev']},
    ],
}
if os.environ.get('STRIX_TEST_SELINUX_RELABEL', '1') == '1':
    for mount in spec['mounts']:
        mount['options'].append('z')
devices = []
for path in ('/dev/kfd', '/dev/dri/renderD128'):
    stat = os.stat(path)
    devices.append({'path': path, 'type':'c', 'major':os.major(stat.st_rdev),
                    'minor':os.minor(stat.st_rdev), 'fileMode':stat.st_mode & 0o777})
spec['devices'] = devices
status, body = call('POST', '/v4.0.0/libpod/containers/create', spec)
if status != 201:
    raise SystemExit(f'create failed: {status} {body}')
identifier = json.loads(body)['Id']
status, body = call('POST', f'/v4.0.0/libpod/containers/{identifier}/start')
if status != 204:
    raise SystemExit(f'start failed: {status} {body}')
time.sleep(0.3)
status, body = call('GET', f'/v4.0.0/libpod/containers/{identifier}/json')
if status != 200:
    raise SystemExit(f'inspect failed: {status} {body}')
value = json.loads(body)
observed = {
    'requested_digest': digest, 'image_digest': value.get('ImageDigest'),
    'state': value['State']['Status'], 'running': value['State']['Running'],
    'entrypoint': value['Config'].get('Entrypoint'), 'command': value['Config'].get('Cmd'),
    'labels': value['Config'].get('Labels'),
    'mounts': [{key: mount.get(key) for key in ('Type','Source','Destination','RW')}
               for mount in value.get('Mounts', [])],
    'privileged': value['HostConfig'].get('Privileged'),
    'read_only': value['HostConfig'].get('ReadonlyRootfs'),
    'network_mode': value['HostConfig'].get('NetworkMode'),
    'security_options': value['HostConfig'].get('SecurityOpt'),
    'cap_add': value['HostConfig'].get('CapAdd'),
    'cap_drop': value['HostConfig'].get('CapDrop'),
    'effective_caps': value.get('EffectiveCaps'),
    'bounding_caps': value.get('BoundingCaps'),
    'devices': value['HostConfig'].get('Devices'),
    'device_cgroup_rules': value['HostConfig'].get('DeviceCgroupRules'),
    'port_bindings': value['HostConfig'].get('PortBindings'),
}
print(json.dumps(observed, indent=2))
if value.get('ImageDigest') != digest or value['Config'].get('Entrypoint') != '/fixture' or value['Config'].get('Cmd') != ['--fixture']:
    raise SystemExit('Podman inspection did not match the requested image and command')
if not value['State']['Running']:
    log_status, logs = call('GET', f'/v4.0.0/libpod/containers/{identifier}/logs?stdout=true&stderr=true')
    print(f'fixture logs ({log_status}): {logs!r}')
    raise SystemExit('fixture is not running; mounted files or execution may be inaccessible')
log_status, logs = call('GET', f'/v4.0.0/libpod/containers/{identifier}/logs?stdout=true&stderr=true')
if log_status != 200 or 'fixture process has empty effective and bounding capability sets' not in logs:
    raise SystemExit(f'fixture capability assertion was not observed: {log_status} {logs!r}')
print('PASS: synthetic provider process has no effective or bounding capabilities')
status, body = call('POST', f'/v4.0.0/libpod/containers/{identifier}/stop?t=10')
if status not in (204, 304):
    raise SystemExit(f'stop failed: {status} {body}')
status, body = call('DELETE', f'/v4.0.0/libpod/containers/{identifier}')
if status != 200:
    raise SystemExit(f'remove failed: {status} {body}')
print('remove response:', body)
reports = json.loads(body)
if not isinstance(reports, list) or len(reports) != 1 or reports[0].get('Id') != identifier or reports[0].get('Err'):
    raise SystemExit('unexpected remove response')
print('PASS: isolated rootless Podman create, inspect, stop and removal; no GPU inference')
PY
