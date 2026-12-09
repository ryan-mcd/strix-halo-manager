# Split rootless Podman on gfx1151, 2026-12-08

The host has an AMD Ryzen AI Max+ 395 with Radeon 8060S (`1002:1586`), Linux `7.2.11-300.fc45.x86_64`, and 134,297,567,232 bytes of kernel-usable RAM. Rootless Podman 6.1.3 ran with SELinux enforcing. The fixture rendered the checked-in app and nginx manifests with fresh credentials, a distinct installation ID and loopback ports. It used a separate Bifrost 2.6.0 process with an explicit allowlist of test aliases and a dedicated local Podman API listener under the same rootless account. The host's existing inference service continued to use its own runtime and ports during the test.

The split image built with the repository's pinned Containerfile from the working tree on `8f625025b9b0c036a65bd6b13c517595c91fa6b4`. Its original local OCI manifest digest was `sha256:7738b1f6b64aca58030437ba3e655ac79db0faea2092be5037a53e992166567c`, with image configuration `sha256:0d38f40565b0f8b04088a30f58ece20b3493a2a9f2bf832723db2efea4002658`. The provider image was the pinned llama.cpp Vulkan platform image `sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20`, which reported llama.cpp 1.1.0-dev build 12789 (`a866b4ade`). The tested requests used Vulkan. vLLM, ROCm llama.cpp, and Strata remain outside this run.

## Profiles approved in the disposable installation

| Bifrost model | Context | Model SHA-256 | Weight size |
| --- | ---: | --- | ---: |
| `local/smollm-test` | 2,048 | `2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d` | 105,454,432 bytes |
| `local/qwen25-3b-q8` | 16,384 | `12491ec9f03aab7f0b96cdb7742695e6583d17ee129de48332d04b9cf6acd960` | 3,285,476,512 bytes |
| `local/qwen38-27b-q4` | 32,768 | `2a5f3565f39cf885103da591182c1266da64745737b42b452fd3e675369f1211` | 17,659,407,264 bytes |

The 3B model represents a smaller interactive profile. The 27B model is the same family and quantization as the live server, with a 32K qualification context to leave headroom for that server. The controller imports the selected offline files and validates their digests before activation. [SmolLM2 publisher revision](https://huggingface.co/bartowski/SmolLM2-135M-Instruct-GGUF/tree/09816acd5d99df7be770d85ea30822623dab342c) · [Qwen2.5 publisher revision](https://huggingface.co/bartowski/Qwen2.5-3B-Instruct-GGUF/blob/f302c64a2269a69fb27b2f9473b362f5bb8e78d8/Qwen2.5-3B-Instruct-Q8_0.gguf) · [Qwen3.8 publisher revision](https://huggingface.co/unsloth/Qwen3.8-27B-GGUF/tree/4af51b3542f775b0a8e4b310bfb3f17e01c306c9)

## Small-model baseline

SmolLM2 activated, appeared as `local/smollm-test` in Bifrost, and returned 31 content chunks and `[DONE]`. Per-process AMDGPU compute time increased from 13,423,650 to 72,586,819 ns during the first request. A controller restart preserved the provider container and the next Bifrost request completed. Stop removed the provider and the gateway returned 503.

## Representative switch and recovery

The full run repeated SmolLM2, then imported and activated the 3B and 27B models in that order with one inference slot per provider. Bifrost listed each selected alias, and each streamed response reported the expected model and ended with `[DONE]`. The table records nonempty content or reasoning chunks and the increase in the serving process's AMDGPU compute time during each request.

| Step | Served model in stream | Provider container ID prefix | Chunks | AMDGPU compute increase |
| --- | --- | --- | ---: | ---: |
| SmolLM2 repeat | `smollm-test` | `0d4e41a738f6` | 31 | 60,253,961 ns |
| Before the representative switch | `qwen25-3b-q8` | `90a688b0076a` | 28 | 474,937,797 ns |
| After the representative switch | `qwen38-27b-q4` | `bf80238ab3fd` | 36 | 3,651,357,774 ns |
| After restarting the controller | `qwen38-27b-q4` | `bf80238ab3fd` | 36 | 3,233,940,084 ns |
| After rollback | `qwen25-3b-q8` | `ca6683a5eb11` | 28 | 469,813,666 ns |

| UTC | Sample | Host `MemAvailable` | Host AMDGPU GTT in use |
| --- | --- | ---: | ---: |
| 03:30:19 | Immediately before unloading 3B | 75,628,707,840 B (70.43 GiB) | 26,907,979,776 B (25.06 GiB) |
| 03:30:51 | Before creating 27B | 79,905,411,072 B (74.42 GiB) | 22,720,061,440 B (21.16 GiB) |
| 03:30:51 | Immediately before starting 27B | 79,904,378,880 B (74.42 GiB) | 22,720,061,440 B (21.16 GiB) |
| 03:31:02 | 27B serving | 59,486,404,608 B (55.40 GiB) | 42,605,142,016 B (39.68 GiB) |
| 03:31:41 | Immediately before unloading 27B for rollback | 59,499,241,472 B (55.41 GiB) | 42,605,240,320 B (39.68 GiB) |
| 03:31:47 | Immediately before starting restored 3B | 79,924,793,344 B (74.44 GiB) | 22,720,061,440 B (21.16 GiB) |

The 27B provider reported 19,421,072 KiB of resident GTT after its first stream. The kernel reported zero host swap free at the 3B unload and 27B launch samples. The switch job succeeded. Restarting the controller recovered the same running 27B provider, then explicit rollback restored 3B in a new container. Stop removed that provider, cleared the active profile and left the gateway returning 503. The fixture removed its pods, and the existing host provider retained its PID and listeners.

## Reproduce

Use the local rootless account with the cached runtime and nginx images and the installed ai-box Bifrost helper. Allocate filesystem space for both the offline copies and the controller's imported files. The test uses local files and loopback listeners.

```sh
podman build --target console -t localhost/strix-manager:halo-qualification .
mkdir -p target
work=$(mktemp -d "$PWD/target/halo-cp6.XXXXXXXX")
python3 scripts/check-podman-halo.py localhost/strix-manager:halo-qualification "$work" \
  /absolute/path/to/smollm2.gguf /absolute/path/to/qwen25-3b.gguf /absolute/path/to/qwen38-27b.gguf
```

Supply the SmolLM2 file alone for the small baseline. The driver prints the build IDs, job outcomes, Bifrost identities, and GPU counters. The Podman API relay samples `/proc/meminfo` and AMDGPU sysfs on the same host immediately before forwarding provider stop, create and start requests. `MemAvailable` is system-wide and GTT usage includes the existing service. Per-process compute counters show whether the qualification provider used the GPU while streaming.

The synthetic split regression passed separately through Bifrost using the archive of this build and exercised the console restart during an in-flight stream. The OCI artifact check and the packaged console and controller API smoke tests also passed.
