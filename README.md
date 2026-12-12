# Strix Manager

A self-hosted Rust console for a single Strix Halo inference machine. The browser covers deployment status, the model library, runtime configuration, deployment profiles, and benchmark comparison. The console keeps its own SQLite state and can be configured to manage inference through a Podman API or an existing Kubernetes cluster. A legacy uCore integration also uses the host's ai-box and Bifrost services.

**Status:** Local candidate. The [candidate evidence](docs/candidate-evidence.md) and [qualification matrix](docs/qualification.md) record the software tests, physical GPU results and remaining release checks.

Start with the deployment guide to choose a platform, launch the console, and verify the inference endpoint. [Podman and Kubernetes quick start](docs/quick-start.md)

For a source-linked overview of architecture, deployment, model compatibility, and release checks, start at the [Open Knowledge Format bundle](docs/okf/index.md).

For a direct Podman proof of concept without the legacy broker, follow the [short setup and start guide](docs/podman-poc.md). The experimental Kubernetes split and its synthetic cluster check are documented in [Platform drivers](docs/platform-drivers.md#kubernetes-deployment-and-acceptance). The [physical Halo qualification](docs/evidence/kubernetes-halo-2026-12-09.md) covers llama.cpp Vulkan and a fresh node-local claim on a disposable single-node cluster. The existing kube-play manifest and [legacy operator guide](docs/operator.md) still use the broker. NixOS has not been verified.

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

## Download the test images

The **Build test image** GitHub Actions workflow runs for pull requests, pushes to `main`, and manual runs. After the Gitleaks check, it builds the Linux AMD64 manager, Podman driver, Kubernetes driver, and the llama.cpp, Strata, and vLLM provider images. It verifies the packaged executables and runs the console API smoke test. Successful pushes to `main` publish the test images to GitHub Container Registry.

```sh
podman pull ghcr.io/ryan-mcd/strix-halo-manager:test
podman pull ghcr.io/ryan-mcd/strix-halo-manager-podman-driver:test
podman pull ghcr.io/ryan-mcd/strix-halo-manager-kubernetes-driver:test
podman pull ghcr.io/ryan-mcd/strix-halo-manager:llama-cpp-test
podman pull ghcr.io/ryan-mcd/strix-halo-manager-strata:test
podman pull ghcr.io/ryan-mcd/strix-halo-manager-vllm:test
podman tag ghcr.io/ryan-mcd/strix-halo-manager:test localhost/strix-manager:test
```

The packages may require authentication. The `:test` tags move with main-branch publications. Pin the manifest digests from one workflow run when you need to reproduce the exact tested images or record qualification evidence. For a development server that follows CI builds, see the [rootless Podman refresh procedure](docs/quick-start.md#follow-ci-test-images).

Download and extract the `strix-test-image-<commit>` artifact. It contains the manager, both drivers, llama.cpp and Strata OCI archives, a manifest for each image, the matching host helper, the source commit and checksums. The Validate workflow also builds the manager and driver archives in its candidate artifact. GitHub builds the selected committed revision.

In the extracted directory, verify the files and load the manager and selected driver.

```sh
sha256sum -c SHA256SUMS
image=$(podman pull --quiet "oci-archive:$PWD/strix-manager.oci.tar")
podman tag "$image" localhost/strix-manager:test
podman load -i strix-podman-driver.oci.tar       # Rootless Podman
podman load -i strix-kubernetes-driver.oci.tar   # Local Kubernetes image staging
podman load -i strix-llama-cpp.oci.tar     # llama.cpp Vulkan provider
podman load -i strix-strata.oci.tar        # Shared Strata provider on Strix Halo
```

These are unsigned test builds. For deployment configuration, follow the [rootless Podman setup](docs/podman-poc.md) or the [Kubernetes split setup](docs/platform-drivers.md#kubernetes-deployment-and-acceptance).

For vLLM, use the separate `strix-vllm-<commit>` artifact with the manager and drivers from the same commit. Its `approval.json` pins the default vLLM profile to the project-built GHCR image from that run. To use its local OCI layout instead, extract the artifact and load the image before installing `approval-local.json`. [vLLM runtime setup](docs/runtimes.md#vllm)

```sh
sha256sum -c SHA256SUMS
image=$(podman pull --quiet "oci:$PWD/image:test")
podman tag "$image" localhost/strix-manager/vllm-rocm:test
```

For the Qwen4 provider, prepare the pinned model pack, configure the runtime in the web console, and install the reviewed plan on Podman or Kubernetes. [Strata Qwen4 runtime setup](docs/runtimes.md#prepare-strata-qwen4-for-the-split-deployment) · [Hardware verification](docs/evidence/strata-qwen4-2026-12-10.md)

Configure Podman device access and, on SELinux hosts, verify that the serving account can apply the confined process label. [ROCm on a generic Linux host](docs/podman-poc.md#rocm-on-a-generic-linux-host)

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
