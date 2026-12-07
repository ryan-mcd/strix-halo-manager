# Direct Podman proof of concept

This starts Strix Manager and its gateway with rootless Podman. The console uses the Podman API to start the inference container; it does not manage host systemd services or require the legacy broker. This is a test setup, not a production release.

You need Podman, this repository, an image tagged `localhost/strix-manager:test` (see [Download a test image](../README.md#download-a-test-image) for the GHCR pull and artifact options), and a TLS reverse proxy or Tailscale HTTPS endpoint forwarding to this machine's port 8090. If no published image or workflow artifact is available, build it with `podman build --target console -t localhost/strix-manager:test -f Containerfile .`. The commands below use ports 18080, 18081, 8090 and 19091; check that they are free first. They also assume the GPU devices are `/dev/kfd` and `/dev/dri/renderD128` and that your user can access them. Stop any other GPU inference workload before activating the test model if memory is insufficient.

## Prepare the configuration

The setup script creates a new private directory with configuration and credentials; it does not download a model. It copies the system CA bundle for public Hugging Face connections and refuses to overwrite an existing directory. If your system uses a different CA bundle, pass its path with `--ca-bundle`.

```sh
python3 scripts/prepare-podman-smollm.py \
  --root "$(realpath -e "$HOME")/strix-direct" \
  --socket "/run/user/$(id -u)/podman/podman.sock" \
  --provider-port 18080 --gateway-control-port 19091

podman pull docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20
```

Review `~/strix-direct/backend.json`, especially the render device and `selinux_shared_relabel`. The configured runtime image is fixed; selecting a model in the UI does not grant control over container images, commands, devices, or mounts. If you already have the pinned SmolLM2 GGUF, add `--model /absolute/path/to/file.gguf` to prepare it for offline import instead.

## Start

In a terminal, start the Podman API and leave it running. If your user already has a Podman API at this socket, use that instead.

```sh
mkdir -p "/run/user/$(id -u)/podman"
podman system service --time 0 "unix:///run/user/$(id -u)/podman/podman.sock"
```

In another terminal, pass the prepared directory and the external HTTPS origin served by your proxy. The helper starts the gateway and console and checks that the console is healthy:

```sh
bash scripts/start-podman-poc.sh "$HOME/strix-direct" https://YOUR-CONSOLE-HOST
```

Open the HTTPS origin and sign in with `cat ~/strix-direct/secrets/operator`. In **Library**, enter a public Hugging Face repository such as `bartowski/SmolLM2-135M-Instruct-GGUF`, choose a single-file GGUF, and select **Add and download**. The console pins the repository revision, verifies the file's published size and SHA-256, and creates a profile using the configured runtime. When the download succeeds, activate that profile in **Run a model**. The default catalog also includes a pinned SmolLM2 entry that can be imported directly.

The POC currently supports public, single-file GGUFs through this flow; gated or private repositories, split models, and other formats are not yet supported. Metadata does not guarantee that a model is compatible or will fit in memory. For newly selected models, preflight uses a conservative fixed KV-cache allowance rather than model-specific metadata; the actual memory requirement may differ. The operator is trusting the selected publisher's model data and must use only models appropriate for the configured runtime.

To try rollback with the built-in SmolLM2 entry, save the profiles in **Run a model**: `smollm-test` with alias `smollm-test` and context 2048, and `smollm-small` with the same alias and context 1024. Select the built-in SmolLM2 model and Vulkan runtime for both. Activate them in turn, then select **Roll back**. Use **Stop** in the console to stop inference; stopping or restarting the console alone leaves the inference container running. To remove the console and gateway after testing, run `podman rm -f strix-direct-console strix-direct-gateway`.

Existing setups created by the earlier offline-only script need an administrator to copy a trusted PEM CA bundle to the private setup directory, set `hub_ca_bundle` to its absolute path and `operator_hub_gguf` to `true` in `backend.json`, then restart the console. New setups enable this automatically. Selected model plans are retained in the private journal so running workloads can be reconciled after a console restart.

If you stop the console and gateway containers without removing them, start the Podman API again if needed, then run `podman start strix-direct-gateway strix-direct-console`. Your configuration and console state remain in `~/strix-direct`.

Once the profile is ready, check the OpenAI-compatible inference endpoint from the host:

```sh
curl -fsS http://127.0.0.1:18081/v1/models \
  -H "Authorization: Bearer $(cat "$HOME/strix-direct/secrets/provider")"
```

The response should include the active profile's alias. A host client can use the OpenAI-compatible base URL `http://127.0.0.1:18081/v1` and the provider credential in `~/strix-direct/secrets/provider`. If connecting Bifrost, route its backend to the gateway on port 18081 and configure its backend credential to match. Use the gateway port, so the console can drain requests before switching or stopping a model.

If the page does not load, check `podman logs strix-direct-console` and `podman logs strix-direct-gateway`. On the host, `curl -i http://127.0.0.1:8090/healthz` should return HTTP 204. If that works but the HTTPS page does not, check the reverse proxy and make sure `STRIX_ORIGIN` exactly matches the browser's HTTPS origin.

The console port is plain HTTP behind your proxy; restrict access to that port and keep the gateway and runtime ports private. `label=disable` relaxes SELinux confinement for this POC. Access to the Podman socket grants the authority of its owner; a rootful socket grants host-root authority even if the console itself is unprivileged. For configuration options, network details and test limitations, see [orchestration](orchestration.md#standalone-target).

The Podman dashboard reads available memory and 10-second memory pressure from the console container's `/proc` view. These are system readings, not a measurement of GPU allocation or a container memory limit; unavailable readings remain blank. Other hardware telemetry may be unavailable in the POC.

On 2026-12-07, a locally built image started the console and gateway with temporary configuration, accepted an operator login, imported and verified the pinned model, and saved the approved profile. Subsequent console checks confirmed that preview distinguishes a changed, unapproved profile and accepts and saves both generated profiles. These checks used a temporary API socket and did not start inference or exercise a TLS proxy. Podman warned that its OCI image build omitted the Containerfile health check; use `/healthz` to check the running console.

A later HTTP API test searched `tensorblock/SmolLM-135M-Instruct-GGUF`, added its Q3_K_M file, downloaded and independently rehashed 93,510,624 bytes, restarted the console, and staged the restored profile. A viewer account was denied the search action. This did not exercise the new form in a browser or run that model on the GPU.

A separate temporary Podman test imported the same public model through the new flow, activated it using a synthetic runtime that checked the model file, confirmed the gateway's model identity, restarted the console, and stopped the workload. The synthetic runtime did not perform GPU inference.

The local image was also exported as an OCI archive and passed the image-content and demo API checks used by the test-image workflow. This was a local check, not a successful GitHub workflow run or a published image.

A separate rootless Podman fixture using current debug-built binaries and a synthetic provider exercised import, activation, benchmarking, provider/gateway/console restart recovery and stop. The provider did not run GPU inference. During the fixture's provider restart, Podman resorted to SIGKILL after a four-second stop timeout; the synthetic provider recovered. The fixture separately checked that the console exited cleanly on restart.

Kubernetes is a future, unvalidated deployment path. Its design and example manifests are in [orchestration](orchestration.md#kubernetes-target); they have not been tested on a cluster.
