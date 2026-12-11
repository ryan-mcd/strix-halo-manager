# Strix Manager deployment quick start

Use **rootless Podman** to run Strix Manager directly on a single Strix Halo Linux host. Use **Kubernetes** if you already operate a cluster and want it to manage GPU placement, storage, and workload admission. Both deployments provide the browser console and an OpenAI-compatible inference gateway.

Run the commands from the repository root. Use the manager and the driver for your platform from the same build. Pin Kubernetes app images to their build digests and use the runtime digest specified in each approved plan. [Test images and OCI archives](../README.md#download-the-test-images)

## Rootless Podman

You need Podman, Python 3, OpenSSL, `curl`, and a serving account with access to `/dev/kfd` and the AMD render node. The example uses `/dev/dri/renderD128` and reserves host ports 8090–8092, 8443, 18080–18081, and 19091. Run Podman as the serving account. [Device access and SELinux setup](podman-poc.md#rocm-on-a-generic-linux-host)

### Prepare the local installation

Build the manager and Podman driver with the tags below, or load a matched pair from the test-image workflow and tag them with these names. The setup command creates a private configuration directory, credentials, internal TLS certificates, and a pinned SmolLM2 135M Q4 model entry. To use a local copy of the pinned GGUF, pass `--model /absolute/path/to/file.gguf`.

```sh
podman build --target console -t localhost/strix-manager:test .
podman build --target podman-driver -t localhost/strix-podman-driver:test .

root="$(realpath -e "$HOME")/strix-direct"
python3 scripts/prepare-podman-smollm.py \
  --root "$root" --socket "$root/api/podman.sock" \
  --origin http://127.0.0.1:8443 --provider-port 18080 --gateway-control-port 19091 \
  --image localhost/strix-manager:test --driver-image localhost/strix-podman-driver:test
. "$root/.env"
cp deploy/podman/app.kube.yaml deploy/podman/proxy-http.kube.yaml \
  deploy/podman/nginx-http.conf "$STRIX_ROOT/"
```

Podman kube play reads the copied YAML directly. Set its host paths and user IDs before launch.

- In both YAML files, replace `/var/home/YOU/strix-direct` with `STRIX_ROOT`, and set `runAsUser` and `runAsGroup` to `STRIX_UID` and `STRIX_GID` from `.env`.
- In `app.kube.yaml`, set the console, controller, and gateway `image` fields to `STRIX_IMAGE` and the driver `image` to `STRIX_DRIVER_IMAGE`. Replace `http://YOUR-HOST:8080` and `YOUR-INSTALLATION` with `STRIX_ORIGIN` and `STRIX_DRIVER_INSTALLATION`. Review `selinux_shared_relabel` in `backend.json`. For a different render node, update both `app.kube.yaml` and `backend.json`.
- In `nginx-http.conf`, change `listen 8443;` to `listen 127.0.0.1:8443;`. For browser access from another machine, configure HTTPS at nginx or an upstream proxy and set the external origin accordingly. [Manifest edits and HTTPS setup](podman-poc.md#one-time-setup)

### Start and sign in

Pull the approved runtime and start the dedicated rootless Podman API. Leave this terminal running.

```sh
runtime_image=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["plans"][0]["runtime"]["image"])' "$STRIX_ROOT/backend.json")
podman pull "$runtime_image"
podman system service --time 0 "unix://$STRIX_API_SOCKET"
```

In another terminal, start the app and its separate nginx pod. The health check returns HTTP 204 once the console is ready. Open `http://127.0.0.1:8443` and sign in with the operator token printed below.

```sh
. "$HOME/strix-direct/.env"
podman kube play "$STRIX_ROOT/app.kube.yaml"
podman kube play "$STRIX_ROOT/proxy-http.kube.yaml"
curl -fsS -o /dev/null -w '%{http_code}\n' "$STRIX_ORIGIN/healthz"
cat "$STRIX_ROOT/secrets/operator"
```

### Follow CI test images

For a development server that tracks `main`, set the console, controller and gateway images in the installed `app.kube.yaml` to `ghcr.io/ryan-mcd/strix-halo-manager:test`. Set the driver image to `ghcr.io/ryan-mcd/strix-halo-manager-podman-driver:test`. Set `imagePullPolicy: IfNotPresent` on those four containers so a restart uses the locally staged images when available.

For each update, pull both images as the serving account and check that they report the same source commit. CI publishes the tags separately, so they can briefly point to different builds.

```sh
manager_image=ghcr.io/ryan-mcd/strix-halo-manager:test
driver_image=ghcr.io/ryan-mcd/strix-halo-manager-podman-driver:test
podman pull "$manager_image" && podman pull "$driver_image" &&
  podman image inspect --format '{{index .Labels "org.opencontainers.image.revision"}}' \
    "$manager_image" "$driver_image"
```

Once the two revisions match, recreate the app pod with `podman kube play --replace "$STRIX_ROOT/app.kube.yaml"`. If systemd manages the pods through Quadlet, restart their existing user services instead. Verify that `/healthz` at the configured console origin returns HTTP 204.

## Kubernetes

You need `kubectl`, permission to install the Strix admission webhook and RBAC, and a CNI that enforces `NetworkPolicy`. The approved Strix Halo node must advertise the GPU resource configured in the backend, `amd.com/gpu` in the example. Start with an explicit kubeconfig and check the context before applying resources.

```sh
kubectl config current-context
kubectl get nodes -o 'custom-columns=NODE:.metadata.name,AMD_GPU:.status.allocatable.amd\.com/gpu'
```

### Prepare the cluster resources

1. Render the manual TLS profile into a private working directory. The examples use `strix` for the app, `strix-system` for admission, and `strix-edge` for the trusted ingress and Bifrost peers. Create the namespaces that your configuration uses. Resolve the placeholders in the rendered YAML with your image digests, console origin, and claim names. [Deployment configuration](platform-drivers.md#kubernetes-deployment-and-acceptance)

   ```sh
   install_dir=$(mktemp -d)
   kubectl kustomize deploy/kubernetes > "$install_dir/strix.yaml"
   cp deploy/kubernetes/backend.example.json "$install_dir/backend.json"
   ```

2. Label the approved node with `strix-halo.node-restriction.kubernetes.io/installation=node-1` and use the same `workload.node_placement` in the backend and guard configuration. Provision separate PVCs for controller SQLite, the driver journal, model storage, and the offline source. Prepare a `journal` directory owned by UID 65532 with mode `0700`. Bind node-local model storage to the approved node. [Kubernetes backend example](../deploy/kubernetes/backend.example.json)
3. As the administrator, apply just `Service/strix-node-1` from the rendered file with `kubectl apply --server-side` first. Pick a free ClusterIP from the cluster's Service range and use it for the Service, the gateway target, and `workload.service_cluster_ip`. Copy the Service UID into `service_uid` and the existing model PVC UID into `existing_claim_uid`. Use the `default/kubernetes` Service ClusterIP for `api_host`. [Service example](../deploy/kubernetes/controller.example.yaml)
4. Install the configuration and credentials below. Put the approved model, runtime, and profile together in a plan. Use the same plan for the driver's `plans`, the import approval and the independent admission guard. Set `guard.json` to the reviewed `workload`, `import`, and `plans` values and set `manager_service_account` to `strix-kubernetes-driver`. Use a digest-pinned manager image for `import.image`. For an offline model, stage the approved files on the source claim under `<model-id>/<revision>/` with the exact filenames and hashes from the model manifest. [Model and runtime manifest formats](api.md) · [Admission and storage configuration](platform-drivers.md#kubernetes-deployment-and-acceptance)

| Namespace | Resource | Required keys |
| --- | --- | --- |
| `strix` | ConfigMaps `strix-controller-catalog`, `strix-kubernetes-driver-config`, `strix-import-approval` | `catalog.json`, `backend.json`, `approval.json` respectively |
| `strix` | Secret `strix-console-auth` | `operator`, `viewer` |
| `strix` | Secrets `strix-controller-auth`, `strix-driver-auth`, `strix-gateway-credential` | `token` in each, with a distinct value |
| `strix` | Secret `runtime-key` | `api-key` for provider and gateway requests |
| `strix-system` | ConfigMap `strix-admission-config` | `guard.json` |

Generate each credential independently with `openssl rand -hex 32`. For manual TLS, create serving Secrets `strix-controller-tls` and `strix-driver-tls` in `strix`, and `strix-admission-tls` in `strix-system`. Each takes `tls.crt` and `tls.key`. The certificates must cover `strix-controller.strix.svc`, `strix-kubernetes-driver.strix.svc`, and `strix-admission.strix-system.svc` respectively. Put the controller and driver CA chains at `ca.crt` in ConfigMaps `strix-controller-ca` and `strix-driver-ca`. Set the webhook's `caBundle` to the base64-encoded admission CA chain.

For automated certificate issuance, render `deploy/kubernetes-profiles/managed-tls` and follow its cert-manager and trust-manager setup. On an existing Istio sidecar mesh, render `deploy/kubernetes-profiles/istio` and apply its mTLS and authorization policies before starting the private listeners. The Kubernetes API server still connects to the admission webhook over HTTPS in both profiles. [Managed TLS](platform-drivers.md#managed-tls-on-kubernetes) · [Istio](platform-drivers.md#istio-transport-profile)

### Start and sign in

Apply the reviewed resources in stages. Start the admission Service and Deployment and wait for `kubectl -n strix-system rollout status deployment/strix-admission`. Install the fail-closed webhook with its CA bundle, then apply the driver RBAC and the NetworkPolicies. Test admission as the driver service account using dry-run requests. Confirm it accepts an approved template and denies an altered one before starting the app Deployments. [Admission and routing checks](platform-drivers.md#repeat-the-synthetic-cluster-check)

Route an HTTPS ingress or reverse proxy to `strix-console:8090` and set `STRIX_ORIGIN` to the exact external URL. Adjust the ingress peer selectors in the NetworkPolicies to match your trusted proxy. For a local-only test, set `STRIX_ORIGIN` to `http://127.0.0.1:8090` and add `STRIX_ALLOW_HTTP` with the string value `"1"` to the console container before applying it. Then run `kubectl -n strix port-forward svc/strix-console 8090:8090` and open the loopback URL.

```sh
kubectl -n strix get deploy,pods,svc,pvc
kubectl -n strix get secret strix-console-auth -o jsonpath='{.data.operator}' | base64 -d
printf '\n'
```

For a disposable cluster that exercises the full lifecycle without GPU hardware, use the synthetic kind procedure. For a real GPU and offline model fixture, follow the hardware reproduction. [Synthetic kind check](platform-drivers.md#repeat-the-synthetic-cluster-check) · [Kubernetes Halo hardware check](evidence/kubernetes-halo-2026-12-09.md#reproduce)

## Run and verify a model

1. In **Library**, import the pinned SmolLM2 model on Podman or the administrator-approved model on Kubernetes. Wait for verification to complete. In **Run a model**, save and activate the matching approved profile. On Podman use profile ID and alias `smollm-test`, the llama.cpp Vulkan runtime, and a context of 2048 tokens.
2. Query `/v1/models` and confirm the active profile's alias appears. On Podman, the gateway runs on host loopback. On Kubernetes, port-forward `svc/strix-gateway` in a separate terminal for a local check.

   ```sh
   # Podman
   curl -fsS http://127.0.0.1:18081/v1/models \
     -H "Authorization: Bearer $(cat "$HOME/strix-direct/secrets/provider")"
   ```

   ```sh
   # Kubernetes, first terminal
   kubectl -n strix port-forward svc/strix-gateway 18081:8081
   ```

   ```sh
   # Kubernetes, second terminal
   provider_key=$(kubectl -n strix get secret runtime-key -o jsonpath='{.data.api-key}' | base64 -d)
   curl -fsS http://127.0.0.1:18081/v1/models -H "Authorization: Bearer $provider_key"
   ```

3. Use **Drain and stop** in the console to retire inference and retain the verified model. On Podman, run `podman kube down "$STRIX_ROOT/proxy-http.kube.yaml"` and then `podman kube down "$STRIX_ROOT/app.kube.yaml"` before stopping the API process. On Kubernetes, stop the port-forward with Ctrl+C and retain the state, journal, and model claims for future use.

To run **Qwen4 35B A3B with Strata and MTP**, get the provider image and prepare the pinned offline pack. Open **Runtimes** to configure or load the plan and check approval. Follow the runtime guide to install its configuration on Podman or Kubernetes, then save the approved profile and import the model. [Prepare and configure Strata Qwen4](runtimes.md#prepare-strata-qwen4-for-the-split-deployment) · [Qwen4 hardware acceptance](evidence/strata-runtime-setup-2026-12-11.md)
