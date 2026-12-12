# Shared Strata provider qualification

The single provider image contains Strata Control 0.1.78 and three isolated HIP engine directories. The Qwen4 pack uses Qwen4 HIP 0.1.76. Inkling and Flash Next use their respective HIP 0.1.73 builds. Podman selects the launcher from the approved adapter and uses the confined ROCm process label. Kubernetes selects the same launcher through its approved workload template. The model is attached as a separate read-only mount. [Image recipe](../../runtimes/strata/Containerfile) · [Pinned build inputs](../../runtimes/strata/inputs.tsv)

The offline image build verified the hashes of all upstream inputs and passed the packaged API smoke test for authenticated model identity, metrics and streaming. Rootless Podman and Kubernetes both loaded the corrected provider from the same OCI archive with manifest digest `sha256:86ba8b613c4a53064d7e60e5c4a597015e38176304f3085294d84c787ce86226`. The archive is about 714 MiB. A clean Podman load made the archive manifest authoritative in the container inspection output.

## Existing model checks

- Chromium imported and activated Qwen4 UD-Q8_K_XL and Inkling-2 Mini UD-Q8_K_XL on rootless Podman and Kubernetes 1.34.3. Both models answered `42` through the gateway on each backend with the exact shared image digest. Qwen4 used 256 prefill tokens, 1,024 expert slots, INT8 KV and MTP. Inkling used FP16 KV and automatic KV offload.
- Kubernetes admitted the approved workloads and rejected altered placement. It verified the pre-staged Inkling revision on the private model PVC and used the same bound claim for the three models. The browser drained and stopped the final workload, leaving the verified model files on the claim. [Kubernetes import worker](../../src/import_worker.rs)

## Flash Next controls

The Flash Next launcher uses the three original Unsloth UD-IQ2_XS GGUFs and an index and tokenizer generated with Strata's offline pack tool. The third shard contains the PLE table. The 128 GB Framework Desktop profile starts at 2,048 context tokens, one slot, an 84 GiB memory limit, an 8 GiB GPU reserve, automatic prefill and expert cache sizing, INT8 KV, and direct PLE reads. An approved draft pack can enable MTP. [Pinned model](https://huggingface.co/unsloth/Qwen3.8-Flash-Next-GGUF/tree/d96201194f103c906994f283f504209dc8d2a10c/UD-IQ2_XS) · [Preparation and browser controls](../runtimes.md#qwen38-flash-next-ud-iq2_xs-on-the-shared-strata-provider)

All 75,832,093,338 original shard bytes matched the pinned SHA-256 values. The pack tool exported the five tokenizer files and indexed 48 layers with 512 experts apiece. The first GPU launch exposed the native IQ engine's requirement for a verification window of at least two tokens. The launcher now supplies a four-token window for prompt lookup with MTP off. A complete approved draft enables MTP and a configurable window of two to eight tokens. [Launcher](../../runtimes/strata/launchers/launch-flash-next.py) · [Podman checks](../../driver/internal/podman/approval_test.go) · [Kubernetes launch checks](../../src/orchestration.rs)

## Flash Next hardware check

On the Framework Desktop's Radeon 8060S (`gfx1151`), Chromium selected **Verify and import** in **Library** and **Apply and restart** in **Runtimes → Customize**. It changed the prefill control from **Automatic** to **512** with the approved tuning profile installed, applied it, and then chose **Restart runtime**. Each workload enforced an 84 GiB memory limit and mounted the model read-only. The gateway returned `42` for `17 + 25` in every stage. The Kubernetes observer also confirmed that the engine loaded the HIP library and that the model claim retained UID `cfad70b8-4fc0-408c-a339-b7080320f4ef` throughout.

| Browser action | Effective prefill | Podman container ID prefix | Kubernetes Pod UID |
| --- | --- | --- | --- |
| Apply the default profile | `auto` | `322adbbb1f5c` | `dd25b481-c129-48e9-8472-2cc4eee9acb1` |
| Apply the 512-token value | `512` | `1d43d77ee806` | `dbc652e4-6838-40ac-86f6-204c266a97ad` |
| Restart the active runtime | `512` | `9e0c0d32221a` | `2e660321-9500-4d7f-a5d0-1849c6ed8c50` |

## Python 3.14 and compatible filenames

The Python 3.14.11 image passed the packaged API smoke test and authenticated GPU inference on the Framework Desktop under confined rootless Podman. Qwen4 ran with MTP enabled. Inkling used a renamed GGUF and extracted its tokenizer and chat template from that file. Flash Next used renamed shards and a freshly prepared native pack, located the PLE table from the shard headers, and ran with prefill set to 512. All three answered `42` for `17 + 25`. The renamed fixtures retained the original weights. [Launcher compatibility](../runtimes.md#choosing-models-for-the-shared-strata-image)

An isolated Kubernetes Pod also served Inkling on Python 3.14.11. It used the AMD device plugin, the same non-root UID and GID as the managed provider, and a verified read-only GGUF. It extracted the checkpoint tokenizer, loaded the HIP library, and returned `42` through the authenticated API.
