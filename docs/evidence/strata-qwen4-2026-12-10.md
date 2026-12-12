# Managed Qwen4 Strata verification on Strix Halo

The candidate used the working tree based on `324813693382ab5e6c5ef3947be6fbf1155299e5`, including the existing Kubernetes TLS profile changes. The Qwen4 profile used physical `gfx1151`, a 2,048-token context, a 36 GiB provider limit, and one inference slot. The approved artifact inventory contains 65,126,887,616 bytes, including the UD-Q8_K_XL trunk, a UD-Q6_K_XL PLE shard, the tokenizer and expert profile, and four MTP runtime files. [Artifact sizes and hashes](../../fixtures/strata-qwen4.model.json)

## Image provenance

The upstream `0.2.29-rocm-gfx1151` OCI image contains Control `0.1.77`. The candidate provider build packages Control `0.1.78` from upstream release `v0.2.29` and the Qwen4-specific HIP `0.1.76` engine from `v0.2.28`. The build verified both archive digests, engine geometry, and the packaged server's identity, bearer authentication, metrics and streaming using upstream's CPU mock engine. [Provider build inputs](../../scripts/stage-strata-qwen4-provider.sh) · [Strata 0.2.29 release](https://github.com/Niko1221/Strata/releases/tag/v0.2.29) · [Strata 0.2.28 release](https://github.com/Niko1221/Strata/releases/tag/v0.2.28)

| Candidate image | Local manifest digest |
| --- | --- |
| Manager | `sha256:f364311b7ac3090b8d96096432e4d27e9bfb85e1e6f190f76cfdb3253231d145` |
| Go Podman driver | `sha256:db7d71391a48f6e1bc7de2e1ef2943f801da5e81f187fd5f9bd9121761c80ac0` |
| Go Kubernetes driver | `sha256:1b1a718e552ee7815ee2f59f7d9e49143889db6798d4a60f613b1a8df8e83ab8` |
| Provider loaded into the test cluster | `sha256:2f62a12225a9bc322d22708de64d99c2a3c9c109d4f8ab81c2831357c187f16f` |
| Provider with the build-time mock probe | `sha256:a3f0fe975cf852c212fc5ad1321a0f5dddd13d9f516fe87e8c65e299aa20d230` |
| Exported provider OCI archive | `sha256:8d0be011c14662a45c9994eedfff39177a371ba14c54624d781be32722b613ac` |
| Go Podman driver with the dedicated credential mount | `sha256:91ff39a791aa03c77116aa8419da6da0cac81ca63446e75aeb81aa5a5aed14` |
| Provider supporting both approved credential mounts | `sha256:10144ca72c938ad19a6ef6c9e9434f3f821dffe50fe440a4d69ea257231d19a7` |
| Exported updated provider OCI archive | `sha256:a5180ae43d18f4f4f89f36935d526c30f7d7457dbd9c1ebc233647e6ebb78ab0` |

## Kubernetes result

The managed hardware run passed on rootless kind with Kubernetes 1.34.3 and AMD device plugin `1.31.0.12`. The API server admitted the approved import and verification Jobs, model claim, and inference Deployment. It denied changed placement and storage. The fresh 80 GiB model claim used `strix-halo-local` and first-consumer binding. The 65.1 GB import and independent verification completed through the Strix console API. The inference Pod requested `amd.com/gpu: 1`, enforced the 36 GiB limit, and used the Radeon 8060S (`gfx1151`). Containerd reported the provider digest `sha256:f3cf88ea6ea2c84857fa61b9aa856f20ea9a69ab936a935e0c8aa19fda499ebd` after image load.

Before and after restarting the console, the Strix gateway served exactly `qwen4-35b-a3b-ud-q8_k_xl`, streamed `42` and `[DONE]`, and reported 72 accepted MTP draft tokens out of 74 on the longer completion. The provider reported a loaded metric of 1 and retained Pod UID `3a11f2cf-32dd-47b2-aadc-9d1cd15dc764`. Stop removed the provider and worker resources, preserved the verified weights on the bound claim, and returned HTTP 503 from the gateway. The disposable cluster was deleted after the check. [Acceptance harness](../../scripts/check-strata-qwen4-halo.py)

## Podman confinement

With rootless Podman 6.1.3 and SELinux enforcing, the `podman play kube` stack imported and independently verified the same Qwen4 revision through Strix. During activation, the Go driver launched the packaged provider with a 36 GiB memory limit. The provider received the render device and KFD and identified `gfx1151`. HIP aborted during memory initialization under `container_t` before provider readiness, and Strix recorded `driver_operation_rejected`. The harness removed the provider and both disposable Pods. SETools confirmed that the loaded policy allows `container_t` to map KFD only when `container_use_devices` is on. The boolean was off, and the installed policy lacked `strix_rocm.process`.

The existing `strix_rocm.process` module compiled in an offline Fedora container. The policy test confirmed it permits KFD mapping, keeps ordinary `container_t` denied with the device boolean off, and retains MCS constraints. The driver can request this specific process type through the approved GPU configuration and checks the actual label before trusting the provider. [Policy source](../../host/0008-strix-rocm-device-policy.patch) · [Policy test](../../scripts/check-rocm-policy.py)

The previous-boot audit journal records the original `strata` process in `container_t` receiving an enforcing AVC denial for `{ map }` on `/dev/kfd`, a character device labeled `hsa_device_t`, at 00:19:46 UTC. The matching entries were saved in `target/qwen4-managed/podman-default-domain-avc.log`.

The confined acceptance command checks the requested process label in a disposable rootless container before staging. Before the host update, `crun` rejected the absent label and the harness stopped with an empty staging directory. [Acceptance harness](../../scripts/check-strata-qwen4-halo.py)

## Post-reboot Podman readiness

After the 02:32 UTC boot on 2026-12-10, the live SELinux policy contained `strix_rocm.process`. Rootless Podman 6.2.1 started the same digest-pinned provider image in that domain with SELinux enforcing. With `/dev/kfd` and `/dev/dri/renderD128` passed through, the HIP probe saw one GPU, allocated and filled device memory, synchronized, and read back all 1,024 expected bytes. The required images and all 15 Qwen4 inputs are present. The reboot cleared the SmolLM2 setup fixture from `/tmp`. It was restored at its pinned size and SHA-256 under `target/qwen4-managed/inputs/`. [Rootless Podman acceptance](#rootless-podman-acceptance)

The first managed run after reboot imported the bundle and created the inference container in `strix_rocm.process`. With Podman 6.2.1 and crun 1.31, the host's default read-only `/run/secrets` mount prevented the credential file from being mounted below it, so startup stopped before the provider ran. A disposable probe reproduced the error with a dummy file at `/run/secrets/ai-box-api-key` and successfully read the same file at `/run/strix-api-key` with the same SELinux label and read-only root filesystem. The updated Podman driver binds the Qwen4 credential read-only at `/run/strix-api-key` and selects that fixed path explicitly in the launcher. The Kubernetes launcher defaults to its original Secret mount. [Podman workload spec](../../driver/internal/podman/spec.go) · [Provider launcher](../../runtimes/strata/launchers/launch-qwen4.py)

## Confined Podman result

The full managed run passed on rootless Podman 6.2.1 with SELinux enforcing. Strix imported and verified Qwen4 revision `41ee4fb95c1a552ac7ad3df7a02ad49ea8fad45fe7ed136002603f671db834b9`. The provider ran on Radeon 8060S (`gfx1151`) with the 36 GiB limit and process label `system_u:system_r:strix_rocm.process:s0:c553,c961`. It reported loaded readiness and served exactly `qwen4-35b-a3b-ud-q8_k_xl`. The gateway streamed `42` and `[DONE]` and reported 72 accepted draft tokens out of 74 on the longer completion, both before and after the console restarted. The provider retained container ID `e7a131ada21923e07aac632fb3c74b06dac30e3c4c40e97c8414751f4a94d8fc` across the restart. Stop removed the provider, retained the verified model store, and returned HTTP 503 from the gateway. The disposable stack was removed. The run log is `target/qwen4-managed/podman-confined-acceptance.log`. [Rootless Podman acceptance](#rootless-podman-acceptance)

## Kubernetes retest with the updated provider

The updated provider passed the full managed run on a new Kubernetes 1.34.3 kind cluster with the AMD `1.31.0.12` plugin and the original Kubernetes Secret mount. Admission accepted the approved templates and denied altered placement. Strix imported and verified the same Qwen4 revision into a fresh 80 GiB model PVC with first-consumer binding. It activated the provider on `strix-qwen4-credential-fix-control-plane`, with `amd.com/gpu: 1` and a `36Gi` memory limit. Containerd reported `sha256:6f9197d66af0fa0d38341686aea9ead254d74a6462e3b6ee00c7e380c329df1e` for the imported updated provider.

The provider reported loaded readiness on `gfx1151` and retained Pod UID `669a996b-c3b9-4268-bae4-ce99540a0af7`. Before and after the console restart, the gateway served the exact approved alias, streamed `42` and `[DONE]`, and reported 72 of 74 accepted MTP draft tokens. Stop removed inference and worker resources, retained the verified model on the bound claim, and returned HTTP 503 at the gateway. The disposable cluster was deleted. The run log is `target/qwen4-managed/kube-credential-fix-acceptance.log`. [Kubernetes acceptance](#kubernetes-acceptance)

## Rerun the hardware checks

From the repository root, set `QWEN4_PREPARED` to the prepared artifact directory containing `models/models/qwen4-35b-a3b` and `models/packs/qwen4-35b-a3b-ud-q8_k_xl`. The fixture records the byte lengths and SHA-256 hashes Strix verifies during import. Create a fresh private working directory for each run and allow space for the staged and imported copies. [Pinned artifact inventory](../../fixtures/strata-qwen4.model.json)

### Rootless Podman acceptance

Use an enforcing host with a working `strix_rocm.process` label. Set `MANAGER_IMAGE`, `PODMAN_DRIVER_IMAGE`, and `QWEN4_PROVIDER_IMAGE` to the corresponding loaded image tags after verifying their digests above. Set `SMOLLM_GGUF` to the local SmolLM2 setup fixture. [Host setup and label check](../podman-poc.md#rocm-on-a-generic-linux-host)

```sh
mkdir -p target
python3 scripts/check-strata-qwen4-halo.py podman \
  --work "$(mktemp -d target/qwen4-podman.XXXXXXXX)" \
  --prepared "$QWEN4_PREPARED" --smollm "$SMOLLM_GGUF" \
  --manager "$MANAGER_IMAGE" --driver "$PODMAN_DRIVER_IMAGE" \
  --provider "$QWEN4_PROVIDER_IMAGE" --confined-rocm
```

### Kubernetes acceptance

Use a fresh single-node rootless kind cluster with one AMD GPU advertised by the device plugin. Set `KIND_CLUSTER` to its name and `KIND_KUBECONFIG` to its kubeconfig. Load the verified manager, Kubernetes driver, and Qwen4 provider images into the node and set their tags below. Delete the disposable cluster after recording the result. [Single-node hardware setup](kubernetes-halo-2026-12-09.md) · [Kubernetes deployment and acceptance](../platform-drivers.md#kubernetes-deployment-and-acceptance)

```sh
mkdir -p target
python3 scripts/check-strata-qwen4-halo.py kubernetes \
  --work "$(mktemp -d target/qwen4-kubernetes.XXXXXXXX)" \
  --prepared "$QWEN4_PREPARED" --cluster "$KIND_CLUSTER" \
  --kubeconfig "$KIND_KUBECONFIG" --manager "$MANAGER_IMAGE" \
  --driver "$KUBERNETES_DRIVER_IMAGE" --provider "$QWEN4_PROVIDER_IMAGE"
```

## Software checks

Rust formatting, Clippy, and the offline all-target suite passed with 77 tests passed and four opt-in tests ignored. Go tests and vet, the Rust-to-Go TLS contract check, console smoke, legacy Strata launcher and host adapter fixtures, offline staging, the synthetic Podman and Bifrost split regression, and the Qwen4 OCI package and mock probe passed. Go tests and vet and the packaged provider probe passed again after the credential mount change. The GitHub workflow now builds and tests the new provider alongside the manager and drivers. [Image workflow](../../.github/workflows/build-image.yml)
