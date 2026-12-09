# Direct Podman proof of concept

This starts the Strix Manager console, controller and inference gateway with rootless Podman. The console sends authenticated requests to the controller over private loopback TLS. The controller owns lifecycle jobs and uses the Podman API to manage the inference container. The separate gateway handles inference and drains in-flight requests before the controller switches or stops a model.

You need rootless Podman, OpenSSL, this repository, and access to `/dev/kfd` and `/dev/dri/renderD128`. The three app containers listen on host loopback. Choose an unused nginx port and make sure ports 8090, 8091, 18080, 18081 and 19091 are free. Stop another GPU inference workload before activating a model if memory is insufficient.

## One-time setup

This example uses HTTP on port 8080. Replace `YOUR-CONSOLE-HOST` with the address clients will use. The script creates a private directory with backend configuration, credentials, a controller certificate and CA for `127.0.0.1`, and a `.env` containing your paths and settings. Copy the manifest templates in the next command. The controller certificate and its CA are valid for a year. Generate and replace the TLS files together before they expire, then recreate the app pod to pick up the file mounts.

```sh
python3 scripts/prepare-podman-smollm.py \
  --root "$(realpath -e "$HOME")/strix-direct" \
  --socket "$(realpath -e "$HOME")/strix-direct/api/podman.sock" \
  --origin http://YOUR-CONSOLE-HOST:8080 \
  --controller-port 8091 --provider-port 18080 --gateway-control-port 19091

set -a; . "$HOME/strix-direct/.env"; set +a
cp deploy/podman/*.kube.yaml deploy/podman/nginx-*.conf "$STRIX_ROOT/"
```

The checked-in [example environment](../deploy/podman/.env.example) describes the values. Podman does not expand this `.env` inside kube-play YAML: **edit the copied files** using the values in `"$STRIX_ROOT/.env"` before starting:

1. In `app.kube.yaml` and the chosen proxy manifest, replace every `/var/home/YOU/strix-direct` with `STRIX_ROOT` and `runAsUser`/`runAsGroup` with `STRIX_UID`/`STRIX_GID`. For the controller's host-path mounts that use `STRIX_ROOT` inside the container, keep the same absolute path as on the host so Podman resolves the same files.
2. In `app.kube.yaml`, set all three app image references to `STRIX_IMAGE`, and set `STRIX_ORIGIN` and `STRIX_ALLOW_HTTP` from `.env`. Use `STRIX_CONTROLLER_PORT` in the controller listener and the console's controller URL. Set the gateway control and target ports to `STRIX_GATEWAY_CONTROL_PORT` and `STRIX_PROVIDER_PORT`. Set the render device in both `backend.json` and the app manifest if it differs from `/dev/dri/renderD128`.
3. In `nginx-http.conf`, change `listen 8443;` to the `STRIX_PROXY_PORT` value. The external origin and this port may differ if an upstream proxy is used.

HTTP sends credentials and session cookies unencrypted; use it only on a trusted network. If another proxy or Tailscale terminates HTTPS, set `--origin` to the external `https://` address and use `--proxy-port` for nginx's HTTP port. Set `STRIX_ALLOW_HTTP` to `0` in the app manifest and restrict nginx access to the trusted proxy.

For TLS at nginx, pass `--tls-cert /absolute/path/fullchain.pem --tls-key /absolute/path/privkey.pem` during setup and use an HTTPS origin. Edit `proxy-tls.kube.yaml` instead of `proxy-http.kube.yaml`, and set the listener in `nginx-tls.conf` to `STRIX_PROXY_PORT`. The setup copies the certificate and key into the private `tls` directory. Start only one of the proxy manifests.

Review `"$STRIX_ROOT/backend.json"`, especially `selinux_shared_relabel`. The app manifest defaults to the GHCR test image. If the package is private, run `podman login ghcr.io`. Pull the configured inference image before activation:

```sh
podman pull docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20
```

If you already have the pinned SmolLM2 GGUF, add `--model /absolute/path/to/file.gguf` during setup to use it offline. If the system CA bundle is elsewhere, use `--ca-bundle`.

## Start

Start the dedicated Podman API process and leave it running (it does not require a systemd service):

```sh
podman system service --time 0 "unix://$STRIX_API_SOCKET"
```

In another terminal, load the local environment and start the app and the separate nginx pod:

```sh
set -a; . "$HOME/strix-direct/.env"; set +a
podman kube play "$STRIX_ROOT/app.kube.yaml"
podman kube play "$STRIX_ROOT/proxy-http.kube.yaml"
```

For TLS at nginx, use `proxy-tls.kube.yaml` in the second command.

Open the configured origin and sign in with `cat ~/strix-direct/secrets/operator`. In **Library**, enter a public Hugging Face repository such as `bartowski/SmolLM2-135M-Instruct-GGUF`, choose a GGUF or complete shard set, and select **Add and download**. The console pins the repository revision, verifies each file's published size and SHA-256, and creates a profile using the configured runtime. When the download succeeds, activate that profile in **Run a model**. The default catalog also includes a pinned SmolLM2 entry that can be imported directly.

The POC currently supports public GGUFs through this flow, including complete standard numbered shard sets (up to 128 files and 160 GiB total). Gated or private repositories and other formats are not yet supported. Metadata does not guarantee that a model is compatible or will fit in memory. For newly selected models, preflight uses a conservative fixed KV-cache allowance rather than model-specific metadata; the actual memory requirement may differ. The operator is trusting the selected publisher's model data and must use only models appropriate for the configured runtime.

To try rollback with the built-in SmolLM2 entry, save the profiles in **Run a model**: `smollm-test` with alias `smollm-test` and context 2048, and `smollm-small` with the same alias and context 1024. Select the built-in SmolLM2 model and Vulkan runtime for both. Activate them in turn, then select **Roll back**. Use **Stop** in the console to stop inference; stopping or restarting the console alone leaves the inference container running. To remove the pods after testing, run `podman kube down "$STRIX_ROOT/proxy-http.kube.yaml"` and `podman kube down "$STRIX_ROOT/app.kube.yaml"` (use `proxy-tls.kube.yaml` if you started the TLS proxy).

Once the profile is ready, check the OpenAI-compatible inference endpoint from the host:

```sh
curl -fsS http://127.0.0.1:18081/v1/models \
  -H "Authorization: Bearer $(cat "$HOME/strix-direct/secrets/provider")"
```

The response should include the active profile's alias. A host client can use the OpenAI-compatible base URL `http://127.0.0.1:18081/v1` and the provider credential in `~/strix-direct/secrets/provider`. If connecting Bifrost, route its backend to the gateway on port 18081 and configure its backend credential to match. This puts Bifrost streams under the controller's drain and switch sequence. Gateway control remains on `127.0.0.1:19091` and uses the separate gateway credential.

If the page does not load, check `podman logs strix-direct-console`, `podman logs strix-direct-controller`, and `podman logs strix-proxy-nginx`. Run `podman exec strix-direct-console /strix-manager healthcheck` and `podman exec strix-direct-controller /strix-manager healthcheck controller` to check the app listeners. For inference errors, also check `podman logs strix-direct-gateway`. If the app checks pass, check nginx and make sure `STRIX_ORIGIN` exactly matches the browser's origin.

The console port is plain HTTP behind nginx. Keep the console, controller, gateway and runtime on loopback. The console mounts only its web login credentials and the controller token and public CA. The controller mounts approved configuration read-only, owns the writable state, models and journal, and receives the Podman socket and GPU devices. The gateway receives the provider and gateway credentials. On SELinux hosts the setup labels the individual file mounts shared with the console and gateway. The controller uses `spc_t` to reach the Podman socket, which grants the authority of its owner. Use the dedicated rootless socket. For configuration and network details, see [orchestration](orchestration.md#standalone-target).

The Podman dashboard reads available memory and 10-second memory pressure from the controller container's `/proc` view. These figures describe system memory and pressure. Unavailable readings remain blank.

## Move an existing installation to the split

1. Submit **Stop** in the old console, wait for the job to succeed, and verify that the managed inference container has been removed. Take down the old app and proxy pods and stop any process still using the old state directory. Only one state writer may run during or after the move.
2. Back up the stopped installation, including `state/`, `journal/`, `backend.json`, `catalog.json`, and the credentials. Keep the existing root and absolute paths so the controller can read the existing `state/console.sqlite`, verified models and ownership journal in place. Retain the installation ID and the provider key used by Bifrost. Keep the state and journal directories owner-only. If restoring to new storage, restore from the stopped backup and update absolute paths in the configuration and manifests before startup.
3. The setup command refuses to overwrite an existing root. Run it with a fresh private scratch root and copy only its `controller-tls/` directory and `secrets/controller` file into the stopped installation, preserving modes. Update the new manifest copies using the existing root and port settings. The controller listener and console URL must use the same port. On SELinux hosts, apply the same labels as setup to the existing installation's console and gateway mounts. Repeat the labeling if you replace a credential or CA file.

   ```sh
   chcon -t container_file_t -l s0 \
     "$STRIX_ROOT"/secrets/{operator,viewer,controller,gateway,provider} \
     "$STRIX_ROOT/controller-tls/ca.pem"
   ```

4. Start the API and the split pods as above. Confirm the controller health check and sign in to verify that the saved library and profiles appear before reactivating inference. Only the controller mounts the database. To revert, stop the split pods and restore the pre-migration backup before starting the old deployment.

## Repeat the split acceptance check

Run `python3 scripts/check-podman-split.py /absolute/path/to/manager.oci.tar` to test the checked-in manifests using a temporary rootless Podman service, synthetic model and provider, and the cached Rust builder and nginx images. Add `--bifrost` on a host with the ai-box Bifrost helper installed to stream through Bifrost. The check verifies real mounts, device nodes and socket access, imports and activates a model, restarts the console during a stream, checks drain and switch, then stops the provider. The synthetic runtime exercises the wiring without running GPU inference.

The physical Radeon 8060S check uses the approved SmolLM2 and Qwen GGUFs and a temporary Bifrost instance. The [Halo run record](evidence/podman-halo-split-2026-12-08.md) has the build, exact model pins and repeatable command.

On 2026-12-07, a locally built image started the console and gateway with temporary configuration, accepted an operator login, imported and verified the pinned model, and saved the approved profile. Subsequent console checks confirmed that preview distinguishes a changed, unapproved profile and accepts and saves both generated profiles. These checks used a temporary API socket and did not start inference or exercise a TLS proxy. Podman warned that its OCI image build omitted the Containerfile health check; use `/healthz` to check the running console.

A later HTTP API test searched `tensorblock/SmolLM-135M-Instruct-GGUF`, added its Q3_K_M file, downloaded and independently rehashed 93,510,624 bytes, restarted the console, and staged the restored profile. A viewer account was denied the search action. This did not exercise the new form in a browser or run that model on the GPU.

A separate temporary Podman test imported the same public model through the new flow, activated it using a synthetic runtime that checked the model file, confirmed the gateway's model identity, restarted the console, and stopped the workload. The synthetic runtime did not perform GPU inference.

The local image was also exported as an OCI archive and passed the image-content and demo API checks used by the test-image workflow. This was a local check, not a successful GitHub workflow run or a published image.

A separate rootless Podman fixture using current debug-built binaries and a synthetic provider exercised import, activation, benchmarking, provider/gateway/console restart recovery and stop. The provider did not run GPU inference. During the fixture's provider restart, Podman resorted to SIGKILL after a four-second stop timeout; the synthetic provider recovered. The fixture separately checked that the console exited cleanly on restart.

Kubernetes is a future, unvalidated deployment path. Its design and example manifests are in [orchestration](orchestration.md#kubernetes-target); they have not been tested on a cluster.
