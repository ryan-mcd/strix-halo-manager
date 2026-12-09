# Kubernetes qualification on physical Strix Halo, 2026-12-09

The split deployment ran on a disposable single-node kind 0.31.0 cluster with Kubernetes 1.34.3, kindnet, containerd 2.2.0 and rootless Podman 6.1.3. The node used the physical Radeon 8060S at PCI address `0000:c2:00.0` (gfx1151, PCI ID `1002:1586`). Its nested node container received the host render and KFD devices. The AMD 1.31.0.12 device plugin discovered the device and registered one allocatable `amd.com/gpu`. An unprivileged allocation probe on the same cluster setup listed `Vulkan0: AMD Radeon 8060S Graphics (RADV STRIX_HALO)`. [AMD device plugin release](https://github.com/ROCm/k8s-device-plugin/releases/tag/v1.31.0.12)

The test used an administrator-prepared empty local PV and the `strix-halo-local` storage class with `WaitForFirstConsumer`. The Go driver created the model PVC. The independent webhook accepted the approved claim and rejected a changed storage class and changed Pod placement. On Kubernetes 1.34.3 the API adds the standard PVC protection finalizer and the initial `Pending` phase before validation. A separate writable local-volume probe showed that applying `fsGroup` added group-write permission and left the directory at mode 2770. The import and verification templates now preserve the model directory's private mode by leaving volume ownership to the storage administrator. [Kubernetes local volume behavior](https://github.com/kubernetes/kubernetes/blob/v1.34.3/pkg/volume/local/local.go)

## Results

The manager and driver were built from the `main` working tree based on `bb9af0d989e4fa0528fdfa43edc9b3d5210bff3a`.

| Image | Tested digest |
| --- | --- |
| Manager OCI manifest | `sha256:0bcf194987cf7c874746c96462528c696ea8d9b37f8c0c5355a116a2f0fc69ec` |
| Go Kubernetes driver OCI manifest | `sha256:591d3ad9d77b3e072c107cda255d462efa7224c8043325af67c217cf325355` |
| Vulkan runtime registry manifest | `sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20` |
| Vulkan runtime manifest after import into containerd | `sha256:7882185ad5b5995e483a43486dc3cbc9f7cbc231fae0f6ee501871d28b0e4f30` |

The test recorded `WaitForFirstConsumer` on claim `66c5fa22-9218-4b35-b678-857565b7112a`. It bound the pre-created `strix-halo-models` local PV for the first worker, and all six import and verification Pods and both inference Pods were scheduled on `strix-8-halo-control-plane`. The model directory retained mode 2700 and UID/GID 65532 after Stop.

| Served alias | Context | GGUF bytes | GGUF SHA-256 | Nonempty stream chunks | AMDGPU compute increase |
| --- | ---: | ---: | --- | ---: | ---: |
| `smollm-test` | 2,048 | 105,454,432 | `2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d` | 1,200 | 2,006,475,018 ns |
| `qwen25-3b-q8` | 16,384 | 3,285,476,512 | `12491ec9f03aab7f0b96cdb7742695e6583d17ee129de48332d04b9cf6acd960` | 28 | 469,753,507 ns |

[SmolLM2 publisher revision](https://huggingface.co/bartowski/SmolLM2-135M-Instruct-GGUF/tree/09816acd5d99df7be770d85ea30822623dab342c) · [Qwen2.5 3B publisher revision](https://huggingface.co/bartowski/Qwen2.5-3B-Instruct-GGUF/blob/f302c64a2269a69fb27b2f9473b362f5bb8e78d8/Qwen2.5-3B-Instruct-Q8_0.gguf)

The SmolLM2 stream reached `[DONE]` 2.173 seconds after the API server acknowledged deletion of the console Pod. The replacement console became ready and the inference Pod retained UID `b6a41392-e63b-442a-a0bf-d5836fa38428`. Switching to Qwen2.5 3B produced UID `38ae7afb-898e-4373-a13d-0751f5de1c3b` and a complete Bifrost stream. Both provider processes mapped the ggml Vulkan backend and Mesa Radeon Vulkan driver. Their Linux AMDGPU compute counters increased on PCI device `0000:c2:00.0` during the respective streams. Stop removed inference and worker resources, preserved the bound model claim, and the gateway returned HTTP 503.

This run covers llama.cpp Vulkan and a static node-local PV in a disposable single-node cluster. Dynamic volume provisioners, multi-node placement, deployment-specific network isolation, and other inference backends remain separate qualification work.

## Reproduce

Start a new single-node kind cluster using the [rootless Podman procedure](https://kind.sigs.k8s.io/docs/user/rootless/). The qualification used this kind node configuration and the node image `docker.io/kindest/node:v1.34.3@sha256:08497ee19eace7b4b5348db5c6a1591d7752b164530a36f855cb0f2bdcbadd48`.

```yaml
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
  - role: control-plane
    extraMounts:
      - hostPath: /dev/dri
        containerPath: /dev/dri
      - hostPath: /dev/kfd
        containerPath: /dev/kfd
```

Load the AMD plugin image `docker.io/rocm/k8s-device-plugin:1.31.0.12` (local manifest `sha256:6437c74f6566e5d11c20c42369fca7194315943aea91f7bd6c98de1b19caf117`) and apply the release's DaemonSet. The tested DaemonSet set `imagePullPolicy: Never`, disabled service-account token mounting, used a read-only `/sys` mount, kept the kubelet device-plugin socket writable, dropped all capabilities and set both `privileged` and `allowPrivilegeEscalation` to false. Wait for the node to report one allocatable `amd.com/gpu`. [Release DaemonSet](https://raw.githubusercontent.com/ROCm/k8s-device-plugin/v1.31.0.12/k8s-ds-amdgpu-dp.yaml)

Build the two Strix images from this checkout. Load them and the pinned Vulkan runtime into the test cluster. Point `smollm` and `qwen3b` at the two approved offline GGUFs listed in the results. The runner uses the installed ai-box Bifrost helper and a temporary loopback listener that forwards through the gateway Service. It starts with unused `strix`, `strix-system` and `strix-edge` namespaces in the disposable cluster.

```sh
podman build --target console -t localhost/strix-console:checkpoint-8 .
podman build --target kubernetes-driver -t localhost/strix-kubernetes-driver:checkpoint-8 .
provider=docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20
podman pull "$provider"
podman tag "$provider" localhost/strix-vulkan:checkpoint-8
podman save --multi-image-archive -o "$work/images.tar" \
  localhost/strix-console:checkpoint-8 localhost/strix-kubernetes-driver:checkpoint-8 \
  localhost/strix-vulkan:checkpoint-8
KIND_EXPERIMENTAL_PROVIDER=podman kind load image-archive --name "$cluster" "$work/images.tar"
mkdir -m 0700 "$work/evidence"
python3 scripts/check-kubernetes-halo.py \
  --cluster "$cluster" --kubeconfig "$kubeconfig" --work "$work/evidence" \
  --manager localhost/strix-console:checkpoint-8 --driver localhost/strix-kubernetes-driver:checkpoint-8 \
  --provider localhost/strix-vulkan:checkpoint-8 --smollm "$smollm" --qwen3b "$qwen3b"
```
