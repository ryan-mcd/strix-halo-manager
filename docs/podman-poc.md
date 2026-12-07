# Direct Podman proof of concept

This starts Strix Manager and its gateway with rootless Podman. The console uses the Podman API to start the inference container; it does not manage host systemd services or require the legacy broker. This is a test setup, not a production release.

You need Podman, this repository, an image tagged `localhost/strix-manager:test` (see [Download a test image](../README.md#download-a-test-image)), and a TLS reverse proxy or Tailscale HTTPS endpoint forwarding to this machine's port 8090. If no workflow artifact is available, build it with `podman build --target console -t localhost/strix-manager:test -f Containerfile .`. The commands below use ports 18080, 18081, 8090 and 19091; check that they are free first. They also assume the GPU devices are `/dev/kfd` and `/dev/dri/renderD128` and that your user can access them. Stop any other GPU inference workload before activating the test model if memory is insufficient.

## Prepare the model and configuration

Download `SmolLM2-135M-Instruct-Q4_K_M.gguf` from the [pinned model revision](https://huggingface.co/bartowski/SmolLM2-135M-Instruct-GGUF/tree/09816acd5d99df7be770d85ea30822623dab342c). The setup script verifies its size and SHA-256, creates a new private directory, and generates the configuration and credentials. It refuses to overwrite an existing directory.

On the development machine, a copy was available at `/tmp/strix-gguf.2e0Bmo/SmolLM2-135M-Instruct-Q4_K_M.gguf` when this guide was written. Temporary files can disappear; download it if that path is no longer present.

```sh
python3 scripts/prepare-podman-smollm.py \
  --root "$(realpath -e "$HOME")/strix-direct" \
  --model /absolute/path/to/SmolLM2-135M-Instruct-Q4_K_M.gguf \
  --socket "/run/user/$(id -u)/podman/podman.sock" \
  --provider-port 18080 --gateway-control-port 19091

podman pull docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20
```

Review `~/strix-direct/backend.json`, especially the render device and `selinux_shared_relabel`. The pinned model and runtime are the approved test pair; other models require an approved catalog and plan.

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

Open the HTTPS origin and sign in with `cat ~/strix-direct/secrets/operator`. In **Library**, import the model. In **Run a model**, create the profile shown in `~/strix-direct/profile.json`: ID and alias `smollm-test`, the SmolLM2 model and Vulkan runtime, and context 2048. Save and activate it. To try switching and rollback, also save the profile in `~/strix-direct/profile-alternate.json`: ID `smollm-small`, alias `smollm-test`, the same model and runtime, and context 1024. Activate it, then select **Roll back** to return to the first profile. The POC approves these exact profiles; other combinations require an administrator to update the approved plans in `backend.json` and restart the console. Use **Stop** in the console to stop inference; stopping or restarting the console alone leaves the inference container running. To remove the console and gateway after testing, run `podman rm -f strix-direct-console strix-direct-gateway`.

If you stop the console and gateway containers without removing them, start the Podman API again if needed, then run `podman start strix-direct-gateway strix-direct-console`. Your configuration and console state remain in `~/strix-direct`.

Once the profile is ready, check the OpenAI-compatible inference endpoint from the host:

```sh
curl -fsS http://127.0.0.1:18081/v1/models \
  -H "Authorization: Bearer $(cat "$HOME/strix-direct/secrets/provider")"
```

The response should include `smollm-test`. A host client can use the OpenAI-compatible base URL `http://127.0.0.1:18081/v1` and the provider credential in `~/strix-direct/secrets/provider`. If connecting Bifrost, route its backend to the gateway on port 18081 and configure its backend credential to match. Use the gateway port, so the console can drain requests before switching or stopping a model.

If the page does not load, check `podman logs strix-direct-console` and `podman logs strix-direct-gateway`. On the host, `curl -i http://127.0.0.1:8090/healthz` should return HTTP 204. If that works but the HTTPS page does not, check the reverse proxy and make sure `STRIX_ORIGIN` exactly matches the browser's HTTPS origin.

The console port is plain HTTP behind your proxy; restrict access to that port and keep the gateway and runtime ports private. `label=disable` relaxes SELinux confinement for this POC. Access to the Podman socket grants the authority of its owner; a rootful socket grants host-root authority even if the console itself is unprivileged. For configuration options, network details and test limitations, see [orchestration](orchestration.md#standalone-target).

The Podman dashboard reads available memory and 10-second memory pressure from the console container's `/proc` view. These are system readings, not a measurement of GPU allocation or a container memory limit; unavailable readings remain blank. Other hardware telemetry may be unavailable in the POC.

On 2026-12-07, a locally built image started the console and gateway with temporary configuration, accepted an operator login, imported and verified the pinned model, and saved the approved profile. Subsequent console checks confirmed that preview distinguishes a changed, unapproved profile and accepts and saves both generated profiles. These checks used a temporary API socket and did not start inference or exercise a TLS proxy. Podman warned that its OCI image build omitted the Containerfile health check; use `/healthz` to check the running console.

The local image was also exported as an OCI archive and passed the image-content and demo API checks used by the test-image workflow. This was a local check, not a successful GitHub workflow run or a published image.

A separate rootless Podman fixture using current debug-built binaries and a synthetic provider exercised import, activation, benchmarking, provider/gateway/console restart recovery and stop. The provider did not run GPU inference. During the fixture's provider restart, Podman resorted to SIGKILL after a four-second stop timeout; the synthetic provider recovered. The fixture separately checked that the console exited cleanly on restart.

Kubernetes is a future, unvalidated deployment path. Its design and example manifests are in [orchestration](orchestration.md#kubernetes-target); they have not been tested on a cluster.
