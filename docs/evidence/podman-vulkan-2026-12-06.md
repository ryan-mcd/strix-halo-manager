# Direct Podman Vulkan diagnostic, 2026-12-06

The ignored backend lifecycle test ran against a temporary rootless Podman service and a uniquely named container in the current user's image store. The source was an uncommitted worktree based on `ecf623d36df3b55d967be1e949789aa2338340cc`; the test build enabled `LLAMA_ARG_LOG_VERBOSITY=5` for diagnostic evidence. It used the cached Vulkan platform image `sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20` and SmolLM2 GGUF `sha256:2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d`. The test passed import, activation, model identity, a 100-token synthetic benchmark, backend recreation and stop. It did not test the shipped console image, Bifrost, Kubernetes or rootful Podman.

Selected runtime log lines, with timestamps preserved:

```text
0.00.032.513 I cmn  common_param:   - Vulkan0 : AMD Radeon 8060S Graphics (RADV STRIX_HALO) (64550 MiB, 42549 MiB free)
0.00.042.703 I llama_prepare_model_devices: using device Vulkan0 (AMD Radeon 8060S Graphics (RADV STRIX_HALO)) (0000:c2:00.0) - 42549 MiB free
0.00.066.548 I load_tensors: offloaded 31/31 layers to GPU
0.02.413.842 I slot print_timing: id  0 | task 2 | prompt eval time =     177.88 ms /    44 tokens (    4.04 ms per token,   247.36 tokens per second)
0.02.413.844 I slot print_timing: id  0 | task 2 |        eval time =     196.47 ms /   100 tokens (    1.98 ms per token,   503.89 tokens per second)
0.02.413.844 I slot print_timing: id  0 | task 2 |       total time =     374.35 ms /   144 tokens
```

The full diagnostic log was written locally to `/tmp/strix-podman-gpu-runtime.APhONS.log`, SHA-256 `7f24a9a271724a2e86c4f9880c3c0f2729c07331ad79e4df0adba6e9307df2b8`. Temporary files are not durable evidence. The runtime reported layer offload to the Radeon Vulkan device; this is not independent security review or full deployment qualification.
