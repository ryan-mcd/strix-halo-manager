# Halo regression with the Go Podman driver, 2026-12-09

The test ran on the AMD Ryzen AI Max+ 395 with Radeon 8060S (gfx1151, PCI `1002:1586`), kernel `7.2.11-300.fc45.x86_64`, and 134,297,567,232 bytes of kernel-usable RAM. It used rootless Podman 6.1.3 under enforcing SELinux and a temporary Bifrost 2.6.0 listener. The console, controller, Go driver, and gateway ran in a disposable installation. The separate driver used the installation's dedicated Podman socket.

The two Containerfile targets were built from the `main` working tree based on `bb9af0d989e4fa0528fdfa43edc9b3d5210bff3a`. The build reused the checkpoint 6C image contents. The original direct-backend hardware results remain in their dated record. [Checkpoint 6 hardware evidence](podman-halo-split-2026-12-08.md)

| Image | Local Podman manifest | Exported OCI manifest |
| --- | --- | --- |
| `localhost/strix-manager:halo-6d-bb9af0d` | `sha256:523106f9ac263873e6260310e0b0651b30dd5a406f6355603e0b11fcc1a8366c` | `sha256:5a32141a65a17dcd1855971518ab21e654c8f09d9ac1d611489c8a6a4021cc06` |
| `localhost/strix-podman-driver:halo-6d-bb9af0d` | `sha256:368f1b8a9758824be2d283e697bfbe716a64f7d350b232e57e2a02eb838cb1ee` | `sha256:f494fd27fedaf50c321364837b59464cb594066fef93d488c7060999d77de712` |

The provider used the pinned llama.cpp Vulkan image `sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20`. The three offline weights matched the sizes and hashes approved for checkpoint 6.

| Bifrost request model | Context | Weight bytes | SHA-256 |
| --- | ---: | ---: | --- |
| `local/smollm-test` | 2,048 | 105,454,432 | `2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d` |
| `local/qwen25-3b-q8` | 16,384 | 3,285,476,512 | `12491ec9f03aab7f0b96cdb7742695e6583d17ee129de48332d04b9cf6acd960` |
| `local/qwen38-27b-q4` | 32,768 | 17,659,407,264 | `2a5f3565f39cf885103da591182c1266da64745737b42b452fd3e675369f1211` |

## Streams and recovery

The small-only run served 31 nonempty chunks through Bifrost before and after restarting the controller, using container `a620e9543fe9` both times. AMDGPU compute time increased by 59,921,597 ns on the first request and 52,477,543 ns on the second. Stop removed the provider.

The representative run served SmolLM2, switched to 3B, then switched to 27B. These are the model names in the Bifrost stream responses. The direct gateway returned the exact active alias, and each stream ended with `[DONE]`.

| Step | Served model | Provider container ID prefix | Nonempty chunks | AMDGPU compute increase |
| --- | --- | --- | ---: | ---: |
| Baseline | `smollm-test` | `910c3a847145` | 31 | 60,166,774 ns |
| Before the representative switch | `qwen25-3b-q8` | `6a84f7747e31` | 28 | 467,189,937 ns |
| After the representative switch | `qwen38-27b-q4` | `6190b8b4a7b7` | 36 | 3,653,465,225 ns |
| After restarting the controller | `qwen38-27b-q4` | `6190b8b4a7b7` | 36 | 3,229,963,225 ns |
| After rollback | `qwen25-3b-q8` | `a14c0f4c1400` | 28 | 467,412,031 ns |

The driver removed 3B before creating 27B. The controller restart recovered the same 27B provider, and rollback launched 3B in a new container. Stop removed the provider, cleared the active profile, and left the gateway returning 503. The existing host llama-server and Bifrost kept the same process IDs and start times.

## Switch memory

The relay sampled host `MemAvailable` and AMDGPU GTT immediately before the specified Libpod requests. The serving sample followed the completed 27B stream.

| UTC | Sample | Host `MemAvailable` | Host AMDGPU GTT in use |
| --- | --- | ---: | ---: |
| 04:01:17 | Before unloading 3B | 69,698,019,328 B (64.91 GiB) | 26,907,979,776 B (25.06 GiB) |
| 04:01:25 | Before creating 27B | 74,002,161,664 B (68.92 GiB) | 22,720,061,440 B (21.16 GiB) |
| 04:01:26 | Before starting 27B | 74,004,500,480 B (68.92 GiB) | 22,720,061,440 B (21.16 GiB) |
| 04:01:35 | 27B serving | 53,419,241,472 B (49.75 GiB) | 42,605,142,016 B (39.68 GiB) |
| 04:01:40 | Before unloading 27B for rollback | 53,369,126,912 B (49.70 GiB) | 42,605,240,320 B (39.68 GiB) |
| 04:01:42 | Before starting restored 3B | 73,798,098,944 B (68.73 GiB) | 22,720,061,440 B (21.16 GiB) |
| 04:01:46 | After Stop | 73,777,733,632 B (68.71 GiB) | 22,720,061,440 B (21.16 GiB) |

The 27B process had 19,421,072 KiB of resident GTT after its first stream. Host swap free was 7,692,288 bytes at all listed samples. Vulkan was the inference path used in this run.

## Reproduce

Use the same rootless account on the gfx1151 host, with the pinned provider and nginx images available and the ai-box Bifrost helper installed. Set `smollm`, `qwen3b`, and `qwen27b` to the absolute paths of the approved weight files above.

```sh
podman build --pull=missing --target console -t localhost/strix-manager:halo-6d-bb9af0d .
podman build --pull=missing --target podman-driver -t localhost/strix-podman-driver:halo-6d-bb9af0d .
work=$(mktemp -d "$PWD/target/halo-6d-full.XXXXXXXX")
python3 scripts/check-podman-halo.py localhost/strix-manager:halo-6d-bb9af0d "$work" \
  "$smollm" "$qwen3b" "$qwen27b" \
  --driver-image localhost/strix-podman-driver:halo-6d-bb9af0d
```

Pass only `"$smollm"` as the model argument to repeat the small-only baseline.
