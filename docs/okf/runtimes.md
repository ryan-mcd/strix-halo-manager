---
type: Reference
title: Inference runtimes
description: Which artifact formats the adapters use and which model and platform combinations have hardware evidence.
tags: [runtime, llama-cpp, vllm, strata, gfx1151]
generated: {by: codex/gpt-6, at: "2026-12-10T11:53:10Z"}
sources:
  - id: runtime-contract
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/runtimes.md
    title: Legacy uCore runtime artifact and launcher contract
  - id: qwen4-run
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/evidence/strata-qwen4-2026-12-10.md
    title: Managed Qwen4 Strata hardware evidence
  - id: vulkan-run
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/evidence/kubernetes-halo-2026-12-09.md
    title: Vulkan hardware verification on Kubernetes
  - id: podman-images
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/podman-poc.md#one-time-setup
    title: Podman image and runtime setup
  - id: vllm-diagnostic
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/vllm-remediation.md
    title: vLLM hardware diagnostic and scan limits
---

# Model and runtime pairing

| Runtime | Artifact and evidence |
| --- | --- |
| llama.cpp Vulkan | Single-file or split GGUF. The Podman setup pins a kyuz0 toolbox image that contains the inference server. Kubernetes hardware evidence covers SmolLM2 135M and Qwen2.5 3B at the recorded revisions.[^podman-images][^vulkan-run] |
| vLLM ROCm | An exact approved safetensors snapshot. The recorded gfx1151 inference diagnostics cover the legacy console and broker chain with a fixture service manager and SELinux container labeling disabled. Treat those results as diagnostic evidence for that setup.[^runtime-contract][^vllm-diagnostic] |
| Strata Flash Next | The legacy uCore example uses a prepared Qwen3.8 Flash Next pack and a fixed engine layout. Use that pack's exact manifest and match it to the pinned image.[^runtime-contract] |
| Strata Qwen4 | A separate provider image uses the prepared Qwen4 35B A3B pack and its MTP files. Hardware evidence applies to that exact pairing and the approved profile in the run record.[^qwen4-run] |

Each runtime has its own digest-pinned image and fixed launcher contract. To change images, review the adapter's executable path, supported flags, and artifact layout, then approve the new image and profile. The [Hub import flow](model-import.md) can prepare a public GGUF for the configured llama.cpp runtime. The Strata paths use their prepared packs.[^runtime-contract][^podman-images][^qwen4-run]

# Strata Qwen4 acceptance

On 2026-12-10, the Qwen4 35B A3B Strata pack with the UD-Q8_K_XL trunk and UD-Q6_K_XL PLE shard passed managed runs on physical `gfx1151`, through rootless Podman with SELinux enforcing and on a disposable single-node Kubernetes cluster. The profile used a 2,048-token context, a 36 GiB provider limit, and one inference slot. Both runs verified `qwen4-35b-a3b-ud-q8_k_xl` through import, activation, console restart, and Stop. The longer completions accepted 72 of 74 MTP draft tokens before and after the restart.[^qwen4-run]

On Podman, the verified fix combines the `strix_rocm.process` domain for KFD memory mapping with a read-only key at `/run/strix-api-key`. The Kubernetes retest used the same updated provider with its original Secret mount. Use the run record for the exact driver and provider digests and reproduction commands. Keep this Qwen4 result tied to its tested pack when evaluating other models, including dense Qwen3.8 27B.[^qwen4-run]

[^runtime-contract]: [Legacy uCore runtime artifact and launcher contract](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/runtimes.md)
[^qwen4-run]: [Managed Qwen4 Strata hardware evidence](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/evidence/strata-qwen4-2026-12-10.md)
[^vulkan-run]: [Vulkan hardware verification on Kubernetes](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/evidence/kubernetes-halo-2026-12-09.md)
[^podman-images]: [Podman image and runtime setup](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/podman-poc.md#one-time-setup)
[^vllm-diagnostic]: [vLLM hardware diagnostic and scan limits](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/vllm-remediation.md)
