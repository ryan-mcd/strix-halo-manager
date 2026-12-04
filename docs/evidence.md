# Local candidate evidence

| Item | Result |
| --- | --- |
| Console OCI manifest | `sha256:9d0f5304aceb50fa1092078096821ed6baa9ac3d109f90a725d016657c1ec742` |
| Compressed image layers | 2,418,257 bytes (2.31 MiB) |
| Console archive | [strix-manager-linux-amd64.oci.tar](../out/strix-manager-linux-amd64.oci.tar) |
| Native helper | [strix-host](../out/helper/strix-host), static Linux x86-64; [archive, helper and patch checksums](../out/SHA256SUMS) |
| Build context | Local source checkout, labeled `uncommitted`. Host patch applies to `dc295c8900caebf251dd46e5ec94fe1e29438b2a`. |
| Native dependencies | musl 1.2.6-r2 in the digest-pinned builder, bundled SQLite 3.54.1 via `libsqlite3-sys` 0.40.0. |
| HTTP and engine | Locked Rust format, Clippy and tests passed. The loopback suite exercised authentication, CSRF, viewer authorization, verified fixture import, queued cancellation, typed manifest extension, switch contention, rollback, restart and SQLite backup. |
| Chromium | The desktop operator workflow reached ready serving and benchmark comparison. A 390 px viewer had read-only controls and no horizontal overflow. [Desktop](../out/browser/overview-desktop.png) · [Phone](../out/browser/overview-phone.png) |
| UCore bridge | Pinned host validation, 79 upstream tests and patch application passed. A scoped fixture checked exact serving identity, loss of counters, fixed streaming metrics and exclusion of generated text from the admin response. The installed Hub client rejected unapproved destinations in an offline fixture. |
| Bifrost | The actual unprivileged Bifrost binary passed authenticated model listing, completion, streaming and key separation against an isolated software provider. This test did not load a GPU-backed model. |
| Broker boundary | The actual Linux binary, running unprivileged in an isolated container, rejected a wrong peer UID, a wrong token and an unapproved model. |
| Podman configuration | The host Quadlet generator emitted the non-root, read-only, no-new-privileges service with dropped capabilities, intended mounts and loopback port. A separate disposable Linux container ran the exact OCI image with UID/GID 65532, read-only root, all capabilities dropped, no-new-privileges and no devices supplied. |
| Local resource sample | Exact image, browser closed, telemetry enabled, 60.43 seconds in an OrbStack Linux VM. Console peak RSS 8.41 MiB and mean CPU 0.149% of one core. The broker and inference were outside this simulation measurement. [Raw sample](../out/oci-idle.json) |
| CodeQL 2.27.6 | Security-extended completed with zero findings in the analyzed code. Rust source extraction covers all eight shipped Rust files. The JavaScript scan analyzed the embedded browser script and HTML. [Rust SARIF](../out/sast/rust/rust.sarif) · [JavaScript SARIF](../out/sast/javascript/javascript.sarif) |
| Trivy 0.77.0 | The exact final image and Cargo lockfile had no reported vulnerabilities. The source secret scan and Containerfile configuration scan reported no findings. The vulnerability database schema was 2, updated Dec. 2 at 2:16 p.m. Eastern, with the final scan starting at 5:38 p.m. Eastern. [Scan reports](../out/security-final) |
| SBOM | Syft 1.45.1 generated [image SPDX](../out/security-final/console.spdx.json) and [source/lockfile SPDX](../out/security-final/source.spdx.json). |
| Release gate | The real local gate passed with the reports above. Replaying it with a synthetic High CVE returned a failing status. See [negative test output](../out/security-final/gate-negative.txt). |

The local scans cover the stated source and packaged components. Production environment enforcement, independent security approval, heavyweight runtime scanning, signing and hardware acceptance are outstanding.
