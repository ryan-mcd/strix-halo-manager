# Platform drivers

The Podman deployment selects the Go driver over authenticated loopback gRPC. The controller holds SQLite and gateway control. The driver holds the dedicated rootless socket and read-only approval configuration, and is the only writer of the platform journal. The controller has no direct Podman backend selection. [Podman deployment](podman-poc.md)

Checkpoint 6A adds the v1 Protobuf service and an opt-in controller backend that reads a synthetic installation from a Go fixture. The controller samples it through the existing engine monitor, and the private controller status response uses the existing fields. The fixture binds to loopback, serves gRPC over TLS, and exposes a read-only observation. The driver bearer credential is distinct from the console-to-controller credential. [Service definition](../src/driver/driver.proto)

## Ownership at the 6A review point

| Operation | Current owner | Owner after cutover |
| --- | --- | --- |
| Browser authentication, sessions and management routes | Rust console | Rust console |
| SQLite, durable job IDs, desired and last-known-good profiles, switch ordering and rollback | Rust controller engine | Rust controller engine |
| Podman plan approval, inventory, verified readiness, create/start, stop/remove and the ownership journal | Rust Podman backend in the controller, with the rootless socket | Go Podman driver, with the rootless socket and independent approval config |
| Podman capacity before drain and available headroom after unload | Rust Podman backend, called at the controller's preflight and load steps | Rust controller at those same points, using trusted observations and the approved plan |
| Offline and pinned Hub GGUF import, verification and cancellation | Rust Podman backend and artifact importer. When enabled, the backend pins and approves an operator's chosen Hub file and records it in the journal. | Go Podman driver for platform operations and independent approval. Keep the existing operator approval policy for Hub selections. |
| Kubernetes Deployment lifecycle, Service and PVC provisioning, ownership and journal reconciliation | Rust Kubernetes backend in the controller. The pre-split Kubernetes example mounts the explicit namespace credential in the manager container. | Go Kubernetes driver, with the namespace credential and independent approval config |
| Kubernetes import and verification Jobs | Rust Kubernetes backend submits, observes and cancels Jobs. Rust workers verify and publish artifacts. | Go Kubernetes driver owns Job operations. The worker artifact checks and independent admission boundary still apply. |
| Drain, resume, readiness gating and fixed benchmarks | Rust platform backends call gateway control. The Rust gateway forwards streams and counts in-flight requests. | Rust controller calls gateway control. The gateway and Bifrost continue serving the inference path. |

At the 6A review point both platform examples still selected their Rust backends. [Podman wiring](../deploy/podman/app.kube.yaml) · [Kubernetes example](../deploy/kubernetes/console.example.yaml) · [Controller startup](../src/controller.rs)

## Wire behavior

`Observe` is a read with a gRPC deadline. Its response identifies the installation, any verified workload and its approved profile, host capacity and headroom when available, and a reason code for failure or uncertainty. The controller verifies that the observed installation matches the requested one.

Profile operations refer to the ID and SHA-256 of the exact approved plan, encoded as canonical JSON. Artifact operations use immutable model ID and revision. The driver resolves these references against its own approval configuration. Each job step carries a stable operation ID and a deadline. A retry keeps the same operation ID and target. Stop includes the expected workload identity, and cancellation names the import operation being cancelled. The outcome distinguishes rejection, cancellation, in-progress work and uncertainty. After a lost reply, reconcile using observation or retry the same operation ID. [Approved plan type](../src/orchestration.rs) · [RFC 8785](https://www.rfc-editor.org/rfc/rfc8785)

## Run the contract check

Use the pinned Rust toolchain and Go 1.26.11. The cross-language check uses fresh temporary state, two distinct bearer credentials and the checked-in test TLS material.

```sh
cargo build --locked --bin strix-manager
(cd driver && go test -mod=readonly ./... &&
  go build -mod=readonly -o ../target/strix-driver-fixture ./cmd/driver-fixture)
python3 scripts/check-driver-contract.py target/debug/strix-manager target/strix-driver-fixture
```

The test exercises the standalone controller with `STRIX_BACKEND=driver-fixture`, `STRIX_DRIVER_URL`, `STRIX_DRIVER_CA_FILE`, `STRIX_DRIVER_TOKEN_FILE`, and `STRIX_DRIVER_INSTALLATION`. Use a disposable state directory with this backend. The Go tests check missing, incorrect and duplicate bearer credentials and verify that activation is unimplemented. To regenerate the checked-in Go bindings, use Protobuf compiler 36.2, `protoc-gen-go` 1.36.12 and `protoc-gen-go-grpc` 1.6.2 on `PATH`, then run `scripts/generate-driver-go.sh`. Cargo generates the Rust client from the same schema with locked dependencies. [CI workflow](../.github/workflows/validate.yml)

## Rootless Podman lifecycle check

Checkpoint 6B adds `podman-driver`, a standalone Go gRPC server for rootless Libpod. It reads the administrator-owned Podman backend config and resolves each profile fingerprint against its approved plans. It verifies the installed image and imported artifacts, derives the runtime command and mounts, and probes the running provider for the approved alias. The 6B check exercises the lifecycle service directly using artifacts staged by the fixture. [Backend configuration example](../deploy/podman-direct.example.json)

Call `CheckProfile` while the previous workload is still serving. It compares the estimate against host `MemTotal` so an impossible target can be rejected before drain. Once the caller has drained and stopped the old workload, `Activate` checks fresh `MemAvailable` before create and again before start. The estimate includes weights, KV cache or an approved memory budget, runtime overhead and host reserve. The Go checks guard the platform requests while the Rust controller retains switch and drain ordering. [Memory admission implementation](../driver/internal/podman/memory.go)

The driver uses the existing private journal directory and `backend.lock`. Its own records bind an operation ID and approved plan digest to a random creation marker and the full Libpod container ID. A retry can recover a matching, inspected workload or return its completed receipt. An ambiguous create without a verified candidate fences further launches. Stop requires the recorded workload identity and verifies that the full container ID disappeared after a non-forced remove. Before handing an existing installation over to the Go driver, use its Rust backend to stop and reconcile any outstanding workload. [Ownership journal](../driver/internal/podman/journal.go)

Run the disposable test with the pinned Go toolchain and cached `localhost/strix-builder:musl-fixed` image available.

```sh
bash scripts/check-go-podman-driver.sh
```

The fixture uses a private rootless store and a synthetic provider image. It drops actual Libpod replies and reopens the Go driver on the same journal, tests both memory checks with fixed host samples, rejects identity mismatches and confirms cleanup. Hardware inference remains a separate checkpoint. [Lifecycle fixture](../driver/internal/podman/lifecycle_test.go)

## Podman console cutover

The controller derives a stable operation ID from a SQLite-backed namespace, the job ID and the step. Activation and rollback use different steps. The controller calculates the memory requirement using the approved plan and the driver's reserve and overhead settings. It checks capacity before drain and headroom after unload against the driver's host readings. The driver rechecks at the platform boundary. The controller keeps gateway admission closed while unloading and loading, and reopens it only after verifying the full approved plan and a ready provider. A transient driver outage keeps an interrupted switch pending. After restart, the controller reuses the step ID to finish a recorded create or stop. When the driver is absent it reports `driver_unavailable` and suspends admission.

The driver independently resolves artifact IDs, revisions and manifest hashes before import, verification or cancellation. It uses the existing artifact worker inside its own image to stage offline files or download pinned public Hub files. Publication is atomic and keeps the existing `artifact_store/models/MODEL_ID/REVISION` layout. Late cancellation preserves published data. Operator GGUF discovery and approval are enabled only by administrator configuration. The controller provides the repository, immutable commit and selected file. The driver picks the approved runtime and stores the resulting plan in the private journal.

The shipped Podman example starts four app containers with inference stopped, and five when a runtime is active. The counts exclude nginx and Bifrost. Build both OCI targets from the same revision and use the split fixture to verify socket and device ownership, browser API import and lifecycle, gateway drain and restart recovery. [Setup and acceptance commands](podman-poc.md#repeat-the-split-acceptance-check)

## Kubernetes driver before deployment cutover

Checkpoint 7A adds `kubernetes-driver`, a client-go implementation of the v1 platform contract. It uses one administrator-approved namespace, a pinned API address and CA, and a separate API token read from the configured file on each request. The driver selects a profile or model by its immutable reference and fingerprint. Its local Rust renderer reads only the administrator input on standard input and reuses the Deployment, Job and storage template definitions from the existing backend. The independently configured Rust webhook still decides whether Kubernetes writes are allowed.

The driver verifies the pinned Service and existing PVC identities. It provisions an approved PVC on the first worker operation when provisioning is configured. Before activation it verifies the artifacts with an approved Job, waits for that Job and its Pods to retire, and checks that the model claim is idle. It reports readiness after tracing the Service and EndpointSlice through the Pod and ReplicaSet to the recorded Deployment UID and verifying that the provider serves the requested alias. The provider counters use the same parsing as the Podman driver. Kubernetes scheduling uses the approved Pod resource request.

Model deletion uses an admission-approved Job on the idle model PVC. It removes the approved revision directory and its files, and the Job retires before Strix records success. Deploy the updated controller, Kubernetes driver, admission webhook, and artifact worker images together so they agree on the deletion template.

The driver writes create and delete intent to its private journal. After a lost response, a retry with the same operation ID can recover the resource by verifying its exact template, ownership marker and UID. An unresolved create with an absent resource remains fenced. Deletes use the observed UID and resource version with foreground propagation, and a subsequent poll verifies removal and the absence of dependent workloads. The controller polls `InProgress` with the same operation ID and preserve the existing gateway drain and rollback order. The journal refuses existing Rust Kubernetes ownership records until the previous installation is reconciled.

Run the TLS API fixture and the separate admission webhook locally with the pinned Rust and Go toolchains.

```sh
cargo build --locked --bin strix-kube-templates --bin strix-admission
root=$PWD
(cd driver && STRIX_KUBE_TEMPLATE_BIN="$root/target/debug/strix-kube-templates" \
  STRIX_KUBE_ADMISSION_BIN="$root/target/debug/strix-admission" \
  go test -mod=readonly -count=1 -v ./internal/kubernetes)
podman build --target kubernetes-driver -t localhost/strix-kubernetes-driver:test .
```

The fixture uses the real client-go transport and v1 TLS RPCs against a local simulated Kubernetes API. It covers import, verification, activation, a replacement switch, stop, lost create and delete replies, cancellation, and refusal to adopt replaced resources. It also checks approved writes and a denied Pod modification through the separately launched TLS webhook. [Pinned client-go version](https://github.com/kubernetes/client-go/releases/tag/v0.36.7)

## Kubernetes deployment and acceptance

The [Kubernetes examples](../deploy/kubernetes/) select the Go driver when the standalone Rust controller uses `STRIX_BACKEND=kubernetes-experimental`. The controller and gateway share a Pod so drain, resume and benchmarks stay on loopback. The console is a separate Pod that calls the controller over authenticated TLS. The driver listens on its private Pod IP and accepts only authenticated TLS gRPC. The console Service routes only to the browser API, and Bifrost uses the gateway Service on port 8081.

Only the driver account has the workload Role. Only the Go container mounts its short-lived projected token and API CA, the administrator's backend configuration, and its journal claim. The example mounts `backend.json` as a read-only file and reads it at startup. Roll the driver after changing that ConfigMap. SQLite lives on a separate controller claim. The webhook in `strix-system` reads its own guard configuration. Set `manager_service_account` in `guard.json` to `strix-kubernetes-driver`, matching the webhook's identity condition and the RoleBinding. Give the guard independently administered copies of the `workload`, `import` and `plans` values.

Set `workload.node_placement` to the value of the administrator-managed label `strix-halo.node-restriction.kubernetes.io/installation` on the approved node. Use the same value in the driver and guard configurations. The renderer uses this node selector in the import Job, verification Job and inference Deployment, and admission rejects a changed selector. If the approved model claim is node-local, its volume topology or binding mode must select the same node.

To replace the retired direct example, first stop the workload with the previous version and reconcile any outstanding Job, runtime ConfigMap or ownership intent. Stop the old manager Deployment and remove its RoleBinding before enabling the new identity. Preserve the controller state PVC after checking for pending switch intent. Prepare a separate driver claim with an owner-only `journal` directory (UID 65532, mode 0700) and pin the administrator-created inference Service and existing model-claim UIDs in the driver configuration. The driver starts with an empty Go journal after the previous version has retired its resources. Reapply the Role, identity condition and NetworkPolicies as a coordinated change.

Provide distinct TLS certificates and CA bundles for the controller, driver and admission Service DNS names. The controller and driver each use a distinct bearer token. Use the Secret and ConfigMap names and keys in the rendered examples and keep the gateway control and provider keys separate. The policies assume the console ingress and Bifrost Pods are in `strix-edge` with the labels in the examples. Adjust those selectors for the deployment, and verify the CNI's enforcement of Service destinations, DNS and direct provider access.

### Managed TLS on Kubernetes

`kubectl kustomize deploy/kubernetes-profiles/managed-tls` renders the split deployment with cert-manager `Certificate` resources and trust-manager `Bundle` resources. Replace `REPLACE_WITH_STRIX_ISSUER` with an existing private cert-manager `ClusterIssuer` that signs the three Service DNS names and supplies `ca.crt` in the webhook TLS Secret. In trust-manager's configured trust namespace, provide a ConfigMap named `strix-issuer-trust` with the issuer's public CA chain at `ca.crt`. The Bundles publish the two client trust ConfigMaps into `strix`. cainjector populates the webhook configuration's `caBundle` from the admission Certificate. [Certificate resources](https://cert-manager.io/docs/usage/certificate/) · [Trust bundles](https://cert-manager.io/docs/trust/trust-manager/) · [Webhook CA injection](https://cert-manager.io/docs/concepts/ca-injector/)

Review the rendered manifests and resolve the existing deployment placeholders. Create the namespaces and apply the `Certificate` and `Bundle` objects before starting the Deployments. Wait for the certificates to be ready and the client ConfigMaps to exist. Confirm the admission Service is ready and cainjector has populated `caBundle` before enabling the driver. On an existing installation, remove `immutable: true` by replacing any manually provisioned client CA ConfigMap in a coordinated rollout before giving its name to trust-manager.

The controller, Kubernetes driver and webhook load renewed certificate and key pairs for new TLS connections after their mounted Secret changes. Normal leaf renewal under the same issuer needs no rollout. For a CA change, first publish overlapping client trust and restart the console and controller to load it, then transition the serving certificates and webhook trust together. Retire the old CA after checking both API calls and admission. The manual deployment continues to accept administrator-provisioned Secrets and ConfigMaps.

### Istio transport profile

`kubectl kustomize deploy/kubernetes-profiles/istio` renders the split deployment for an existing Istio sidecar mesh. It uses HTTP on port 8091 and plaintext HTTP/2 gRPC on port 8092 inside the Pods. The overlay requires mesh mTLS on those destination ports and permits only the console and controller service accounts on their respective links. Both applications still validate their distinct bearer credentials. The examples assume IPv4 Pod IPs and an Istio control plane in `istio-system`. For a revisioned mesh, select the intended Istio revision on the three Pod templates. Keep injection scoped to those Pods so the independently validated provider, import and verification templates keep their approved shape. [Istio mTLS](https://istio.io/latest/docs/tasks/security/authentication/mtls-migration/) · [Protocol selection](https://istio.io/latest/docs/ops/configuration/traffic-management/protocol-selection/)

Apply the mesh policies before starting the plaintext listeners. Confirm each of the three Pods has an active sidecar and test that wrong mesh identities and non-mesh clients cannot reach the private HTTP and gRPC APIs. The proxies use Istio-audience tokens for workload identity. The driver alone receives the credential for Kubernetes workload operations. This profile uses cert-manager and cainjector for the admission Certificate. The webhook stays on independently trusted HTTPS and fails closed. The NetworkPolicies scope HTTP console ingress and Bifrost access to the gateway.

### Repeat the synthetic cluster check

Use a fresh disposable single-node kind cluster under rootless Podman and an explicit kubeconfig. The fixture requires `kubectl`, Podman, OpenSSL and PyYAML. It installs example manifests, creates local test volumes, labels the node, and advertises a synthetic extended resource on that node. Set `work` to a private directory and `cluster` and `kubeconfig` to the test cluster name and its kubeconfig path. Build the manager and Kubernetes driver from the same working tree. [Rootless kind setup](https://kind.sigs.k8s.io/docs/user/rootless/)

```sh
podman build --target console -t localhost/strix-console:7b .
podman build --target kubernetes-driver -t localhost/strix-kubernetes-driver:7b .
podman build --target builder -t localhost/strix-builder:musl-fixed .
mkdir -p "$work/provider"
cp fixtures/podman-provider.rs "$work/provider/fixture.rs"
podman run --rm --network none -v "$work/provider:/source:Z" -w /source \
  localhost/strix-builder:musl-fixed rustc --edition 2024 --target x86_64-unknown-linux-musl \
  -O fixture.rs -o fixture
printf 'FROM scratch\nCOPY fixture /usr/bin/llama-server\n' >"$work/provider/Containerfile"
podman build --network none -t localhost/strix-provider:7b "$work/provider"

probe=docker.io/curlimages/curl:8.18.0
podman pull "$probe"
podman save --multi-image-archive -o "$work/images.tar" \
  localhost/strix-console:7b localhost/strix-kubernetes-driver:7b localhost/strix-provider:7b "$probe"
KIND_EXPERIMENTAL_PROVIDER=podman kind load image-archive --name "$cluster" "$work/images.tar"
python3 scripts/check-kubernetes-split.py --cluster "$cluster" --kubeconfig "$kubeconfig" \
  --manager localhost/strix-console:7b --driver localhost/strix-kubernetes-driver:7b \
  --provider localhost/strix-provider:7b --probe "$probe"
```

The check inspects running container mounts, verifies RBAC and webhook denials on the API server, exercises the permitted and denied routes from test Pods, and runs the browser lifecycle with the synthetic provider. The [physical Halo qualification](evidence/kubernetes-halo-2026-12-09.md) separately covers an AMD device-plugin allocation, a fresh PVC bound to a static local volume, and Vulkan streaming across console replacement and a model switch.

For the managed profile, install cert-manager and trust-manager in the disposable cluster first and add `--tls-profile managed-tls` to the command. For the mesh profile, install cert-manager and Istio first and use `--tls-profile istio`. Both checks use `cmctl` to request renewal from a disposable issuer. The managed profile checks live renewal on all three TLS endpoints. The mesh profile exercises the normal lifecycle and checks that the mesh rejects unauthorized callers on both private ports. Both verify that the API server still admits approved templates after renewal.
