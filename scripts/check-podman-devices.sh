#!/usr/bin/env bash
# Exercise the direct-device API request in a disposable rootless Podman store.
# This opens devices but does not issue GPU work. Pass an existing console OCI archive.
set -euo pipefail
archive=${1:?usage: check-podman-devices.sh /path/to/console.oci.tar}
archive=$(realpath "$archive")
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
mkdir -p "$work/bin" "$work/storage" "$work/runroot"
cat > "$work/bin/check.rs" <<'RS'
use std::{fs::OpenOptions, os::unix::fs::FileTypeExt};
fn main() {
    for path in ["/dev/kfd", "/dev/dri/renderD128"] {
        assert!(std::fs::metadata(path).expect("device metadata").file_type().is_char_device());
        OpenOptions::new().read(true).write(true).open(path).expect("open device");
        println!("{path}: character device opened for read/write");
    }
}
RS
podman run --rm --network none --userns keep-id --user "$(id -u):$(id -g)" \
    -v "$work/bin:/work:z" -w /work --entrypoint rustc localhost/strix-builder:musl-fixed \
    --target x86_64-unknown-linux-musl check.rs -o check
store=(podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs)
"${store[@]}" pull --quiet "oci-archive:$archive" > "$work/image"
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

work = Path(sys.argv[1])
class Connection(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(str(work / 'api.sock'))

def call(method, path, body=None):
    conn = Connection('localhost', timeout=20)
    conn.request(method, path, json.dumps(body) if body is not None else None,
                 {'Content-Type': 'application/json'})
    response = conn.getresponse()
    content = response.read().decode()
    status = response.status
    conn.close()
    return status, content

devices = []
for path in ('/dev/kfd', '/dev/dri/renderD128'):
    stat = os.stat(path)
    devices.append({'path': path, 'type': 'c', 'major': os.major(stat.st_rdev),
                    'minor': os.minor(stat.st_rdev), 'fileMode': stat.st_mode & 0o777})
spec = {'name': 'strix-device-fixture', 'image': (work / 'image').read_text().strip(),
        'entrypoint': ['/fixture/check'], 'command': [], 'no_new_privileges': True,
        'cap_drop': ['ALL'], 'read_only_filesystem': True, 'read_write_tmpfs': True,
        'netns': {'nsmode': 'none'}, 'devices': devices,
        'mounts': [{'type': 'bind', 'source': str(work / 'bin'),
                    'destination': '/fixture', 'options': ['rbind', 'ro', 'z']}]}
status, body = call('POST', '/v4.0.0/libpod/containers/create', spec)
if status != 201:
    raise SystemExit(f'create failed: {status} {body}')
identifier = json.loads(body)['Id']
(work / 'cid').write_text(identifier)
status, body = call('POST', f'/v4.0.0/libpod/containers/{identifier}/start')
if status != 204:
    raise SystemExit(f'start failed: {status} {body}')
status, body = call('POST', f'/v4.0.0/libpod/containers/{identifier}/wait')
if status != 200 or json.loads(body) != 0:
    raise SystemExit(f'device check failed: {status} {body}')
PY
"${store[@]}" logs "$(cat "$work/cid")"
echo 'PASS: isolated rootless device access; no inference or full deployment tested'
