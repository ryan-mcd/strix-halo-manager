---
type: Reference
title: Console and inference APIs
description: How to sign in, observe jobs, and verify a served model through the inference gateway.
tags: [api, jobs, authentication, health, inference]
generated: {by: codex/gpt-6, at: "2026-12-10T11:53:10Z"}
sources:
  - id: api-contract
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/api.md
    title: Console API and extension contract
  - id: verify-model
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/quick-start.md#run-and-verify-a-model
    title: Gateway verification commands for both platforms
---

# Console management

Sign in with `POST /api/v1/login` and a JSON body of the form `{"token":"<operator-or-viewer-token>"}`. Use the returned session cookie, which expires after eight hours and is invalidated by sign-out or console restart. POST requests must send the exact configured browser `Origin`. Model, profile, and lifecycle mutations require the operator role.[^api-contract]

| Request | Use |
| --- | --- |
| `GET /healthz` | Console liveness. Check workload readiness through status and the gateway. |
| `GET /api/v1/status` | Observed state, recent jobs, telemetry, and benchmarks. |
| `GET /api/v1/catalog` | Models, runtime declarations, saved profiles, and verified assets. |
| `POST /api/v1/hub/search` | Operator lookup of public GGUF files and complete shard sets when the backend enables discovery. |
| `POST /api/v1/hub/models` | Register the selected Hub commit and path and create its profile. Queue the download through the jobs endpoint. |
| `POST /api/v1/preview` | Check a proposed profile before activation. |
| `POST /api/v1/jobs` | Queue an action with `Idempotency-Key`. Reusing the key with identical arguments returns the same job ID. Different arguments with the same key return HTTP 409. |
| `GET /api/v1/jobs/{id}/log` | See the recorded lifecycle events and reason codes. |

Job terminal states are `succeeded`, `failed`, and `cancelled`. Check the job log and observed provider state together before retrying. See [model import and approval](model-import.md) for supported formats and verification behavior.[^api-contract]

# Inference gateway

After activation, send `GET /v1/models` to the gateway with the provider bearer credential and confirm the active alias. A host client on Podman typically uses `http://127.0.0.1:18081/v1`. Kubernetes clients use the `strix-gateway` Service on port 8081. Port-forward it for a local check. Route Bifrost through the gateway so the controller can drain active streams before a switch or stop.[^verify-model]

[^api-contract]: [Console API and extension contract](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/api.md)
[^verify-model]: [Gateway verification commands for both platforms](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/quick-start.md#run-and-verify-a-model)
