#!/usr/bin/env bash
# Start the prepared four-role Podman app and its proxy.
set -euo pipefail

if [[ $# != 2 ]]; then
    printf 'Usage: %s /absolute/path/to/strix-direct https://console-host\n' "$0" >&2
    exit 2
fi
root=$(realpath -e -- "$1")
proxy=$(python3 - "$root" "$2" <<'PY'
import json
from pathlib import Path
import shlex
import sys

root, origin = Path(sys.argv[1]), sys.argv[2]
environment = dict(shlex.split(line)[0].split('=', 1) for line in (root / '.env').read_text().splitlines())
if environment['STRIX_ROOT'] != str(root) or environment['STRIX_ORIGIN'] != origin or not origin.startswith('https://'):
    raise SystemExit('Use the prepared root and HTTPS origin from .env')
settings = json.loads((root / 'backend.json').read_text())
if not Path(settings['socket']).is_socket():
    raise SystemExit('Start the dedicated rootless Podman service first')
proxy = 'proxy-tls.kube.yaml' if environment['STRIX_TLS'] == '1' else 'proxy-http.kube.yaml'
for name in ('app.kube.yaml', proxy):
    if not (root / name).is_file():
        raise SystemExit(f'Prepare {name} using docs/podman-poc.md before starting')
print(proxy)
PY
)
podman kube play "$root/app.kube.yaml"
podman kube play "$root/$proxy"
printf 'Started the Podman app and proxy. Operator token file %s/secrets/operator\n' "$root"
