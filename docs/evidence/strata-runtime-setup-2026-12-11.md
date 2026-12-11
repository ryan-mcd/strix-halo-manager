# Strata Qwen4 runtime setup acceptance on Strix Halo

The 2026-12-11 acceptance used physical Radeon 8060S graphics (`gfx1151`) and the Strata Qwen4 35B A3B pack with an Unsloth UD-Q8_K_XL trunk, a UD-Q6_K_XL PLE shard, and MTP. The approved model revision was `41ee4fb95c1a552ac7ad3df7a02ad49ea8fad45fe7ed136002603f671db834b9`. The profile used a 2,048-token context, a 36 GiB provider limit, and one inference slot. [Pinned file inventory](../../fixtures/strata-qwen4.model.json)

## Tested build and preparation

The manager and drivers were built from the working tree based on `da13e05c278686171a552c012ff69c26374108b8`. The image source included the runtime setup API and Runtimes page. The SHA-256 of the recorded build-input inventory was `a58af21aca6ff7c88bc079f4de5c211c8eb3fc5eda9dc9576152369fc6842c4c`. The provider build checked the pinned Control 0.1.78 and HIP 0.1.76 archives and ran its packaged mock probe. [Provider build inputs](../../scripts/stage-strata-qwen4-provider.sh) · [Runtime setup guide](../runtimes.md#prepare-strata-qwen4-for-the-split-deployment)

| Image | Podman build manifest digest | Imported kind manifest digest |
| --- | --- | --- |
| Manager | `sha256:fd5797ad061f181de17230da5f085db88250f59ec5ddcbad917bd13dc33828c3` | `sha256:c92528ebb00228e97a0fc180654fb7c1d6e502e15ce27edd7795d0be3f3e3205` |
| Go Podman driver | `sha256:fa73e48e3f913c0867e006bffd59672c8ce5e74a2990c889fecacfe178f5ccd8` | |
| Go Kubernetes driver | `sha256:3bac456968426bc8cb5cbbdda67db46cb627aa081db07ab0421ff63ffee115b8` | `sha256:f336446ec69c2278476c5f48403c931ffc614f37b2a092a49d437f0cab405f99` |
| Strata Qwen4 provider | `sha256:18cc8f0c4c2537cfed7af7b75817b9c58ebb16933be04a57748163a1567a624b` | `sha256:78021a6ee238195ca90b8d50993effa587dcc6bfaac77f63cca42427b7b48d26` |

The operator preparation command normalized and checked all 15 files totaling 65,126,887,616 bytes. The Podman run used the cached prepared pack. For the fresh preparation, Strata Control reused the pinned original GGUF downloads, regenerated the trunk and tokenizer pack in a new directory, and downloaded 1.72 GB of MTP draft tensors again before generating the draft runtime. [Bundle preparation](../../scripts/strata_qwen4.py)

## Rootless Podman

The normal configuration merger added the Strata plan while retaining the existing SmolLM2 approvals. On Podman 6.2.1 with SELinux enforcing and `container_use_devices` off, Chromium configured the provider digest, confirmed that a changed alias was unapproved, exported JSON matching the reviewed plan, and saved the approved profile. Strix imported and verified the offline revision and activated it under `strix_rocm.process` with the 36 GiB limit. [Configuration merger](../../scripts/configure-runtime.py) · [Browser acceptance](../../scripts/browser-runtime-setup.mjs)

The gateway served `qwen4-35b-a3b-ud-q8_k_xl`, streamed `42` and `[DONE]`, and recorded 72 accepted MTP draft tokens out of 74 before and after the console restarted. The provider retained container ID `7fe654300e5878fc48fb98e3299bc592157435005e8c77e0f62217de0eb856c2`. Stop removed the provider, left the verified model in the store, and returned HTTP 503 from the gateway. The disposable pods were removed.

## Kubernetes

The Kubernetes 1.34.3 run used a disposable single-node kind cluster under rootless Podman with the AMD 1.31.0.12 device plugin and the manual TLS profile. The Strata preparation command verified the freshly regenerated pack against the same inventory used on Podman. The normal configuration merger produced the controller catalog, driver configuration, import approval, and independent admission guard. Admission accepted the approved templates and denied altered node placement. The running deployment mounted the projected Kubernetes credential only on the driver. Chromium exported the exact plan, confirmed that a changed alias was unapproved, and saved the approved profile. [Hardware acceptance runner](../../scripts/check-strata-qwen4-halo.py)

Strix imported and verified the model on a fresh 80 GiB claim with first-consumer binding. The inference Pod requested `amd.com/gpu: 1` and enforced a 36 GiB limit. The gateway served `qwen4-35b-a3b-ud-q8_k_xl`, streamed `42` and `[DONE]`, and accepted 72 of 74 MTP draft tokens both before and after the console restarted. The inference Pod retained UID `7f5da8ac-5dd8-4272-b488-46753d4f6df3`. Stop removed the inference and worker resources, retained the verified model on the bound claim, and returned HTTP 503 from the gateway. The disposable cluster and test credentials were removed.

## Repeat the checks

Run the Podman and Kubernetes commands in the hardware reproduction guide with images from the same build. The runner now invokes the operator bundle and configuration commands before deploying. For the browser check, pass `--browser-check` an executable that runs `browser-runtime-setup.mjs` with Playwright and receives the fixture's `STRIX_TEST_ORIGIN`, `STRIX_TEST_OPERATOR`, and `STRIX_RUNTIME_APPROVAL` environment variables. The runtime guide covers the equivalent browser and administrator steps for a regular installation. [Reproduction commands](strata-qwen4-2026-12-10.md#rerun-the-hardware-checks) · [Browser check](../../scripts/browser-runtime-setup.mjs) · [Operator setup](../runtimes.md#configure-the-plan-in-the-console)
