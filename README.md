# Strix Manager

A self-hosted Rust console for a single Strix Halo inference machine. The browser has four screens for deployment status, the model library, deployment profiles and benchmark comparison. The console keeps its own SQLite state. Inference runs under the serving account through the host’s existing ai-box and Bifrost services.

**Status:** Local candidate. The [candidate evidence](docs/candidate-evidence.md) and [qualification matrix](docs/qualification.md) record the software tests, physical GPU results and remaining release checks.

## Run the simulation

Run these commands from the project root with Rust 1.96 and an unprivileged user.

```sh
state=$(mktemp -d)
(umask 077; openssl rand -hex 32 > "$state/operator"; openssl rand -hex 32 > "$state/viewer")
cargo build --locked --bin strix-manager
STRIX_STATE="$state" STRIX_OPERATOR_FILE="$state/operator" STRIX_VIEWER_FILE="$state/viewer" \
  target/debug/strix-manager --demo
```

Open http://127.0.0.1:8090 and use the token from the file corresponding to the desired role. The simulation verifies a small bundled artifact and runs a deterministic model lifecycle and benchmark fixture. The host service and GPU are outside the simulation.

## Deploy on uCore

See the [operator guide](docs/operator.md) for the host patch, image installation, immutable approval records, TLS and recovery. See the [architecture and threat model](docs/architecture.md), [API and manifests](docs/api.md), and [security review and release policies](docs/security.md).

The current unsigned AMD64 candidate uses seven host patches and the matching broker. See its [software verification and release evidence](docs/candidate-evidence.md) and the [hardware qualification matrix](docs/qualification.md).

```sh
mkdir -p out
docker buildx build --platform linux/amd64 --provenance=false -f Containerfile --target console \
  --output type=oci,dest=out/strix-manager-linux-amd64.oci.tar .
docker buildx build --platform linux/amd64 -f Containerfile --target helper --output type=local,dest=out/helper .
python3 scripts/oci_manifest.py out/strix-manager-linux-amd64.oci.tar
```

For rootless Podman on uCore, use the same build targets and export the console as an OCI archive.

```sh
mkdir -p out/helper
podman build --platform linux/amd64 --target console -t localhost/strix-manager:candidate -f Containerfile .
podman push --format oci localhost/strix-manager:candidate \
  "oci-archive:$PWD/out/strix-manager-linux-amd64.oci.tar:localhost/strix-manager:candidate"
podman build --platform linux/amd64 --target helper --output "type=local,dest=$PWD/out/helper" -f Containerfile .
STRIX_CONTAINER_ENGINE=podman scripts/scan-candidate.sh out/strix-manager-linux-amd64.oci.tar out/security
```

## Test

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked --bin strix-manager
node --check web/app.js
python3 scripts/smoke.py
python3 scripts/test_release_gate.py
scripts/scan-candidate.sh out/strix-manager-linux-amd64.oci.tar out/security
```
