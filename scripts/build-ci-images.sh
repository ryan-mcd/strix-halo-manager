#!/usr/bin/env bash
# Package the manager, both platform drivers, and the matching host helper.
set -euo pipefail
cd "$(dirname "$0")/.."

revision=${GITHUB_SHA:?set GITHUB_SHA to the source commit}
source_url="${GITHUB_SERVER_URL:?}/${GITHUB_REPOSITORY:?}"
epoch="$(git show -s --format=%ct "$revision")"
mkdir -p out

build_image() {
    local target=$1 name=$2 manifest=$3
    docker buildx build --platform linux/amd64 --provenance=false --file Containerfile --target "$target" \
        --tag "localhost/$name:test" --label "org.opencontainers.image.source=$source_url" \
        --build-arg "STRIX_IMAGE_REPOSITORY=ghcr.io/${GITHUB_REPOSITORY,,}" \
        --build-arg "SOURCE_REVISION=$revision" --build-arg "SOURCE_DATE_EPOCH=$epoch" \
        --output "type=oci,rewrite-timestamp=true,dest=out/$name.oci.tar" .
    python3 scripts/oci_manifest.py "out/$name.oci.tar" > "out/$manifest"
}

build_image console strix-manager manifest.json
for driver in podman-driver kubernetes-driver; do
    build_image "$driver" "strix-$driver" "strix-$driver.manifest.json"
    python3 scripts/check-builder-artifacts.py --driver-image "$driver" "out/strix-$driver.oci.tar"
done

docker buildx build --platform linux/amd64 --file Containerfile --target helper \
    --build-arg "SOURCE_DATE_EPOCH=$epoch" --output type=local,dest=out/helper .
printf '%s\n' "$revision" > out/source-commit.txt
(
    cd out
    sha256sum strix-manager.oci.tar strix-podman-driver.oci.tar strix-kubernetes-driver.oci.tar \
        helper/strix-host manifest.json strix-podman-driver.manifest.json \
        strix-kubernetes-driver.manifest.json source-commit.txt > SHA256SUMS
)
