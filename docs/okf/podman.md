---
type: Playbook
title: Rootless Podman deployment
description: How to prepare and start the editable kube-play deployment on one Linux host.
tags: [deployment, podman, nginx]
generated: {by: codex/gpt-6, at: "2026-12-10T11:53:10Z"}
sources:
  - id: quick-start
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/quick-start.md#rootless-podman
    title: Podman quick start
  - id: podman-runbook
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/podman-poc.md
    title: Rootless Podman setup and troubleshooting
  - id: app-pod
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/deploy/podman/app.kube.yaml
    title: Split Podman app manifest
---

# Prepare the host

Run as the serving account with rootless Podman and access to `/dev/kfd` and the AMD render node. Use manager and Podman driver images from the same build. The [test image workflow](release.md) provides a matched set. The setup helper creates a private directory with backend configuration, credentials, internal TLS files, and a local `.env`. Copy the checked-in app manifest and the chosen nginx manifest and configuration into that directory. Use the values in `.env` to edit the copies. Kube play reads the YAML directly, so sourcing `.env` only supplies values to the shell.[^quick-start][^podman-runbook]

Keep the driver's mounted paths identical to the host paths so Libpod resolves the model, journal, and credentials correctly. Use the dedicated API socket from setup. The app manifest mounts the socket and GPU into the driver container.[^app-pod][^podman-runbook]

# Start and verify

Source the installation's `.env` in each terminal. Start the API in one terminal and leave it running.[^quick-start]

```sh
podman system service --time 0 "unix://$STRIX_API_SOCKET"
```

Start the application and the separate proxy in another terminal.[^quick-start]

```sh
podman kube play "$STRIX_ROOT/app.kube.yaml"
podman kube play "$STRIX_ROOT/proxy-http.kube.yaml"
curl -fsS -o /dev/null -w '%{http_code}\n' "$STRIX_ORIGIN/healthz"
```

Use `proxy-tls.kube.yaml` if nginx terminates HTTPS. Set `STRIX_ORIGIN` to the exact browser-facing URL, including its port when applicable. Use `STRIX_PROXY_PORT` for the nginx `listen` port. For a local HTTP check, bind nginx to `127.0.0.1` and set `STRIX_ALLOW_HTTP=1` on the console. For an upstream HTTPS proxy, set the console's origin to the external HTTPS URL and restrict the nginx HTTP listener to that proxy. The setup helper generates separate TLS material for the private console-to-controller and controller-to-driver links.[^quick-start][^podman-runbook]

`/healthz` returns 204 for console liveness. Check the active model separately through the [gateway API](api.md). For driver issues, inspect `podman logs strix-direct-driver` and confirm the dedicated socket is listening. On an enforcing Fedora-style host, Qwen4 Strata uses the `strix_rocm.process` type. Check that rootless Podman can apply that type before staging the model. Use **Drain and stop** in the console to retire inference before taking down the app and proxy pods.[^quick-start][^podman-runbook]

[^quick-start]: [Podman quick start](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/quick-start.md#rootless-podman)
[^podman-runbook]: [Rootless Podman setup and troubleshooting](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/podman-poc.md)
[^app-pod]: [Split Podman app manifest](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/deploy/podman/app.kube.yaml)
