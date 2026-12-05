#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
kind=console
manifest_args=()
if [[ "${1:-}" == --runtime ]]; then
    kind=runtime
    manifest_args+=(--runtime)
    shift
fi
archive="$(realpath "$1")"
evidence="$2"
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT
if [[ -n "${TRIVY_CACHE_DIR:-}" ]]; then
    mkdir -p "$TRIVY_CACHE_DIR"
else
    TRIVY_CACHE_DIR="$scratch/cache"
    mkdir -p "$TRIVY_CACHE_DIR"
fi
mkdir -p "$evidence"
trivy_image='docker.io/aquasec/trivy@sha256:6c905f47039ccead7e05e9c452b9a880e02d5a410d7eb6b70fa71fd9f7f54a36'
syft_image='docker.io/anchore/syft@sha256:c6d5719f48f5a5986acf2847eb1ed7c53176e712d5721fcd156184cfb262f6eb'
engine="${STRIX_CONTAINER_ENGINE:-docker}"
mount_options=ro
scanner_user=(--user "$(id -u):$(id -g)" -e HOME=/cache)
if [[ "$engine" == podman ]]; then
    mount_options=ro,Z
    scanner_user+=(--userns=keep-id)
fi
trivy() {
    "$engine" run --rm "${scanner_user[@]}" -v "$scratch/source:/source:$mount_options" -v "$scratch/oci:/candidate:$mount_options" \
        -v "$TRIVY_CACHE_DIR:/cache:${mount_options/ro/rw}" \
        "$trivy_image" --cache-dir /cache "$@"
}
python3 scripts/oci_manifest.py "${manifest_args[@]}" "$archive" > "$evidence/manifest.json"
mkdir "$scratch/source" "$scratch/oci"
tar -xf "$archive" -C "$scratch/oci"
trivy image --download-db-only
date -u '+%Y-%m-%dT%H:%M:%SZ' > "$evidence/started-at.txt"
trivy image --timeout 15m --no-progress --input /candidate --skip-db-update --scanners vuln \
    --list-all-pkgs --format json > "$evidence/image.json"
trivy version --format json > "$evidence/trivy-version.json"
"$engine" run --rm "$syft_image" version > "$evidence/syft-version.txt"
if [[ "$kind" == runtime ]]; then
    "$engine" run --rm -v "$scratch/oci:/candidate:$mount_options" \
        "$syft_image" scan oci-dir:/candidate -o spdx-json > "$evidence/runtime.spdx.json"
    PYTHONPATH=scripts python3 - "$evidence" <<'PY'
import json
import sys
from collections import Counter
from pathlib import Path
from release_gate import read, validate_scan_identity

evidence = Path(sys.argv[1])
image = read(evidence / 'image.json')
validate_scan_identity(read(evidence / 'manifest.json'), image)
findings = Counter(
    item['Severity']
    for target in image['Results']
    for item in target.get('Vulnerabilities') or []
)
(evidence / 'summary.json').write_text(json.dumps(dict(sorted(findings.items())), indent=2) + '\n')
PY
    exit 0
fi
tar --exclude='./.git' --exclude='./target' --exclude='./out' --exclude='./demo-data' --exclude='._*' \
    -cf - . | tar -xf - -C "$scratch/source"
trivy fs --skip-db-update --scanners vuln --pkg-types library --list-all-pkgs --skip-dirs target --skip-dirs out --skip-dirs .git \
    --format json /source > "$evidence/dependencies.json"
trivy fs --scanners secret --skip-dirs target --skip-dirs out --skip-dirs .git --format json /source > "$evidence/secrets.json"
trivy config --include-non-failures --skip-dirs target --skip-dirs out --skip-dirs .git --format json /source > "$evidence/config.json"
"$engine" run --rm -v "$scratch/oci:/candidate:$mount_options" \
    "$syft_image" scan oci-dir:/candidate -o spdx-json > "$evidence/console.spdx.json"
"$engine" run --rm -v "$scratch/source:/source:$mount_options" \
    "$syft_image" scan dir:/source -o spdx-json > "$evidence/source.spdx.json"
python3 scripts/release_gate.py "$evidence"
