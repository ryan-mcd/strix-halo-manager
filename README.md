# Strix Manager

A self-hosted Rust console for a single Strix Halo inference machine. The browser has four screens for deployment status, the model library, deployment profiles and benchmark comparison. The console keeps its own SQLite state and can be configured to manage inference through a Podman API or an existing Kubernetes cluster. A legacy uCore integration also uses the host's ai-box and Bifrost services.

**Status:** Local candidate. The [candidate evidence](docs/candidate-evidence.md) and [qualification matrix](docs/qualification.md) record the software tests, physical GPU results and remaining release checks.

For a direct Podman proof of concept without the legacy broker, follow the [short setup and start guide](docs/podman-poc.md). Kubernetes is a future, unvalidated deployment path; its design and examples are in [orchestration](docs/orchestration.md#kubernetes-target). The existing kube-play manifest and [legacy operator guide](docs/operator.md) still use the broker. NixOS has not been verified.

## Run the simulation

Run these commands from the project root with Rust 1.96 and an unprivileged user.

```sh
state=$(mktemp -d)
(umask 077; openssl rand -hex 32 > "$state/operator"; openssl rand -hex 32 > "$state/viewer")
printf 'Test state and tokens: %s\n' "$state"
cargo build --locked --bin strix-manager
STRIX_STATE="$state" STRIX_OPERATOR_FILE="$state/operator" STRIX_VIEWER_FILE="$state/viewer" \
  target/debug/strix-manager --demo
```

Open http://127.0.0.1:8090 and use the token from the file corresponding to the desired role. In another terminal, run `cat /printed/path/operator` or `cat /printed/path/viewer`, substituting the printed temporary directory. The simulation verifies a small bundled artifact and runs a deterministic model lifecycle and benchmark fixture. The host service and GPU are outside the simulation.

For a testing session, try the operator token first: explore the dashboard and model library, preview a deployment, run the simulated lifecycle and compare benchmarks. Then sign out and use the viewer token to check the read-only experience. Note anything unclear, unexpected or difficult to find. Stop the server with Ctrl+C; remove the temporary state directory when you no longer need the test data.

### Run the split console

The manager image supports `controller` and `console` as separate commands. Give both processes a file containing the same dedicated 32-byte hex credential through `STRIX_CONTROLLER_TOKEN_FILE`.

- Run `strix-manager controller` with `STRIX_STATE`, the existing portable backend settings, and `STRIX_CONTROLLER_TLS_CERT` and `STRIX_CONTROLLER_TLS_KEY` pointing to the server's PEM files. The controller owns SQLite and the backend journal. It listens on `127.0.0.1:8091` by default. Set `STRIX_CONTROLLER_LISTEN` to use a different private address. Set `STRIX_HEALTHCHECK_MODE=controller` to make the image's liveness probe check the controller listener.
- Run `strix-manager console` with the usual browser listen address, origin, and viewer and operator credential files. Set `STRIX_CONTROLLER_URL` to the controller's HTTPS origin and `STRIX_CONTROLLER_CA_FILE` to the controller's CA bundle. The certificate must cover the hostname or IP in the URL. Mount the state directory, backend configuration and runtime credentials on the controller only.

Use `--demo` on both commands for a split simulation. The controller also accepts loopback HTTP in standalone demo mode to exercise `GET /internal/v1/status` with a bearer credential. The combined `strix-manager --demo` workflow above and the legacy uCore command are still available. The API smoke test below runs both the combined and split demos.

## Download a test image

The **Build test image** GitHub Actions workflow runs for pull requests, pushes to `main`, and manual runs. It first scans the checked-out files and Git history for secrets with Gitleaks. It then builds an OCI archive, verifies that it contains the console, gateway and admission executables, and runs a simulated API acceptance test. Successful pushes to `main` also publish the tested image to GitHub Container Registry:

```sh
podman pull ghcr.io/ryan-mcd/strix-halo-manager:test
podman tag ghcr.io/ryan-mcd/strix-halo-manager:test localhost/strix-manager:test
```

The package may require authentication until its GitHub package visibility is set to public. Pull requests and manual runs do not publish. The `test` tag moves with successful main-branch builds; use the manifest digest from the workflow summary to pin a particular image.

Alternatively, download the `strix-test-image-<commit>` artifact from a completed run and extract it. It contains the Linux AMD64 OCI archive, the matching host helper, a verified manifest, the source commit and checksums. In the extracted directory:

GitHub builds the selected committed revision; local uncommitted changes are not included. For the current worktree, build a local image using the [POC guide](docs/podman-poc.md) until the changes are committed and the workflow has run.

```sh
sha256sum -c SHA256SUMS
image=$(podman pull --quiet "oci-archive:$PWD/strix-manager.oci.tar")
podman tag "$image" localhost/strix-manager:test
```

This imports the archive and gives the image the local tag `localhost/strix-manager:test`. The image is an unsigned test build; use the [direct Podman instructions](docs/orchestration.md#standalone-target) for a controlled standalone test and complete the release qualification process before production use.

To try the downloaded image in simulation mode with rootless Podman, run:

```sh
state=$(mktemp -d)
(umask 077; openssl rand -hex 32 > "$state/operator"; openssl rand -hex 32 > "$state/viewer")
printf 'Operator token: '; cat "$state/operator"
printf 'Viewer token: '; cat "$state/viewer"
podman run --rm --network host --userns keep-id:uid=65532,gid=65532 \
  --read-only --cap-drop all --security-opt no-new-privileges \
  -v "$state:/state:Z" \
  -e STRIX_STATE=/state -e STRIX_OPERATOR_FILE=/state/operator -e STRIX_VIEWER_FILE=/state/viewer \
  localhost/strix-manager:test --demo
```

Open http://127.0.0.1:8090 on that machine. The demo listens only on loopback, so the container uses the host network and is not reachable from another device. The private temporary directory holds the test credentials and SQLite state; remove it after testing. The `:Z` mount label is for SELinux systems.

## Legacy uCore integration

For the older broker-based deployment, see the [legacy operator guide](docs/operator.md) for the host patch, image installation, immutable approval records, TLS and recovery. For the direct Podman POC, use the [setup and start guide](docs/podman-poc.md). See also the [architecture and threat model](docs/architecture.md), [API and manifests](docs/api.md), and [security review and release policies](docs/security.md).

The operator guide also includes a [rootless Podman kube play setup with nginx](docs/operator.md#rootless-podman-kube-play-with-nginx).

The current unsigned AMD64 candidate uses nine host patches and the matching broker. See its [software verification and release evidence](docs/candidate-evidence.md) and the [hardware qualification matrix](docs/qualification.md).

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
