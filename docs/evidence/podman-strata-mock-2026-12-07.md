# Cached Strata image mock diagnostic, 2026-12-07

The locally cached Strata image had digest `sha256:9f2aa261a9f2e48731bae2afc4bb41c221ea6d5751632d2a69c907139d792b50`. In a rootless container without network access or GPU devices, its packaged Python ran `serve/server.py --help`; the output accepted the launcher flags including `--engine`, `--config`, `--offline`, `--strict-model`, `--host` and `--port`, and identified `STRATA_API_KEY` as an authentication mechanism.

A second disposable container ran the direct-Podman fixed launcher with a private test credential and JSON configuration. For this diagnostic only, the fixed launcher's engine argument was changed from `strata` to the image's `mock` engine. An authenticated loopback request to `/v1/models` returned the configured alias `fixture`. The container had a read-only root filesystem, dropped capabilities and a writable temporary filesystem, and was removed afterward.

This verifies the cached server's mock interface and the launcher's temporary configuration path. It does not test the real engine, prepared pack, GPU allocation, full Podman backend lifecycle, actual inference or any Kubernetes deployment. It is not hardware qualification.
