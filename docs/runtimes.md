# Runtime adapters

The browser and broker use exact versioned model, runtime and profile manifests. The serving account renders one systemd/Quadlet slot named `ai-box-llama.service` for all three adapters. The existing unit name keeps the terminal tools and the boot target compatible. Bifrost remains the inference endpoint and talks to the authenticated backend on loopback port 8080. The serving API key stays in a serving-account secret mount. The fixed vLLM and Strata launchers read it at startup.

Apply the host patches in order on the documented host commit. In the example deployment catalog, each model has a corresponding approved profile in `deploy/host.example.json`. Review the host settings and install the same version of the console and broker. The published images are review candidates for the approving administrator. Qualification on physical gfx1151 remains pending for all three pairings.

The pinned vLLM toolbox has open High and Critical findings and remains a qualification candidate. The separately scored runtime reports and exact scan inputs are available in the [candidate evidence](runtime-evidence.md).

| Adapter | Image release and digest | Artifact |
| --- | --- | --- |
| llama.cpp | `docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c977bf628297ffd600d61c86caf0916dc977be7db5fe8d3b167b50a3d9e559e4` | Single or split GGUF, with an optional draft GGUF and vision projector in an approved offline bundle. |
| vLLM | 0.33.0+strix, ROCm 10.0.0, PyTorch 2.11.0 · `docker.io/kyuz0/vllm-therock-gfx1151@sha256:f8a7433d662b37b200ca19996d4013288071341ad514e66de69ea4871cfa3966` | Exact flat safetensors snapshot. The SmolLM2 135M Instruct example uses Hub commit `12fd25f77366fa6b3b4b768ec3050bf629380bac`. |
| Strata | Terminal 0.2.24, HIP engine 0.1.72 · `ghcr.io/niko1221/strata@sha256:9f2aa261a9f2e48731bae2afc4bb41c221ea6d5751632d2a69c907139d792b50` | Prepared Qwen3.8 Flash Next pack with dense and PLE GGUF components, a tokenizer, and an optional approved MTP directory. |

## llama.cpp

For an offline model with sidecars, use the `draft` role for one compatible standalone draft GGUF and `vision` for one compatible projector GGUF. Include their exact paths, byte lengths and hashes in the approved model revision. Give every target shard the `weights` role. Stage the bundle with [stage-offline.py](../scripts/stage-offline.py) and verify it in Library. The fixed launcher selects `draft-simple` for an approved draft and passes the projector as a local file. The benchmark still sends a text workload. Match the draft tokenizer and vision projector to the target model. Physical acceptance of new model pairs requires a smoke run for their intended modality.

## vLLM

The serving RPC selects only the approved files at the pinned Hub commit. It compares metadata and publisher LFS hashes, verifies an exact file inventory and every SHA-256 locally, and atomically publishes the verified directory. The adapter rejects pickle checkpoints, arbitrary Python modules, remote-code mappings, unchecked shard references and symlinks. The separate read-only model mount uses the pinned toolbox's `/opt/venv/bin/python`, vLLM's OpenAI module and safetensors-only mode. Compiler/cache files live in a serving-owned directory per runtime digest. HF and Transformers run offline when the server is active.

Use Library to import [the pinned model](../deploy/vllm.model.example.json). Use the exact [approved profile](../deploy/vllm.profile.example.json) in Run a model. Values for context, parallelism and GPU-visible memory are typed and bounded. The fixed runtime service memory and the GPU-visible allocation share one physical pool. The example GPU percentage needs measurement on the target.

vLLM's `/health` can return an empty HTTP 200. The broker also requires the exact served alias under authenticated `/v1/models`. Counters are read from `/metrics`. Overview computes latency means for TTFT, inter-token gaps and end-to-end latency from matching histogram count and sum deltas. Each mean includes its sample count and observation interval. The benchmark records streamed token usage and client-observed latency. Request-level prefill/decode speeds are unavailable unless the runtime supplies timing fields in that response. [Toolbox source at the image revision](https://github.com/kyuz0/amd-strix-halo-vllm-toolboxes/tree/d72470e180c14549b8f9fbbb4e84db31a76e18a9) · [vLLM metrics](https://docs.vllm.ai/en/latest/features/per_request_metrics/)

## Strata

The adapter calls the packaged Terminal server directly, with an image-owned engine path and a generated run config. It starts from a prepared read-only pack, disables the web API monitor, and uses an explicit queue limit and timeout. The model identity and `strata:model_loaded` counter must both confirm readiness. It reads counters from `/metrics/prometheus`. The v0.2.24 source describes gfx1151 support as experimental.

The sample uses the publisher's prepared NVFP4 GPTQ pack at commit `640a1db97446ddd5e89d2b70ecd0297987192c93`. Review the model's license and acquire the exact files onto local staging media according to that license. The [sample manifest](../deploy/strata.model.example.json) describes the serving layout. The pack's `pack/` paths are retained. The three top-level publisher files are normalized to `dense.gguf`, `ple.gguf` and `embd.gguf` during staging. Size planning should include enough disk for a second copy while the staging command publishes.

As the serving account, run the offline staging command with absolute canonical source and destination paths. Use the path reported by `realpath` for the serving home when setting the root-owned host approval. The uCore example uses `/var/home/ai`.

```sh
python3 scripts/stage-offline.py --strata-publisher-layout \
  deploy/strata.model.example.json \
  /absolute/path/to/publisher-bundle \
  /absolute/serving/model/store/path/from-host-approval
```

Use Library to verify and register the local bundle. Select the [approved Strata profile](../deploy/strata.profile.example.json) in Run a model. Optional MTP files can be included in a separately reviewed manifest under `draft/`. Images use the exact same runtime layers across profiles. Model conversion and preparation take place outside serving, followed by hashing, approval and staging. A source model converted locally needs new approved artifact digests. The included pack and starting memory values are qualification inputs. [Reviewed Strata tag](https://github.com/Niko1221/Strata/blob/v0.2.24/docs/STRIX_HALO.md) · [Prepared publisher snapshot](https://huggingface.co/Maximilian228/Qwen3.8-Flash-Next-NVFP4-GPTQ-Strata/tree/640a1db97446ddd5e89d2b70ecd0297987192c93)

## Common constraints

Both ROCm adapters add the fixed `/dev/kfd` device and one approved AMD render node. Confirm the serving account's group access. The console itself has neither device. The provisioning examples may be adapted by an administrator with new exact digests from the same approved runtime repository. The Strata adapter's fixed engine path is part of its v1 ABI and requires review if a future image layout changes.

The ROCm Quadlet runs as the mapped serving UID and GID so it can read the private API-key mount. vLLM uses `HIP_VISIBLE_DEVICES=0`, which its bundled Ray release accepts. Strata uses `ROCR_VISIBLE_DEVICES=0`.

The benchmark submits one fixed streaming prompt. Cached context and model tokenizers can change timing. The llama.cpp request disables prompt caching explicitly. The OpenAI-compatible mode uses each runtime's configured cache behavior. Logs, readiness, live switching and standby recovery still require isolated target acceptance.

Overview also reads the approved amdgpu device's busy percentage and on-die temperature, the host's 10-second memory stall percentage, and OOM kill events in the serving Quadlet's cgroup where available. These have overlapping scopes with host available memory, runtime cgroup memory and SoC power on a unified-memory system. [AMDGPU sensor units](https://www.kernel.org/doc/html/latest/gpu/amdgpu/thermal.html) · [Linux PSI](https://docs.kernel.org/next/accounting/psi.html) · [cgroup memory events](https://docs.kernel.org/admin-guide/cgroup-v2.html)
