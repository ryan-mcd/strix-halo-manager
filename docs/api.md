# API and extension contract

The API is same-origin JSON over HTTPS in production. Sign in with `POST /api/v1/login` and `{"token":"<64 lowercase hex characters>"}`. The response cookie expires after eight hours and is invalidated by sign-out or console restart. Every POST requires the configured exact `Origin` header. Operator role is required on mutations. A successful response has HTTP 2xx. Domain errors carry an `error` code.

| Resource | Method and behavior |
| --- | --- |
| `/api/v1/status` | GET state, recent jobs, benchmark results and recent telemetry. |
| `/api/v1/catalog` | GET the models, runtime entries and local approval flags, saved profiles and verified asset IDs. |
| `/api/v1/models` and `/api/v1/runtimes` | POST a version 1 manifest. Existing immutable revisions accept an identical submission. Changed content under the same revision returns 409. |
| `/api/v1/hub/search` | Operator POST of `{"repo":"owner/name"}`. When enabled, returns the immutable public Hub revision and available GGUFs and complete numbered shard sets with published LFS sizes and hashes. Each selection names the first shard and includes its complete file list. |
| `/api/v1/hub/models` | Operator POST of `{"repo":"owner/name","commit":"…","path":"…"}`. Rechecks metadata at the immutable revision and creates a model and profile using the administrator-configured runtime. Download remains a separate import job. |
| `/api/v1/preview` | POST a profile. Returns format compatibility, evidence, runtime approval and import flags, artifact and KV estimates, target and active profile. `profile_approved` reports whether the exact plan is approved when the backend can determine it; it is null for the legacy backend. |
| `/api/v1/profiles` | POST an immutable version 1 named profile. |
| `/api/v1/runtime-setup/strata-qwen4` | Operator POST of `{"image":"repository@sha256:…"}`. Returns a Strata Qwen4 model, runtime, and profile plan. |
| `/api/v1/runtime-setup/check` | Operator POST of a full plan. Checks immutable catalog conflicts and returns controller configuration, driver approval, model verification, and profile save status. `can_save` reports whether the driver can accept the plan. |
| `/api/v1/runtime-setup/save` | Operator POST of the same plan. Registers the exact plan with the platform driver and saves the catalog entries and profile atomically in the controller database. The same plan can be retried. |
| `/api/v1/jobs` | POST an action with `Idempotency-Key`. Returns 202 and `job_id`. A repeated key and identical action return the same ID. Reusing a key with different arguments returns 409. Full queue returns 429. |
| `/api/v1/runtime-setup/tuning` | POST a saved or installed runtime `base` profile, or an unsaved full `plan`, to obtain an editable plan. Optional `name` and `settings` specify the new profile and its values. Submit the resulting plan to runtime setup save to register it. |
| `/api/v1/jobs/{id}/cancel` | POST an empty object to cancel a queued job or request cancellation of a fetching import. Returns 204 on acceptance. An active import remains fetching with `cancel=true` until the host confirms the outcome. Repeating an accepted cancellation is safe. Completed jobs and other active operations return 409. |
| `/api/v1/jobs/{id}/log` | GET the authenticated job record and up to 32 retained lifecycle events in order. Each event has a Unix timestamp in seconds, a role and a fixed event code. An unknown job returns 404. |
| `/api/v1/events` | GET authenticated SSE `changed` events. An event invalidates the last status read. Streams have bounded concurrency and reconnect. |
| `/metrics` | GET Prometheus text for an authenticated session or a viewer `Authorization: Bearer` token. Exports sample age and available real memory, power, saturation and runtime request counters. |
| `/healthz` | GET liveness only. The gateway and model have their own status. |

Actions are tagged objects. Examples include `{"action":"activate","profile":"daily-driver"}`, `{"action":"stage","profile":"daily-driver"}`, `{"action":"import","model":{"id":"model","revision":"<64-hex>"}}` and `{"action":"stop"}`. Other tags are `rollback` and `benchmark`. Use `{"action":"restart","profile":"daily-driver"}` to drain and recreate a ready workload with its current profile. If the named profile has changed by the time the restart runs, the job fails with `restart_profile_changed`. Terminal states are `succeeded`, `failed` and `cancelled`. Intermediate phases include fetching, preparing, draining, loading, readiness and benchmarking. Observe the backend's actual state before retrying a failed job.

Each real sample can include cumulative `request_counts` and an interval `request_window` with its duration in seconds. A null outcome indicates that the source or comparable sample is unavailable. Counters use the runtime's own observations and exclude gateway duplicates.

## Manifest version 1

- [Model artifacts](../schemas/model.v1.json) carry stable ID/revision, source and exact files with bytes, SHA-256 and role. Hub commits are 40 hex characters, revisions are 64 hex characters, and paths are canonical relative strings. Compatibility evidence is recorded per exact runtime revision. Local verification claims entered through the untrusted catalog are not shown as qualified hardware.
- [Runtime definitions](../schemas/runtime.v1.json) carry digest-pinned images, a fixed adapter type, compatible formats, target and typed integer parameters. The adapter owns the actual executable, device/mount class, port, readiness method and metrics mapping. The GGUF adapter delegates these choices to ai-box. Neither the browser form nor a runtime manifest can override host approval.
- [Deployment profiles](../schemas/profile.v1.json) bind both revisions, a named alias and a complete settings map. Checks beyond JSON Schema include total artifact size, distinct paths and compatibility records, parameter bounds/default order, required context, exact formats and role policies. Review the repository’s deployment examples.
- An operator may register model/runtime declarations using the same API/UI forms. For an existing adapter, an administrator approves the exact definition and allowed profile parameters out of band, with no console image rebuild. The simulated fourth-engine pattern uses [the example runtime](../fixtures/extension-runtime.json) and [sample model](../fixtures/extension-model.json). In simulation, only the mock adapter with `example.invalid` image names is executable.

A distinct production adapter is a reviewed change under the versioned, length-prefixed broker protocol in [host.rs](../src/host.rs). The host owns preparation, lifecycle, readiness and counters. The web process receives typed observations. The approved vLLM and Strata v1 mappings own their fixed launch executables, verified artifact formats, ROCm mounts, readiness and counters. See [the runtime contract](runtimes.md) for the exact layouts and releases. The reserved OpenAI manifest adapter remains preview-only.

The cancellable broker import uses one optional flag in the authenticated v1 request. Only that import connection can carry a cancellation byte. The broker keeps the serving channel open through a console disconnect. If the broker loses its serving channel, the supervisor stops the import process group while holding the serving download lock. An older broker or serving bridge rejects the new path before importing.
