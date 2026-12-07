# Direct Podman proof of concept

This starts Strix Manager and its gateway with rootless Podman. The console uses the Podman API to start the inference container; it does not manage host systemd services or require the legacy broker. This is a test setup, not a production release.

You need rootless Podman, this repository, a TLS certificate and key for the HTTPS address you will use, and access to `/dev/kfd` and `/dev/dri/renderD128`. The console and gateway use host loopback; nginx listens on port 8443. Ports 8090, 18080, 18081, 19091 and 8443 must be available. Allow access to 8443 through your firewall or Tailscale as appropriate. Stop another GPU inference workload before activating a model if memory is insufficient.

## One-time setup

Use an HTTPS origin matching your certificate and the address clients will use, including `:8443` when connecting directly. This creates a private directory containing credentials, backend configuration and two kube-play manifests; it does not download a model. The dedicated API socket avoids relabeling a shared Podman socket directory.

```sh
python3 scripts/prepare-podman-smollm.py \
  --root "$(realpath -e "$HOME")/strix-direct" \
  --socket "$(realpath -e "$HOME")/strix-direct/api/podman.sock" \
  --origin https://YOUR-CONSOLE-HOST:8443 \
  --tls-cert /absolute/path/to/fullchain.pem \
  --tls-key /absolute/path/to/privkey.pem \
  --provider-port 18080 --gateway-control-port 19091
```

The manifests use `ghcr.io/ryan-mcd/strix-halo-manager:test` by default; use `--image` to select another console image. You may need `podman login ghcr.io` if the package is private. Pull the configured inference image before activation:

```sh
podman pull docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20
```

Review `~/strix-direct/backend.json`, especially the render device and `selinux_shared_relabel`. If the render device differs from `/dev/dri/renderD128`, update both `backend.json` and the device resource in `app.kube.yaml`. If you already have the pinned SmolLM2 GGUF, add `--model /absolute/path/to/file.gguf` during setup to use it offline. If the system CA bundle is elsewhere, use `--ca-bundle`.

## Start

Start the dedicated Podman API process and leave it running (it does not require a systemd service):

```sh
podman system service --time 0 "unix://$HOME/strix-direct/api/podman.sock"
```

In another terminal, start the app and the separate nginx pod:

```sh
podman kube play "$HOME/strix-direct/app.kube.yaml"
podman kube play "$HOME/strix-direct/proxy.kube.yaml"
```

Open the HTTPS origin and sign in with `cat ~/strix-direct/secrets/operator`. In **Library**, enter a public Hugging Face repository such as `bartowski/SmolLM2-135M-Instruct-GGUF`, choose a GGUF or complete shard set, and select **Add and download**. The console pins the repository revision, verifies each file's published size and SHA-256, and creates a profile using the configured runtime. When the download succeeds, activate that profile in **Run a model**. The default catalog also includes a pinned SmolLM2 entry that can be imported directly.

The POC currently supports public GGUFs through this flow, including complete standard numbered shard sets (up to 128 files and 160 GiB total). Gated or private repositories and other formats are not yet supported. Metadata does not guarantee that a model is compatible or will fit in memory. For newly selected models, preflight uses a conservative fixed KV-cache allowance rather than model-specific metadata; the actual memory requirement may differ. The operator is trusting the selected publisher's model data and must use only models appropriate for the configured runtime.

To try rollback with the built-in SmolLM2 entry, save the profiles in **Run a model**: `smollm-test` with alias `smollm-test` and context 2048, and `smollm-small` with the same alias and context 1024. Select the built-in SmolLM2 model and Vulkan runtime for both. Activate them in turn, then select **Roll back**. Use **Stop** in the console to stop inference; stopping or restarting the console alone leaves the inference container running. To remove the pods after testing, run `podman kube down "$HOME/strix-direct/proxy.kube.yaml"` and `podman kube down "$HOME/strix-direct/app.kube.yaml"`.

For an existing setup, create a new directory using the one-time setup above; the generator does not overwrite existing configuration. Your old state and models remain in the old directory. Restart the API and run the kube-play commands again after stopping or removing the pods.

Once the profile is ready, check the OpenAI-compatible inference endpoint from the host:

```sh
curl -fsS http://127.0.0.1:18081/v1/models \
  -H "Authorization: Bearer $(cat "$HOME/strix-direct/secrets/provider")"
```

The response should include the active profile's alias. A host client can use the OpenAI-compatible base URL `http://127.0.0.1:18081/v1` and the provider credential in `~/strix-direct/secrets/provider`. If connecting Bifrost, route its backend to the gateway on port 18081 and configure its backend credential to match. Use the gateway port, so the console can drain requests before switching or stopping a model.

If the page does not load, check `podman logs strix-direct-console`, `podman logs strix-direct-gateway`, and `podman logs strix-proxy-nginx`. On the host, `curl -i http://127.0.0.1:8090/healthz` should return HTTP 204. If that works but the HTTPS page does not, check the reverse proxy and make sure `STRIX_ORIGIN` exactly matches the browser's HTTPS origin.

The console port is plain HTTP behind your proxy; restrict access to that port and keep the gateway and runtime ports private. The manifests use `spc_t`, which weakens SELinux confinement for this POC. Kube play relabels hostPath volumes; use only the dedicated directories created by setup. Access to the Podman socket grants the authority of its owner; a rootful socket grants host-root authority even if the console itself is unprivileged. For configuration options, network details and test limitations, see [orchestration](orchestration.md#standalone-target).

The Podman dashboard reads available memory and 10-second memory pressure from the console container's `/proc` view. These are system readings, not a measurement of GPU allocation or a container memory limit; unavailable readings remain blank. Other hardware telemetry may be unavailable in the POC.

On 2026-12-07, a locally built image started the console and gateway with temporary configuration, accepted an operator login, imported and verified the pinned model, and saved the approved profile. Subsequent console checks confirmed that preview distinguishes a changed, unapproved profile and accepts and saves both generated profiles. These checks used a temporary API socket and did not start inference or exercise a TLS proxy. Podman warned that its OCI image build omitted the Containerfile health check; use `/healthz` to check the running console.

A later HTTP API test searched `tensorblock/SmolLM-135M-Instruct-GGUF`, added its Q3_K_M file, downloaded and independently rehashed 93,510,624 bytes, restarted the console, and staged the restored profile. A viewer account was denied the search action. This did not exercise the new form in a browser or run that model on the GPU.

A separate temporary Podman test imported the same public model through the new flow, activated it using a synthetic runtime that checked the model file, confirmed the gateway's model identity, restarted the console, and stopped the workload. The synthetic runtime did not perform GPU inference.

The local image was also exported as an OCI archive and passed the image-content and demo API checks used by the test-image workflow. This was a local check, not a successful GitHub workflow run or a published image.

A separate rootless Podman fixture using current debug-built binaries and a synthetic provider exercised import, activation, benchmarking, provider/gateway/console restart recovery and stop. The provider did not run GPU inference. During the fixture's provider restart, Podman resorted to SIGKILL after a four-second stop timeout; the synthetic provider recovered. The fixture separately checked that the console exited cleanly on restart.

Kubernetes is a future, unvalidated deployment path. Its design and example manifests are in [orchestration](orchestration.md#kubernetes-target); they have not been tested on a cluster.
