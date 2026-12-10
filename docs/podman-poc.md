# Rootless Podman proof of concept

This starts the Strix Manager console, controller, Go Podman driver and inference gateway. The console and controller use authenticated loopback TLS, as do the controller and driver. The controller owns lifecycle jobs and gateway drain ordering. The driver alone uses the rootless Podman API to manage the inference container.

You need rootless Podman, OpenSSL, this repository, and access to `/dev/kfd` and `/dev/dri/renderD128`. The four app containers use host loopback. Choose an unused nginx port and make sure ports 8090, 8091, 8092, 18080, 18081 and 19091 are free.

## One-time setup

This example uses HTTP on port 8080. Replace `YOUR-CONSOLE-HOST` with the address clients will use. The script creates a private directory with backend configuration, separate controller and driver TLS and bearer credentials, and a `.env` containing the local paths and settings. The certificates are valid for a year. Replace each role’s TLS files together and recreate the app pod when rotating them.

```sh
python3 scripts/prepare-podman-smollm.py \
  --root "$(realpath -e "$HOME")/strix-direct" \
  --socket "$(realpath -e "$HOME")/strix-direct/api/podman.sock" \
  --origin http://YOUR-CONSOLE-HOST:8080 \
  --controller-port 8091 --driver-port 8092 --provider-port 18080 --gateway-control-port 19091 \
  --image localhost/strix-manager:test --driver-image localhost/strix-podman-driver:test

set -a; . "$HOME/strix-direct/.env"; set +a
cp deploy/podman/*.kube.yaml deploy/podman/nginx-*.conf "$STRIX_ROOT/"
```

The checked-in [example environment](../deploy/podman/.env.example) describes the values. Podman does not expand this `.env` inside kube-play YAML: **edit the copied files** using the values in `"$STRIX_ROOT/.env"` before starting:

1. In `app.kube.yaml` and the chosen proxy manifest, replace every `/var/home/YOU/strix-direct` with `STRIX_ROOT` and `runAsUser`/`runAsGroup` with `STRIX_UID`/`STRIX_GID`. Keep the driver's absolute host-path mounts identical inside and outside the container so Libpod resolves the same files.
2. In `app.kube.yaml`, use `STRIX_IMAGE` for the console, controller and gateway and `STRIX_DRIVER_IMAGE` for the driver, and set `STRIX_ORIGIN` and `STRIX_ALLOW_HTTP` from `.env`. Use `STRIX_CONTROLLER_PORT` in the controller listener and console URL. Set the driver listener and the controller’s driver URL to `STRIX_DRIVER_PORT`, and replace `YOUR-INSTALLATION` with `STRIX_DRIVER_INSTALLATION`. Keep `STRIX_DRIVER_HUB_DISCOVERY` consistent with `operator_hub_gguf` in `backend.json`. Set the gateway control and target ports to `STRIX_GATEWAY_CONTROL_PORT` and `STRIX_PROVIDER_PORT`. Set the render device in both `backend.json` and the app manifest if it differs from `/dev/dri/renderD128`.
3. In `nginx-http.conf`, change `listen 8443;` to the `STRIX_PROXY_PORT` value. The external origin and this port may differ if an upstream proxy is used.

HTTP sends credentials and session cookies unencrypted; use it only on a trusted network. If another proxy or Tailscale terminates HTTPS, set `--origin` to the external `https://` address and use `--proxy-port` for nginx's HTTP port. Set `STRIX_ALLOW_HTTP` to `0` in the app manifest and restrict nginx access to the trusted proxy.

For TLS at nginx, pass `--tls-cert /absolute/path/fullchain.pem --tls-key /absolute/path/privkey.pem` during setup and use an HTTPS origin. Edit `proxy-tls.kube.yaml` instead of `proxy-http.kube.yaml`, and set the listener in `nginx-tls.conf` to `STRIX_PROXY_PORT`. The setup copies the certificate and key into the private `tls` directory. Start only one of the proxy manifests.

Review `"$STRIX_ROOT/backend.json"`, especially `selinux_shared_relabel`. Build both app images from the same checkout and pull the configured inference image before activation:

```sh
podman build --target console -t localhost/strix-manager:test .
podman build --target podman-driver -t localhost/strix-podman-driver:test .
podman pull docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20
```

If you already have the pinned SmolLM2 GGUF, add `--model /absolute/path/to/file.gguf` during setup to use it offline. If the system CA bundle is elsewhere, use `--ca-bundle`.

## ROCm on a generic Linux host

Run Podman as the account that will serve models. Check that Linux exposes `/dev/kfd` and the AMD render node you intend to use. The account needs permission to open both devices through the distribution's device rules. `/dev/dri/renderD128` is the example node. Use your actual render node in `backend.json` and `app.kube.yaml`. [AMD container GPU access](https://rocm.docs.amd.com/projects/install-on-linux/en/latest/how-to/docker.html)

```sh
podman info --format '{{.Host.Security.Rootless}} {{.Host.Security.SELinuxEnabled}}'
ls -l /dev/kfd /dev/dri/renderD*
id
```

The first value should be `true`. The second indicates whether Podman uses SELinux. On a host without SELinux, leave `gpu.selinux_type` unset and use the host's normal Podman device-access policy. On an enforcing Fedora-style host, configure Qwen4 Strata to use `strix_rocm.process` for KFD memory mapping. The confined policy is designed for enforcing mode with `container_use_devices` off. [Observed KFD mapping failure and policy check](evidence/strata-qwen4-2026-12-10.md#podman-confinement)

### Install the confined policy on Fedora-style hosts

The example assumes the `targeted` SELinux policy, a `/dev/kfd` node labeled `hsa_device_t`, and the container template at `/usr/share/udica/templates/base_container.cil`. Fedora provides the template in `container-selinux` and `semodule` in `policycoreutils`. On a different SELinux distribution, have the administrator verify the local device label and container policy before using the module. [Fedora container-selinux package](https://packages.fedoraproject.org/pkgs/container-selinux/container-selinux/) · [Reviewed ROCm policy source](../host/0008-strix-rocm-device-policy.patch)

From the Strix Manager checkout, extract the CIL module from the reviewed host patch and have an administrator install it. `semodule` applies it to the running host.

```sh
policy_dir=$(mktemp -d)
awk '
  /^diff --git / { in_policy = ($0 ~ /\/strix_rocm\.cil$/) }
  in_policy && /^\+([^+]|$)/ { print substr($0, 2) }
' host/0008-strix-rocm-device-policy.patch > "$policy_dir/strix_rocm.cil"
test -s "$policy_dir/strix_rocm.cil" &&
  sudo semodule -s targeted -i /usr/share/udica/templates/base_container.cil \
    "$policy_dir/strix_rocm.cil"
```

Set `gpu.selinux_type` to `strix_rocm.process` in the approved `backend.json`. For example, a direct device setup using `/dev/dri/renderD128` has this `gpu` value.

```json
{
  "kind": "direct",
  "render_node": "/dev/dri/renderD128",
  "selinux_type": "strix_rocm.process"
}
```

Recreate the app Pod if the driver is already running so it reads the updated approvals.

After loading the digest-pinned Qwen4 provider image into the serving account's image store, substitute its reference below. Run the label check as that account before staging the model. The output should contain `:strix_rocm.process:`.

```sh
podman run --rm --pull=never --network none --user 0:0 \
  --read-only --cap-drop=all --security-opt no-new-privileges \
  --security-opt label=type:strix_rocm.process --entrypoint /bin/cat \
  REPLACE_WITH_PROVIDER_IMAGE_AT_DIGEST /proc/self/attr/current
```

The label check uses no model or GPU. The confined Qwen4 acceptance procedure imports the pinned pack, activates the provider, checks its label, and verifies MTP streaming through the gateway. [Rootless Podman acceptance](evidence/strata-qwen4-2026-12-10.md#rootless-podman-acceptance)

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

If the page does not load, check `podman logs strix-direct-console`, `podman logs strix-direct-controller`, and `podman logs strix-proxy-nginx`. Run `podman exec strix-direct-console /strix-manager healthcheck` and `podman exec strix-direct-controller /strix-manager healthcheck controller` to check the app listeners. For inference errors, check `podman logs strix-direct-gateway` and `podman logs strix-direct-driver`. A driver outage appears as `driver_unavailable` in the job log and suspends new inference requests. If the app checks pass, check nginx and make sure `STRIX_ORIGIN` exactly matches the browser's origin.

The console receives the browser login credentials and the controller’s token and CA. The controller receives SQLite state, the catalog, its own TLS material, the driver token and CA, and the gateway-control token. The driver alone mounts the read-only approvals, writable model and journal directories, source files, provider credential, Podman socket and GPU devices. The gateway receives its control token and the provider credential. SELinux setup labels the controller’s state directory and the shared files. The driver uses `spc_t` to reach the dedicated rootless socket.

The dashboard reports available host memory from the driver, memory pressure from the controller, and verified provider metrics from the driver. See [the platform driver notes](platform-drivers.md) for the operation journal and approval boundary.

## Move an existing installation to the Go driver

1. Submit **Stop** in the old console, wait for success, and verify removal of the owned inference container. Take down the old pods and stop all processes using the old state and journal. Resolve any pending direct Podman ownership or create intent before proceeding.
2. Back up the stopped installation, including its state, journal, catalog, approvals, model store and credentials. Keep the installation ID and the provider key used by Bifrost. The new controller migrates the existing SQLite file and the Go driver reads the existing published model layout.
3. Run setup in a fresh private scratch root. Copy its `driver-tls/` directory and `secrets/driver` to the stopped installation, preserving modes. If the old installation lacks controller TLS files, copy those as well. Update the new manifests with the existing paths and ports. On SELinux, apply the setup labels to the existing state and shared files.

   ```sh
   chcon -R -t container_file_t -l s0 "$STRIX_ROOT/state"
   chcon -t container_file_t -l s0 \
     "$STRIX_ROOT"/secrets/{operator,viewer,controller,gateway,provider,driver} \
     "$STRIX_ROOT"/controller-tls/{ca.pem,server.pem,server-key.pem} \
     "$STRIX_ROOT"/driver-tls/ca.pem "$STRIX_ROOT"/catalog.json
   ```

4. Start the rootless API and app pods. Sign in and verify the existing library and profiles before reactivating inference. To revert, stop inference through the new controller, bring down its pods, and restore the pre-migration backup before starting the old deployment.

## Repeat the split acceptance check

Export the two locally built images and run the disposable test on the rootless Podman account.

```sh
podman save --format oci-archive -o /tmp/strix-manager.oci.tar localhost/strix-manager:test
podman save --format oci-archive -o /tmp/strix-driver.oci.tar localhost/strix-podman-driver:test
python3 scripts/check-podman-split.py /tmp/strix-manager.oci.tar /tmp/strix-driver.oci.tar
```

Add `--bifrost` on a host with the ai-box Bifrost helper installed. The fixture imports and activates a synthetic GGUF provider, streams across a console restart, drains before a switch, and restarts the controller after creation and before start. It checks the recovered workload identity, a missing driver, and removal through Stop. It also inspects the running socket, mounts and devices. The synthetic provider does not run GPU inference.

## Earlier direct-backend runs

The physical Radeon 8060S check used the approved SmolLM2 and Qwen GGUFs and a temporary Bifrost instance. The [Halo run record](evidence/podman-halo-split-2026-12-08.md) has the build, exact model pins and repeatable command.

On 2026-12-07, a locally built image started the console and gateway with temporary configuration, accepted an operator login, imported and verified the pinned model, and saved the approved profile. Subsequent console checks confirmed that preview distinguishes a changed, unapproved profile and accepts and saves both generated profiles. These checks used a temporary API socket and did not start inference or exercise a TLS proxy. Podman warned that its OCI image build omitted the Containerfile health check; use `/healthz` to check the running console.

A later HTTP API test searched `tensorblock/SmolLM-135M-Instruct-GGUF`, added its Q3_K_M file, downloaded and independently rehashed 93,510,624 bytes, restarted the console, and staged the restored profile. A viewer account was denied the search action. This did not exercise the new form in a browser or run that model on the GPU.

A separate temporary Podman test imported the same public model through the new flow, activated it using a synthetic runtime that checked the model file, confirmed the gateway's model identity, restarted the console, and stopped the workload. The synthetic runtime did not perform GPU inference.

The local image was also exported as an OCI archive and passed the image-content and demo API checks used by the test-image workflow. This was a local check, not a successful GitHub workflow run or a published image.

A separate rootless Podman fixture using current debug-built binaries and a synthetic provider exercised import, activation, benchmarking, provider/gateway/console restart recovery and stop. The provider did not run GPU inference. During the fixture's provider restart, Podman resorted to SIGKILL after a four-second stop timeout; the synthetic provider recovered. The fixture separately checked that the console exited cleanly on restart.

Kubernetes is a future, unvalidated deployment path. Its design and example manifests are in [orchestration](orchestration.md#kubernetes-target); they have not been tested on a cluster.
