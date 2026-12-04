#!/usr/bin/env bash
set -euo pipefail

# Probe a production-mode OCI through a temporary TLS proxy in an isolated store.
archive="$(realpath "${1:?usage: check-console-ingress.sh CONSOLE_OCI REPORT_JSON}")"
report="$(realpath -m "${2:?usage: check-console-ingress.sh CONSOLE_OCI REPORT_JSON}")"
cd "$(dirname "$0")/.."
work="$(mktemp -d)"
podman_test() {
    podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs "$@"
}
cleanup() {
    podman_test rm --force --ignore console-proof caddy-proof >/dev/null 2>&1 || true
    podman unshare rm -rf -- "$work"
}
trap cleanup EXIT

install -d -m 0700 "$work/state" "$work/secrets" "$work/tls" "$work/socket"
for role in operator viewer broker; do
    (umask 077; openssl rand -hex 32 > "$work/secrets/$role")
done
cp deploy/catalog.example.json "$work/catalog.json"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
    -subj '/CN=localhost' -addext 'subjectAltName=DNS:localhost' \
    -keyout "$work/tls/key.pem" -out "$work/tls/cert.pem" 2>/dev/null
read -r console_port tls_port < <(python3 - <<'PY'
import socket

with socket.socket() as console, socket.socket() as proxy:
    for listener in (console, proxy):
        listener.bind(('127.0.0.1', 0))
    print(console.getsockname()[1], proxy.getsockname()[1])
PY
)
origin="https://localhost:$tls_port"
cat > "$work/tls/Caddyfile" <<EOF
{
    admin off
    auto_https disable_redirects
}
$origin {
    bind 127.0.0.1
    tls /test-tls/cert.pem /test-tls/key.pem
    reverse_proxy 127.0.0.1:$console_port {
        flush_interval -1
    }
}
EOF

digest="$(python3 scripts/oci_manifest.py "$archive" | jq -er .digest)"
image="$(podman_test pull --quiet "oci-archive:$archive")"
podman_test run -d --init --name console-proof --read-only --userns keep-id:uid=65532,gid=65532 \
    --cap-drop all --security-opt no-new-privileges --pull never \
    --network pasta:--no-map-gw,--map-guest-addr,none -p "127.0.0.1:$console_port:8090" \
    -v "$work/state:/state:Z" -v "$work/secrets:/tokens:ro,Z" -v "$work/socket:/host:ro,Z" \
    -v "$work/catalog.json:/catalog.json:ro,Z" -e "STRIX_ORIGIN=$origin" -e STRIX_LISTEN=0.0.0.0:8090 \
    -e STRIX_STATE=/state -e STRIX_SOCKET=/host/control.sock -e STRIX_CATALOG_FILE=/catalog.json \
    -e STRIX_OPERATOR_FILE=/tokens/operator -e STRIX_VIEWER_FILE=/tokens/viewer -e STRIX_BROKER_TOKEN_FILE=/tokens/broker \
    "$image" >/dev/null
test "$(podman_test inspect console-proof --format '{{.ImageDigest}}')" = "$digest"

caddy=docker.io/library/caddy@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0
podman_test run -d --init --name caddy-proof --read-only --userns keep-id --user "$(id -u):$(id -g)" \
    --cap-drop all --security-opt no-new-privileges --network host \
    -e XDG_DATA_HOME=/tmp/caddy-data -e XDG_CONFIG_HOME=/tmp/caddy-config \
    -v "$work/tls:/test-tls:ro,Z" "$caddy" caddy run --config /test-tls/Caddyfile --adapter caddyfile >/dev/null
for _ in {1..25}; do
    if curl -fsS --cacert "$work/tls/cert.pem" "$origin/healthz" 2>/dev/null; then break; fi
    sleep .2
done
curl -fsS --cacert "$work/tls/cert.pem" "$origin/healthz"

PYTHONPATH=scripts python3 - "$origin" "$work" "$digest" "$caddy" > "$work/report.json" <<'PY'
import json
from pathlib import Path
import ssl
import sys

from qualify_hardware import verify_console_ingress

origin, directory, digest, proxy = sys.argv[1:]
fixture = Path(directory)
context = ssl.create_default_context(cafile=fixture / 'tls/cert.pem')
verify_console_ingress(origin, (fixture / 'secrets/viewer').read_text().strip(), tls=context)
print(json.dumps({
    'console_oci_digest': digest,
    'proxy_image': proxy,
    'scope': 'isolated loopback TLS reverse proxy',
    'verified': ['certificate_verification', 'secure_viewer_cookie', 'csrf_denial', 'untrusted_identity_denied',
                 'viewer_mutation_denied', 'console_sse', 'logout_revokes_session'],
}, indent=2))
PY
mkdir -p "$(dirname "$report")"
mv -- "$work/report.json" "$report"
