# Framework Desktop runtime defaults

Use these starting profiles for interactive inference on a 128 GB Framework Desktop with the Ryzen AI Max+ 395 and Radeon 8060S (`gfx1151`). Start from the reviewed context and memory settings for the model. The preset adds runtime tuning values only where the base plan leaves them open. [Preset values](../../deploy/framework-desktop-tuning.json) · [Installation and browser controls](../runtimes.md#framework-desktop-defaults)

| Runtime and scope | Starting values | Rationale |
| --- | --- | --- |
| llama.cpp Vulkan RADV, approved GGUF | 1 slot, 512-token batch and microbatch, automatic Flash Attention, FP16 K/V | A single slot suits interactive use. The moderate batch limits prompt work per iteration, and FP16 is a good fit for first-turn prompt ingestion when the cache fits. [Strix Halo guide benchmarks](https://github.com/hogeheer499-commits/strix-halo-guide/blob/main/BENCHMARKS.md#filled-kv-decode) |
| vLLM ROCm, pinned SmolLM2 135M BF16 example | 2,048 batched tokens, chunked prefill, prefix caching. The base example supplies 1 slot, 4,096 context, 24 GiB runtime budget and 12% GPU memory. | Chunked prefill lets the scheduler process prompts longer than a single iteration. Prefix caching helps requests with repeated prefixes. Let vLLM choose precision and attention for this small model. [vLLM optimization guide](https://docs.vllm.ai/en/latest/configuration/optimization/) |
| Strata Qwen4 35B A3B UD-Q8_K_XL | 256-token prefill chunks, 1,024 expert cache slots, 12 GiB GPU reserve, INT8 KV, direct PLE reads, 16 GiB system headroom, and 3 draft tokens with the verified draft pack | These are the packaged Qwen4 launcher's starting values for hybrid GPU and system-memory inference. MTP remains an explicit profile choice when both settings are published. [Qwen4 launcher](../../runtimes/strata/launchers/launch-qwen4.py) · [Qwen4 hardware evidence](strata-qwen4-2026-12-10.md) |
| Strata Inkling-2 Mini UD-Q8_K_XL | 1 slot, FP16 KV, automatic KV offload | One slot leaves memory headroom for interactive use. Let the Inkling engine choose offload for the available memory. [Inkling launcher](../../runtimes/strata/launchers/launch-inkling.py) · [Inkling hardware evidence](inkling-strata-web-2026-12-11.md) |

## Runtime image inspection

The pinned kyuz0 vLLM toolbox at `sha256:f8a7433d662b37b200ca19996d4013288071341ad514e66de69ea4871cfa3966` includes `/opt/models.py`, `/opt/max_context_results.json`, and `/opt/start-vllm`. The launcher searches the successful rows by model, tensor parallelism, and concurrent sequence count. It starts with one concurrent sequence and caps its verified GPU-memory starting point at 90% because 95% can fail on shared-memory systems. Model policy selects different attention backends and compilation settings. The Qwen3.6 35B A3B entry selects AITER Unified Attention, while DeepSeek V4 uses a model-specific attention path. The image has no SmolLM2 entry. Strix retains the approved SmolLM2 GPU percentage and avoids inheriting attention settings from a different model. [Kyuz0 vLLM toolboxes](https://github.com/kyuz0/amd-strix-halo-vllm-toolboxes)

The kyuz0 RADV toolboxes inspected were the pinned example `sha256:c977bf628297ffd600d61c86caf0916dc977be7db5fe8d3b167b50a3d9e559e4` and the test image `sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20`. Both provide `llama-server` and a GGUF memory estimator. No separate model preset file was present in the installed launcher and configuration directories examined. The starting profile draws on that image's supported flags and the guide's measurements. For example, on the guide's 32K Qwen3.6 35B A3B test, FP16 ingested about 1,217 prompt tokens per second and generated 51 tokens per second. Q8 KV ingested about 1,023 and generated about 55 tokens per second. FP16 completed the whole request in 29.50 seconds versus 34.46 seconds for Q8. The guide also found workload-dependent differences between HIP and RADV. [Kyuz0 llama.cpp toolboxes](https://github.com/kyuz0/amd-strix-halo-toolboxes) · [Strix Halo guide benchmarks](https://github.com/hogeheer499-commits/strix-halo-guide/blob/main/BENCHMARKS.md)

## Browser verification on the Framework Desktop

Chromium drove **Library → Verify and import** and **Runtimes → Customize** on separate test installations. After **Restore defaults**, **Apply and restart** started the profile. Changing context from 2,048 to 4,096 through the same control selected the second approved configuration. **Restart runtime** then started a new workload with the same 4,096-token context. The observer confirmed the effective runtime flags, new workload identity, and a successful gateway completion at each step.

- Rootless Podman used three distinct llama.cpp container IDs. Inkling also served a completion with one slot, FP16 KV, and automatic offload. The Inkling provider digest was `sha256:c656a79c22ccd387a784958f9087a9e8b6778fc9989aa2cf1105f4e7b947fa52`.
- The first Podman vLLM launch hit an SELinux denial on `/dev/kfd`, and the controller restored the previous Qwen4 profile. With the configured `strix_rocm.process` label applied to vLLM, Chromium imported and activated SmolLM2 on a fresh test installation. The engine logged 2,048 batched tokens, chunked prefill, prefix caching, one sequence, and 12% GPU memory. The gateway returned a 12-token completion for a 47-token prompt in 90 ms.
- Kubernetes 1.34.3 used three distinct llama.cpp Pod UIDs and retained the same model PVC. The Pods requested one AMD GPU, and the running llama.cpp process mapped the Vulkan and Mesa RADV libraries. Kubernetes admission accepted the generated templates and rejected a placement change.
- Qwen4 passed the MTP change through the browser switch on both platforms. Podman used provider digest `sha256:9986775b943455b164dae88c83d7120012a9bea2200949ddbdfeea44504434ba`. Both platforms resolved a three-token MTP draft length with the switch on and MTP off after the switch. The requests returned the integers 1 through 30 in order on both settings. Each on run accepted 72 of 74 draft tokens, and each off run accepted zero. Kubernetes retained the same model PVC.

The timing rows below are single-request checks. Prompt processing and generation are reported separately, in tokens per second.

| Profile and test | Prompt tokens | Generated tokens | Prompt tok/s | Generation tok/s |
| --- | ---: | ---: | ---: | ---: |
| llama.cpp, Podman after the 4,096-context restart | 47 | 12 | 264 | 283 |
| llama.cpp, Kubernetes at 4,096 context | 47 | 12 | 338 | 327 |
| Strata Inkling, Podman arithmetic prompt | 29 | 27 | 102 | 32.1 |
| Strata Qwen4, Podman list prompt with MTP on | 44 | 110 | 18.6 | 34.7 |
| Strata Qwen4, Podman list prompt with MTP off | 44 | 110 | 16.3 | 23.5 |
| Strata Qwen4, Kubernetes list prompt with MTP on | 44 | 110 | 81.4 | 54.9 |
| Strata Qwen4, Kubernetes list prompt with MTP off | 44 | 110 | 75.2 | 33.2 |
