# Direct Podman ROCm diagnostic, 2026-12-06

An uncommitted test build ran the direct rootless Podman backend with the fixed `/usr/local/bin/llama-server` adapter, cached ROCm platform image `sha256:9eece54e1dddbfa6c302e49e65797d45fa97661521665240cbc142c1ad74eae3`, and the checksum-verified SmolLM2 GGUF `sha256:2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d`. Test-only verbose logging was enabled.

The runtime identified an AMD Radeon 8060S as `gfx1151` and selected `ROCm0`, but it reported a GPU memory critical error during initialization and exited with code 139 before readiness. The diagnostic did not complete inference or a benchmark. The cause is not established; this image and configuration are not qualified.

After adding startup-exit detection, a repeat reported `podman_workload_failed` in 7.79 seconds rather than reaching the diagnostic's 30-second load deadline. The diagnostic script removed its temporary container; the real-model run did not exercise the job engine's rollback path, which is covered separately by a simulated fixture.

A further repeat explicitly called the backend's unload operation after the expected failure. It confirmed the gateway remained closed, the temporary container was removed, and the ownership journal was retired. The fixture passed in 8.06 seconds; it did not exercise automatic job-engine rollback or complete inference.

The full local diagnostic log was written to `/tmp/strix-podman-gpu-runtime.Mz42Rp.log`, SHA-256 `aba72ccbb20536e5f19ccfe88f4418e090427bcf36414e0e6032681eaff10349`. Temporary files are not durable evidence. This does not establish support for gfx1151 on Kubernetes or other deployments.
