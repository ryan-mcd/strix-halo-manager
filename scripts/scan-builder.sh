#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
archive="$(realpath "${1:?usage: scan-builder.sh BUILDER_OCI EVIDENCE_DIR}")"
evidence="$(realpath -m "${2:?usage: scan-builder.sh BUILDER_OCI EVIDENCE_DIR}")"
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT
mkdir -p "$evidence" "$scratch/oci" "$scratch/cache"
python3 scripts/oci_manifest.py --builder "$archive" > "$evidence/builder-manifest.json"
tar -xf "$archive" -C "$scratch/oci"
engine="${STRIX_CONTAINER_ENGINE:-docker}"
labels=ro
scanner_user=(--user "$(id -u):$(id -g)" -e HOME=/cache)
if [[ "$engine" == podman ]]; then labels=ro,Z; scanner_user+=(--userns=keep-id); fi
scanner='docker.io/aquasec/trivy@sha256:6c905f47039ccead7e05e9c452b9a880e02d5a410d7eb6b70fa71fd9f7f54a36'
trivy() {
    "$engine" run --rm "${scanner_user[@]}" -v "$scratch/oci:/candidate:$labels" \
        -v "$scratch/cache:/cache:${labels/ro/rw}" "$scanner" --cache-dir /cache "$@"
}
trivy image --download-db-only
date -u '+%Y-%m-%dT%H:%M:%SZ' > "$evidence/builder-started-at.txt"
trivy image --timeout 15m --skip-db-update --scanners vuln --list-all-pkgs --format json --input /candidate \
    > "$evidence/builder-image.json"
trivy version --format json > "$evidence/builder-trivy-version.json"
python3 scripts/check-builder-scan.py "$evidence/builder-manifest.json" "$evidence/builder-image.json" \
    "$evidence/builder-trivy-version.json" "$evidence/builder-started-at.txt"
