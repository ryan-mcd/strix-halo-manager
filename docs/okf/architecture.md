---
type: Architecture
title: Architecture and ownership
description: How the console, controller, gateway, and platform drivers divide responsibility.
tags: [architecture, controller, driver, gateway]
generated: {by: codex/gpt-6, at: "2026-12-10T11:53:10Z"}
sources:
  - id: platform-drivers
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/platform-drivers.md
    title: Platform driver contract and deployment
  - id: driver-wire
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/src/driver/driver.proto
    title: Driver v1 service definition
  - id: legacy
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/operator.md
    title: Legacy operator guide
---

# Component responsibilities

| Component | Owns |
| --- | --- |
| Console | Browser authentication, sessions, and the management API. It calls the controller through a private API with a dedicated bearer credential. |
| Controller | SQLite, jobs, profiles, switch and rollback ordering, and gateway drain control. |
| Platform driver | Independent plan approval, workload identity and readiness, platform credentials, and its ownership journal. |
| Inference gateway | The OpenAI-compatible serving path and request draining during workload changes. |
| Runtime container | Loads verified artifacts and serves inference under the approved alias. |

The split deployment uses an authenticated controller-to-driver gRPC contract. Profile operations refer to the ID and fingerprint of an exact approved plan. Retries reuse the same operation ID and target so the driver can reconcile a lost response against its journal and actual platform state.[^platform-drivers][^driver-wire]

Management traffic follows browser → console → controller → driver. Inference traffic follows client or Bifrost → gateway → provider. Bifrost can authenticate inference clients while the console keeps its own browser sessions and the private APIs keep their separate credentials. During a switch, the controller closes the gateway to new requests while replacing the provider and reopens it after approved readiness. A driver outage is reported as `driver_unavailable` and suspends new inference requests.[^platform-drivers][^legacy]

# Deployment boundaries

[Rootless Podman](podman.md) gives the Go driver a dedicated Libpod socket. [Kubernetes](kubernetes.md) gives its Go driver namespace-scoped API access. The Kubernetes API server calls a separately administered admission webhook to check the driver's workload writes against approved templates. The webhook uses its own HTTPS certificate and CA trust. The legacy uCore integration uses its own broker and host configuration.[^platform-drivers][^legacy]

See [console and inference APIs](api.md) for the request and job surfaces, and [model import and approval](model-import.md) for the artifact trust boundary.

[^platform-drivers]: [Platform driver contract and deployment](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/platform-drivers.md)
[^driver-wire]: [Driver v1 service definition](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/src/driver/driver.proto)
[^legacy]: [Legacy operator guide](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/operator.md)
