"use strict";

const find = (selector) => document.querySelector(selector);
const byId = (id) => document.getElementById(id);
const endpoints = "/api/v1";
let status;
let catalog;
let events;
let pendingRefresh;
let catalogJobVersion;
let visibleJob;
let visibleTooltip;
const pages = new Set(["overview", "library", "runtimes", "customize", "run", "compare"]);
const errors = {
  invalid_credentials: "The access token was rejected.",
  unsupported_format: "This runtime cannot read the model’s artifact format.",
  unsupported_gguf_sidecars: "The llama.cpp adapter accepts one draft GGUF and one projector GGUF in an approved offline bundle.",
  known_incompatible: "The catalog records this pairing as incompatible.",
  runtime_unapproved: "The administrator has not approved this runtime revision.",
  unapproved_plan: "The administrator must approve this exact model, runtime, and profile before activation.",
  unapproved_model: "The administrator must approve this exact model before import.",
  hub_discovery_unavailable: "Hugging Face model discovery is not enabled for this deployment.",
  hub_metadata_failed: "Could not retrieve public model information from Hugging Face.",
  invalid_hub_repository: "Enter a repository as owner/name.",
  hub_file_unavailable: "The selected file is no longer available at that revision.",
  delete_model: "Delete model",
  model_deleting: "This revision has a pending deletion job.",
  model_in_use: "Stop the active model before deleting this revision.",
  model_busy: "Retry after the driver finishes its import or verification.",
  model_deletion_unavailable: "This deployment does not support model deletion in the console.",
  artifact_delete_failed: "The driver could not delete the model files. See the driver log for details.",
  artifact_delete_cleanup_failed: "The revision was unpublished, but some files could not be removed. Retry deletion to finish cleanup.",
  kubernetes_workload_exists: "Stop the workload and wait for the model volume to become idle.",
  kubernetes_model_delete_worker_failed: "The Kubernetes job could not finish deleting the model. Retry deletion or verify the files again.",
  model_delete_unapproved: "The Kubernetes driver needs an approval for this exact model revision before it can delete its files.",
  host_profile_unapproved: "The host administrator must approve this exact profile before activation.",
  import_required: "Verify the model artifacts in Library before staging this profile.",
  host_drain_failed_or_external_change: "The host could not confirm a safe drain. Check the gateway and serving account.",
  host_load_failed: "The runtime failed to load. Check the serving account’s inference journal.",
  podman_workload_failed: "The inference container exited before it was ready. Check its runtime logs and GPU configuration.",
  insufficient_memory_capacity: "This profile exceeds the host’s shared memory capacity, including the configured reserve. Choose a smaller model or context.",
  insufficient_memory_headroom: "Available memory before launch was below this profile’s requirement. Check host memory use and the job log for the rollback outcome.",
  readiness_identity_failed: "The runtime did not report the expected model identity before the deadline.",
  restoring_previous_profile: "Restoring the previous profile",
  previous_profile_restored: "The previous profile is serving again",
  reconciling_switch: "Checking the workload and serving identity after a controller restart",
  switch_target_verified_after_reconciliation: "The requested profile is verified and serving",
  interrupted_switch: "The controller could not finish the interrupted switch. Check the job log before retrying.",
  interrupted_switch_previous_restored: "The previous profile was verified after the interrupted switch.",
  switch_recovery_inspect_backend: "Check gateway admission, the backend ownership journal, and the runtime before requesting a new activation.",
  cancellation_requested: "Cancellation requested",
  job_not_cancellable: "This job can no longer be cancelled.",
  rollback_failed_inspect_host: "The switch failed and the previous profile could not be restored. Inspect the serving account.",
  benchmark_failed_or_busy: "The benchmark requires the approved backend to be ready and observably idle. See the serving journal if it fails again.",
  externally_managed_or_unhealthy: "The current service is outside console control or unhealthy. Inspect it on the host.",
  origin_mismatch: "The request origin did not match the configured console address.",
  invalid_artifact_manifest: "Check the artifact paths, sizes, hashes and revision against the manifest contract.",
  invalid_provider_image: "Enter a complete image reference with a tag or SHA-256 digest.",
  provider_image_lookup_failed: "Could not resolve this image tag. Check that it exists in the public registry and try again.",
  provider_image_registry_unsupported: "Tag lookup supports public GHCR and Docker Hub images. Enter a digest for other registries.",
  runtime_setup_unavailable: "This deployment needs the current controller and platform driver to save new runtime configurations.",
  runtime_plan_rejected: "The platform rejected this configuration. Use a project CI image or an image already trusted for this runtime and check the model and settings.",
  invalid_runtime_plan: "Check the model, runtime, and profile settings.",
  invalid_approval_policy: "A conflicting profile or revision already exists, or this installation has reached its profile limit.",
  runtime_plan_write_failed: "The platform could not store the configuration. Retry the save.",
  driver_unavailable: "The platform driver is unavailable.",
  podman_image_unavailable: "Podman could not pull the approved runtime image. Check that the image is available to the serving account.",
  immutable_revision: "The catalog already has different content for this revision or profile name.",
  invalid_settings: "Use settings within the selected runtime’s allowed ranges.",
  unsupported_tuning_option: "This provider revision does not support the selected tuning option.",
  quantized_value_cache_requires_flash_attention: "Set Flash Attention to On when using quantized value cache.",
  micro_batch_exceeds_batch: "Microbatch size must fit within batch size.",
  mtp_draft_required: "Turning on MTP requires the model’s compatible draft pack.",
  restart_profile_changed: "The selected profile is no longer the ready workload. Refresh its status and try again.",
  operation_failed: "The request could not be completed."
};

function node(tag, value, className) {
  const element = document.createElement(tag);
  if (value !== undefined) element.textContent = value;
  if (className) element.className = className;
  return element;
}

function action(label, run, primary = false) {
  const button = node("button", label, primary ? "primary" : "");
  button.type = "button";
  button.addEventListener("click", async () => {
    button.disabled = true;
    try { await run(); } catch (error) { feedback(explain(error.message)); }
    finally { button.disabled = false; }
  });
  return button;
}

function showTooltip(tooltip) {
  if (visibleTooltip) visibleTooltip.hidden = true;
  if (tooltip) tooltip.hidden = false;
  visibleTooltip = tooltip;
}

function addHelpTooltip(control, described, id, label, explanation) {
  const help = node("button", "?", "help-button");
  help.type = "button";
  help.setAttribute("aria-label", label);
  const tooltip = node("span", explanation, "help-tooltip");
  tooltip.id = id;
  tooltip.hidden = true;
  tooltip.setAttribute("role", "tooltip");
  described.setAttribute("aria-describedby", id);
  help.setAttribute("aria-describedby", id);
  control.append(help, tooltip);
  const show = () => showTooltip(tooltip);
  const hide = () => {
    if (visibleTooltip === tooltip) showTooltip();
  };
  control.addEventListener("pointerenter", (event) => { if (event.pointerType !== "touch") show(); });
  control.addEventListener("pointerleave", (event) => {
    if (event.pointerType !== "touch" && !control.querySelector(":focus-visible")) hide();
  });
  control.addEventListener("focusin", (event) => { if (event.target.matches(":focus-visible")) show(); });
  control.addEventListener("focusout", (event) => {
    if (!control.contains(event.relatedTarget) && !control.matches(":hover")) hide();
  });
  help.addEventListener("click", show);
}

function verificationControl(button, id, explanation) {
  const control = node("span", undefined, "help-control");
  control.append(button);
  addHelpTooltip(control, button, id, "What does verification check?", explanation);
  return control;
}

document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && visibleTooltip) showTooltip();
});
document.addEventListener("pointerdown", (event) => {
  if (visibleTooltip && !visibleTooltip.parentElement.contains(event.target)) {
    showTooltip();
  }
});

function explain(code) { return errors[code] || String(code || "Unavailable").replaceAll("_", " "); }
function ref(value) { return value ? value.id + "@" + value.revision : ""; }
function number(value, unit = "") { return value == null ? "Unavailable" : new Intl.NumberFormat(undefined, {maximumFractionDigits: 2}).format(value) + unit; }
function size(value) {
  if (value == null) return "Unavailable";
  if (value >= 1024 ** 3) return number(value / 1024 ** 3, " GiB");
  if (value >= 1024 ** 2) return number(value / 1024 ** 2, " MiB");
  return number(value, " B");
}

function latency(value) {
  if (!value) return "Unavailable";
  return number(value.milliseconds, " ms") + " mean · " + number(value.samples) +
    (value.samples === 1 ? " sample · " : " samples · ") + number(value.window_seconds, " s");
}

async function request(path, body, key) {
  const options = {headers: {}};
  if (body !== undefined) {
    options.method = "POST";
    options.headers["Content-Type"] = "application/json";
    options.body = JSON.stringify(body);
  }
  if (key) options.headers["Idempotency-Key"] = key;
  const reply = await fetch(path, options);
  if (reply.status === 204) return null;
  const payload = (reply.headers.get("content-type") || "").includes("application/json") ? await reply.json() : {};
  if (!reply.ok) throw new Error(payload.error || "operation_failed");
  return payload;
}

function feedback(value, jobId) {
  const target = byId("feedback");
  visibleJob = jobId;
  target.hidden = !value;
  target.textContent = value;
}

async function submitJob(kind, details = {}) {
  const random = Array.from(crypto.getRandomValues(new Uint8Array(16)), (value) => value.toString(16).padStart(2, "0")).join("");
  const result = await request(endpoints + "/jobs", {action: kind, ...details}, random);
  feedback("Job " + result.job_id + " queued.", result.job_id);
  await refreshStatus();
  if (kind === "import" || kind === "delete_model") await refreshCatalog();
}

function stat(label, value, card = false) {
  const row = node("div", undefined, card ? "metric" : "");
  row.append(node("dt", label), node("dd", value));
  return row;
}

function displayPage() {
  const hash = location.hash.slice(1) || "overview";
  const page = pages.has(hash) ? hash : "overview";
  for (const id of pages) byId(id).hidden = id !== page;
  for (const link of document.querySelectorAll("nav a")) {
    if (link.hash === "#" + page) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  if (page === "overview") chart();
  if (page === "customize") renderTuning();
  if (hash === "jobs") byId("jobs").scrollIntoView();
}

async function openJobLog(id) {
  const dialog = byId("job-log");
  const body = byId("job-log-body");
  byId("job-log-title").textContent = "Job " + id + " log";
  body.replaceChildren(node("p", "Loading…"));
  dialog.showModal();
  try {
    const {job, events: entries} = await request(endpoints + "/jobs/" + id + "/log");
    if (!dialog.open || byId("job-log-title").textContent !== "Job " + id + " log") return;
    const list = node("ol");
    for (const entry of entries) {
      const item = node("li");
      const time = new Date(entry.timestamp * 1000);
      const timestamp = node("time", time.toLocaleString());
      timestamp.dateTime = time.toISOString();
      item.append(timestamp, " · " + explain(entry.event));
      list.append(item);
    }
    body.replaceChildren(
      node("p", job.error ? explain(job.error) : explain(job.phase)),
      entries.length ? list : node("p", "Job events are no longer available.")
    );
  } catch (error) {
    if (dialog.open && byId("job-log-title").textContent === "Job " + id + " log") {
      body.replaceChildren(node("p", explain(error.message)));
    }
  }
}

function chart() {
  const canvas = byId("chart");
  const width = canvas.clientWidth;
  if (!width) return;
  const height = canvas.clientHeight;
  const density = window.devicePixelRatio || 1;
  canvas.width = width * density;
  canvas.height = height * density;
  const context = canvas.getContext("2d");
  context.scale(density, density);
  const history = status?.history || [];
  const end = history.at(-1)?.timestamp || 0;
  const start = end - 1190;
  const usable = history.filter((sample) => !sample.simulated && sample.soc_watts != null && sample.timestamp >= start);
  byId("chart-empty").hidden = usable.length > 0;
  byId("chart-empty").textContent = "No available SoC power samples in this window.";
  byId("chart-caption").textContent = usable.length ? "Last 20 min · " + usable.length + " samples · watts" : "Last 20 min · watts";
  if (!usable.length) return;
  const max = Math.max(10, Math.ceil(Math.max(...usable.map((sample) => sample.soc_watts)) / 10) * 10);
  const x = (time) => 42 + (width - 56) * (time - start) / (end - start);
  const y = (watts) => 12 + (height - 28) * (1 - watts / max);
  context.font = "12px system-ui";
  context.fillStyle = "#aab9c9";
  for (const value of [0, max / 2, max]) {
    context.strokeStyle = "#2c3847";
    context.beginPath(); context.moveTo(42, y(value)); context.lineTo(width - 14, y(value)); context.stroke();
    context.fillText(String(value), 6, y(value) + 4);
  }
  context.strokeStyle = "#67e5bd";
  context.fillStyle = "#67e5bd";
  context.lineWidth = 2;
  let previous;
  for (const sample of usable) {
    const point = [x(sample.timestamp), y(sample.soc_watts)];
    if (previous && sample.timestamp - previous.timestamp <= 25) {
      context.beginPath(); context.moveTo(x(previous.timestamp), y(previous.soc_watts)); context.lineTo(...point); context.stroke();
    }
    context.fillRect(point[0]-1, point[1]-1, 2, 2);
    previous = sample;
  }
}

function updateStatus() {
  const {deployment, active_profile: profile, history, jobs} = status;
  const operator = status.role === "operator";
  document.querySelectorAll(".operator").forEach((element) => { element.hidden = !operator; });
  byId("hub-panel").hidden = !operator || !catalog?.hub_discovery;
  byId("role").textContent = status.role;
  byId("mode").textContent = status.simulated ? "Simulation" : "Host-connected";
  byId("mode").className = "badge" + (status.simulated ? " warn" : "");
  const last = history.at(-1);
  const age = last ? Math.max(0, status.now - last.timestamp) : null;
  const current = age != null && age <= 30 ? last : null;
  const runtimeSample = profile && current?.active_profile === profile.id ? current : null;
  const runtime = profile && catalog?.runtimes.find(({manifest}) => ref(manifest.reference) === ref(profile.runtime))?.manifest;
  const model = profile && catalog?.models.find((entry) => ref(entry.reference) === ref(profile.model));
  byId("active").textContent = profile ? profile.id : "No confirmed active profile";
  byId("identity").textContent = profile ? (model?.name || profile.model.id) + " · " + (runtime?.name || profile.runtime.id) + (runtime ? " " + runtime.version : "") : "";
  const readiness = (current?.backend_status === "driver_unavailable" ? current : profile ? runtimeSample : current)?.backend_status
    || (current ? "awaiting runtime sample" : last ? "stale" : "awaiting sample");
  byId("ready").textContent = explain(readiness);
  byId("ready").className = "badge" + (readiness === "ready" ? " ok" : readiness === "inactive" ? "" : " warn");
  byId("deployment-info").replaceChildren(
    stat("API alias", profile?.alias || "Unavailable"), stat("Context", number(profile?.settings.context," tokens")),
    stat("Uptime", number(runtimeSample?.uptime_seconds," s")), stat("Gateway", current?.gateway_available == null ? "Unavailable" : current.gateway_available ? "Reachable" : "Unreachable"),
    stat("Desired profile", deployment.desired || "None"), stat("Last working profile", deployment.last_good || "None")
  );
  byId("failure").hidden = !deployment.last_failure;
  byId("failure-message").textContent = explain(deployment.last_failure);
  const failureJob = jobs.find((job) => deployment.last_failure && job.error === deployment.last_failure &&
    ["activate", "restart", "stop", "rollback"].includes(job.action.action));
  byId("failure-log").hidden = !failureJob;
  byId("failure-log").onclick = failureJob ? () => openJobLog(failureJob.id) : null;
  byId("metrics").replaceChildren(
    stat("Active requests", number(runtimeSample?.active_requests), true), stat("Queued requests", number(runtimeSample?.queued_requests), true),
    stat("Aggregate generation", number(runtimeSample?.decode_tokens_per_second, " tok/s"), true), stat("Aggregate prompt processing", number(runtimeSample?.prompt_tokens_per_second, " tok/s"), true),
    stat("Mean TTFT", latency(runtimeSample?.timings?.first_token?.recent), true), stat("Host memory available", size(current?.host_available_bytes), true),
    stat("Runtime cgroup memory", size(runtimeSample?.runtime_memory_bytes), true), stat("SoC power", number(current?.soc_watts, " W"), true)
  );
  const requestWindow = runtimeSample?.request_window;
  const requests = (key) => number(requestWindow?.counts[key],
    requestWindow ? " in " + requestWindow.seconds + " s" : "");
  byId("health-details").replaceChildren(
    stat("Mean inter-token latency", latency(runtimeSample?.timings?.inter_token?.recent)),
    stat("Mean end-to-end latency", latency(runtimeSample?.timings?.end_to_end?.recent)),
    stat("Requests finished", requests("finished")),
    stat("Requests completed", requests("completed")),
    stat("Request errors", requests("failed")),
    stat("Requests cancelled", requests("cancelled")),
    stat("Host memory stalls · 10 s", number(current?.host_memory_pressure_percent, "%")),
    stat("Service cgroup OOM kills", number(runtimeSample?.service_oom_kills)),
    stat("GPU busy", number(current?.gpu_busy_percent, "%")),
    stat("GPU temperature", number(current?.gpu_temperature_celsius, " °C")),
    stat("KV cache occupied", number(runtimeSample?.kv_cache_fraction == null ? null : 100 * runtimeSample.kv_cache_fraction, "%"))
  );
  byId("sample-age").textContent = age == null ? "Awaiting sample" : number(age, " s ago") + (current ? "" : " · stale") + (current?.power_sensor ? " · " + current.power_sensor : "");
  byId("disk").textContent = "Disk available · " + size(current?.disk_available_bytes);
  const items = jobs.map((job) => {
    const row = node("article", undefined, "row");
    const main = node("div");
    main.append(node("strong", "#" + job.id + " · " + explain(job.action.action) + (job.action.profile ? " · " + job.action.profile : "")),
      node("p", job.error ? explain(job.error) : new Date(job.updated * 1000).toLocaleString()));
    const controls = node("div", undefined, "actions");
    controls.append(node("span", job.phase === "fetching" && job.cancel ? "Cancelling…" : explain(job.phase), "badge" + (job.phase === "failed" ? " warn" : job.phase === "succeeded" ? " ok" : "")));
    if (["failed", "cancelled"].includes(job.phase)) controls.append(action("View job log", () => openJobLog(job.id)));
    if (operator && !job.cancel && ["queued", "fetching"].includes(job.phase)) controls.append(action("Cancel", async () => { await request(endpoints + "/jobs/" + job.id + "/cancel", {}); await refreshStatus(); }));
    row.append(main, controls);
    return row;
  });
  byId("job-list").replaceChildren(...(items.length ? items : [node("p","No jobs yet.","muted")]));
  const reported = jobs.find((job) => job.id === visibleJob);
  if (reported) feedback("Job " + reported.id + " · " + (reported.error ? explain(reported.error) : explain(reported.phase)), reported.id);
  updateBenchmarks(status.benchmarks);
  if (catalog) {
    if (location.hash === "#customize" && !tuningEditor && tuningSource !== tuningSelection()) renderTuning();
    else updateTuningStatus();
  }
  chart();
}

function updateBenchmarks(results) {
  const target = byId("benchmark-results");
  if (!results.length) {
    target.replaceChildren(node("p", "No benchmark runs recorded.", "muted"));
    return;
  }
  const rows = [
    ["Profile", (entry) => entry.profile],
    ["Run conditions", (entry) => (entry.simulated ? "Simulation · " : "") + entry.workload + " · " + (entry.warm ? "warm" : "cold") + " · concurrency " + entry.concurrency + (entry.simulated ? "" : " · concurrent host work may be present")],
    ["Model revision", (entry) => entry.model_revision], ["Artifact SHA-256", (entry) => entry.artifact_digests.join(", ")],
    ["Runtime image", (entry) => entry.runtime_image], ["Tokenizer", (entry) => entry.tokenizer],
    ["Context", (entry) => number(entry.context, " tokens")], ["Prompt", (entry) => number(entry.prompt_tokens, " tokens")],
    ["Output", (entry) => number(entry.output_tokens, " tokens")], ["Prefill", (entry) => number(entry.prefill_tokens_per_second, " tok/s")],
    ["Per-request decode", (entry) => number(entry.decode_tokens_per_second, " tok/s")],
    ["TTFT", (entry) => number(entry.ttft_ms, " ms")], ["End-to-end latency", (entry) => number(entry.elapsed_ms, " ms")],
    ["Runtime memory", (entry) => size(entry.runtime_memory_bytes)], ["Average SoC power", (entry) => number(entry.avg_soc_watts, " W")],
    ["Energy", (entry) => number(entry.energy?.joules, " J") + " / " + (entry.energy ? entry.energy.watt_hours.toFixed(3) + " Wh" : "Unavailable")],
    ["Energy per output token", (entry) => number(entry.energy?.joules_per_output_token, " J/token")],
    ["Power coverage", (entry) => number(entry.energy?.coverage == null ? null : 100 * entry.energy.coverage, "%")]
  ];
  const table = node("table");
  const header = node("thead");
  const headings = node("tr");
  headings.append(node("th","Measure"), ...results.map((entry) => node("th",new Date(entry.timestamp * 1000).toLocaleString())));
  header.append(headings);
  const body = node("tbody");
  for (const [label, format] of rows) {
    const row = node("tr");
    const heading = node("th", label);
    heading.scope = "row";
    row.append(heading, ...results.map((entry) => node("td", format(entry))));
    body.append(row);
  }
  table.append(header, body);
  const signatures = new Set(results.map((entry) => [entry.tokenizer, entry.warm, entry.concurrency, entry.workload, entry.context, entry.simulated].join("|")));
  if (signatures.size > 1) target.replaceChildren(node("p", "Tokenizers or run conditions differ across these results.", "feedback"), table);
  else target.replaceChildren(table);
}

function option(label, value) {
  const element = node("option",label);
  element.value = value;
  return element;
}

const profileForm = byId("profile-form");
const runtimePlanForm = byId("runtime-plan");
const runtimePairForm = byId("runtime-pair");
const runtimePresetForms = document.querySelectorAll("[data-runtime-preset]");
let runtimePlan;
let runtimeCheck;
let hubSelection;
let hubSearchSequence = 0;
byId("hub-form").elements.repo.addEventListener("input", () => {
  hubSearchSequence++;
  hubSelection = null;
  byId("hub-results").hidden = true;
});
byId("hub-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const sequence = ++hubSearchSequence;
  hubSelection = null;
  byId("hub-results").hidden = true;
  const output = byId("hub-feedback");
  output.textContent = "Looking up files…";
  try {
    const result = await request(endpoints + "/hub/search", {repo: event.currentTarget.elements.repo.value.trim()});
    if (sequence !== hubSearchSequence) return;
    if (!result.files.length) { output.textContent = "No supported complete GGUF models were found."; return; }
    hubSelection = result;
    byId("hub-file").replaceChildren(...result.files.map((file) => option(file.path + " · " + size(file.bytes) + (file.shards.length > 1 ? " · " + file.shards.length + " shards" : ""), file.path)));
    byId("hub-results").hidden = false;
    output.textContent = "Choose a file. The download is pinned and verified; model compatibility is not guaranteed.";
  } catch (error) { if (sequence === hubSearchSequence) output.textContent = explain(error.message); }
});
const hubAdd = byId("hub-add");
byId("hub-results").append(verificationControl(hubAdd, "hub-verification-tooltip",
  "Strix pins the selected Hugging Face revision, then checks each downloaded file’s size and SHA-256 checksum against the values published by Hugging Face. It checks every shard of a split model."));
hubAdd.addEventListener("click", async (event) => {
  if (!hubSelection) return;
  const button = event.currentTarget;
  button.disabled = true;
  const output = byId("hub-feedback");
  try {
    const result = await request(endpoints + "/hub/models", {repo: hubSelection.repo, commit: hubSelection.commit, path: byId("hub-file").value});
    await refreshCatalog();
    await submitJob("import", {model: result.model});
    output.textContent = "Download queued. When it finishes, activate profile " + result.profile + " in Run a model.";
  } catch (error) { output.textContent = explain(error.message); }
  finally { button.disabled = false; }
});
function selections() {
  const model = catalog?.models.find((entry) => ref(entry.reference) === profileForm.elements.model.value);
  const runtime = catalog?.runtimes.find(({manifest}) => ref(manifest.reference) === profileForm.elements.runtime.value);
  return {model, runtime};
}

function updatePairing() {
  const {model, runtime} = selections();
  byId("approval").textContent = runtime ? (runtime.approved ? "Approved runtime" : "Approval required") : "";
  const declared = model?.compatibility.find((pair) => ref(pair.runtime) === ref(runtime?.manifest.reference));
  const labels = runtime?.manifest.capabilities.map(explain).join(", ");
  byId("pairing").textContent = !runtime || !model ? "Choose a model and runtime." :
    !runtime.manifest.formats.includes(model.format) ? explain("unsupported_format") :
    (declared ? explain(declared.evidence) + " · " + declared.detail : "Compatibility unknown") + (labels ? " · " + labels : "");
}

function parameterControls(parameters, values) {
  const labels = {context: "Context (tokens)", memory_gib: "Memory limit (GiB)", parallel: "Inference slots"};
  return Object.entries(parameters).map(([key, parameter]) => {
    const label = node("label", parameter.label === key ? labels[key] || key : parameter.label);
    const input = node("input");
    Object.assign(input, {name:key, type:"number", required:true, min:parameter.min, max:parameter.max, step:1,
      value:values.get(key) ?? parameter.default});
    input.dataset.parameter = key;
    label.append(input);
    return {key, label};
  });
}

function settings() {
  const previous = new Map(Array.from(profileForm.querySelectorAll("[data-parameter]"), (input) => [input.name,input.value]));
  const {runtime} = selections();
  const controls = parameterControls(runtime?.manifest.parameters || {}, previous);
  byId("runtime-context").replaceChildren(...controls.filter(({key}) => key === "context").map(({label}) => label));
  byId("parameters").replaceChildren(...controls.filter(({key}) => key !== "context").map(({label}) => label));
  byId("advanced").hidden = controls.length <= 1;
  updatePairing();
}

function setConfigOptions(field, entries) {
  const value = field.value;
  field.replaceChildren(option("Choose " + field.name, ""), ...entries);
  if (Array.from(field.options).some((entry) => entry.value === value)) field.value = value;
}

function renderRuntimeCatalog() {
  const cards = catalog.runtimes.map(({approved, manifest}) => {
    const card = node("article", undefined, "panel");
    const heading = node("div", undefined, "section-heading");
    heading.append(node("h2", manifest.name), node("span", approved ? "Configured" : "Approval required", approved ? "badge ok" : "badge"));
    const details = node("dl", undefined, "details");
    details.append(stat("Version", manifest.version), stat("Adapter", explain(manifest.adapter)),
      stat("Target", manifest.target), stat("Image", manifest.image));
    card.append(heading, details);
    return card;
  });
  byId("runtime-list").replaceChildren(...(cards.length ? cards : [node("p", "No runtimes in the catalog.", "muted")]));
  setConfigOptions(runtimePairForm.elements.model, catalog.models.map((model) => option(model.name, ref(model.reference))));
  setConfigOptions(runtimePairForm.elements.runtime, catalog.runtimes.map(({manifest}) => option(manifest.name, ref(manifest.reference))));
  setConfigOptions(byId("llama-preset").elements.model, catalog.models.filter((model) => model.format === "gguf")
    .map((model) => option(model.name, ref(model.reference))));
  for (const form of runtimePresetForms) {
    const input = form.elements.image;
    const defaultImage = catalog.runtime_image_defaults?.[form.dataset.runtimeAdapter] || "";
    if (!input.defaultValue) {
      input.defaultValue = defaultImage;
      if (!input.value) input.value = defaultImage;
    }
  }
}

function planSettings(form) {
  return Object.fromEntries(Array.from(form.querySelectorAll("[data-parameter]"),
    (input) => [input.name, Number(input.value)]));
}

function setRuntimeCheck(check) {
  runtimeCheck = check;
  const output = byId("runtime-plan-status");
  output.replaceChildren();
  if (check) {
    output.append(
      stat("Configuration", check.profile_saved && check.driver_approved ? "Saved" :
        check.can_save ? "Ready to save" : explain(check.save_error)),
      stat("Model", check.model_verified ? "Verified" : "Import required"),
    );
  }
  runtimePlanForm.querySelector('[value="save"]').disabled = check?.can_save === false;
}

function openRuntimePlan(plan) {
  runtimePlan = plan;
  runtimePlanForm.elements.id.value = plan.profile.id;
  runtimePlanForm.elements.alias.value = plan.profile.alias;
  runtimePlanForm.elements.image.value = catalog.runtime_image_defaults?.[plan.runtime.adapter] || plan.runtime.image;
  byId("runtime-plan-pair").textContent = plan.model.name + " · " + plan.runtime.name + " · " + plan.runtime.image;
  byId("runtime-plan-settings").replaceChildren(...parameterControls(
    plan.runtime.parameters, new Map(Object.entries(plan.profile.settings))
  ).map(({label}) => label));
  byId("runtime-feedback").textContent = "";
  setRuntimeCheck(null);
  runtimePlanForm.hidden = false;
}

function currentRuntimePlan() {
  return {
    ...runtimePlan,
    profile: {
      ...runtimePlan.profile,
      id: runtimePlanForm.elements.id.value,
      alias: runtimePlanForm.elements.alias.value,
      settings: planSettings(runtimePlanForm)
    }
  };
}

function downloadApproval(plan) {
  const contents = new Blob([JSON.stringify({plans: [plan]}, null, 2) + "\n"], {type: "application/json"});
  const url = URL.createObjectURL(contents);
  const link = node("a");
  link.href = url;
  link.download = plan.profile.id + ".approval.json";
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 0);
}

for (const form of runtimePresetForms) {
  const tuning = form.elements.tuning;
  if (tuning) {
    addHelpTooltip(tuning.closest(".help-control"), tuning, form.id + "-tuning-help", "What does advanced tuning mean?",
      "Check this for the current project-built Strata image or another image with the same tuning support. This tells Strix to offer extra settings such as KV cache precision when you choose Edit settings in Customize. Leave it unchecked for older images that lack this support.");
  }
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const button = event.submitter;
    if (button) button.disabled = true;
    try {
      const fields = form.elements;
      const input = {image: fields.image.value.trim()};
      if (fields.tuning) input.tuning = fields.tuning.checked;
      if (fields.model) input.model = catalog.models.find((model) => ref(model.reference) === fields.model.value)?.reference;
      openRuntimePlan(await request(endpoints + "/runtime-setup/" + form.dataset.runtimePreset, input));
      runtimePlanForm.querySelector("h2").focus();
    } catch (error) { byId("runtime-feedback").textContent = explain(error.message); }
    finally { if (button) button.disabled = false; }
  });
}

runtimePairForm.addEventListener("submit", (event) => {
  event.preventDefault();
  const model = catalog.models.find((entry) => ref(entry.reference) === runtimePairForm.elements.model.value);
  const runtime = catalog.runtimes.find(({manifest}) => ref(manifest.reference) === runtimePairForm.elements.runtime.value)?.manifest;
  if (!model || !runtime) return;
  openRuntimePlan({model, runtime, profile: {
    schema: 1, id: "", alias: "", model: model.reference, runtime: runtime.reference, settings: {}
  }});
});

async function loadRuntimeBundle(event) {
  const input = event.currentTarget;
  const file = input.files[0];
  input.value = "";
  if (!file) return;
  try {
    if (file.size > 55_000) throw new Error("Select an approval JSON file under 55 KB.");
    const raw = JSON.parse(await file.text());
    if (!Array.isArray(raw?.plans) || raw.plans.length !== 1) throw new Error("Load approval JSON containing one plan.");
    let [plan] = raw.plans;
    if (input.dataset.runtimeBundle && plan?.runtime?.adapter !== input.dataset.runtimeBundle) {
      throw new Error("Choose the approval.json from your prepared Qwen3.8 Flash Next bundle.");
    }
    if (!plan?.runtime?.image?.includes("@sha256:")) {
      plan = await request(endpoints + "/runtime-setup/image", {plan, image:plan?.runtime?.image});
    }
    const check = await request(endpoints + "/runtime-setup/check", plan);
    openRuntimePlan(plan);
    setRuntimeCheck(check);
    runtimePlanForm.querySelector("h2").focus();
  } catch (error) { byId("runtime-feedback").textContent = explain(error.message); }
}

document.querySelectorAll("[data-runtime-bundle]").forEach((input) => {
  input.addEventListener("change", loadRuntimeBundle);
});

runtimePlanForm.addEventListener("input", (event) => {
  if (event.target.name !== "image") setRuntimeCheck(null);
});
runtimePlanForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  const button = event.submitter;
  const step = button?.value || "check";
  const output = byId("runtime-feedback");
  const plan = currentRuntimePlan();
  output.textContent = "";
  if (button) button.disabled = true;
  try {
    if (step === "image") {
      const image = runtimePlanForm.elements.image.value.trim();
      const updated = await request(endpoints + "/runtime-setup/image", {plan, image});
      if (JSON.stringify(currentRuntimePlan()) === JSON.stringify(plan)) openRuntimePlan(updated);
      return;
    }
    if (step === "customize") {
      tuningSetup = plan;
      openTuning("future", "@draft");
      await editTuning();
      return;
    }
    if (step === "save") {
      await request(endpoints + "/runtime-setup/save", plan);
      await refreshCatalog();
      output.textContent = "Profile saved. Open Library to verify and import the model, then activate it in Run a model.";
    }
    const check = await request(endpoints + "/runtime-setup/check", plan);
    if (!runtimePlan || JSON.stringify(currentRuntimePlan()) !== JSON.stringify(plan)) return;
    setRuntimeCheck(check);
    if (step === "export") downloadApproval(plan);
  } catch (error) { output.textContent = explain(error.message); }
  finally {
    if (button) button.disabled = step === "save" && runtimeCheck?.can_save === false;
  }
});

const tuningForm = byId("tuning-form");
const tuningFeedback = byId("tuning-feedback");
let tuningDraft;
let tuningEditor;
let tuningSetup;
let tuningSource;
let tuningBusy = false;

function tuningProfiles() {
  const published = [...(catalog?.tuning_profiles || []), ...(catalog?.profiles || [])];
  return [...new Map(published.map((profile) => [profile.id, profile])).values()];
}

function tuningContext() {
  const profiles = tuningProfiles();
  const future = tuningForm.elements.target.value === "future";
  const selectedId = tuningForm.elements.profile.value;
  const setup = future && selectedId === "@draft" ? tuningSetup : undefined;
  const base = future ? (setup?.profile || profiles.find((profile) => profile.id === selectedId)) : status?.active_profile;
  const model = setup?.model || catalog?.models.find((model) => ref(model.reference) === ref(base?.model));
  const runtime = setup?.runtime || catalog?.runtimes.find(({manifest}) => ref(manifest.reference) === ref(base?.runtime))?.manifest;
  const candidates = base && !setup ? [base] : [];
  if (base && future && !setup) {
    candidates.push(...profiles.filter((profile) => profile.id !== base.id && ref(profile.model) === ref(base.model) &&
      ref(profile.runtime) === ref(base.runtime) && profile.alias === base.alias));
  }
  const selected = candidates.find((profile) => Object.entries(profile.settings).every(([key, value]) => tuningDraft?.[key] === value));
  return {base, model, runtime, candidates, selected, future, setup};
}

function tuningSelection() {
  return tuningForm.elements.target.value === "running" ? "running:" + (status?.active_profile?.id || "") :
    "future:" + tuningForm.elements.profile.value;
}

function openTuning(target, profile) {
  tuningEditor = undefined;
  tuningSource = undefined;
  tuningFeedback.textContent = "";
  tuningForm.elements.target.value = target;
  renderTuning(profile);
  location.hash = "customize";
}

function runtimeOptions(runtime) {
  if (!runtime || catalog?.runtime_options?.schema !== 1) return [];
  return catalog.runtime_options.options.filter(({adapters, key}) => adapters.includes(runtime.adapter) &&
    Object.hasOwn(runtime.parameters, key));
}

function tuningValue(definition, value) {
  const choice = definition?.choices?.find((item) => item.value === value);
  return choice?.label ?? number(value, definition?.unit === "%" ? "%" : definition?.unit ? " " + definition.unit : "");
}

function updateTuningStatus() {
  const active = status?.active_profile;
  const runtime = catalog.runtimes.find(({manifest}) => ref(manifest.reference) === ref(active?.runtime))?.manifest;
  const definitions = new Map(runtimeOptions(runtime).map((definition) => [definition.key, definition]));
  const values = byId("tuning-active-values");
  byId("tuning-active").textContent = active ? `${active.id} · ${runtime?.name || active.runtime.id}` : "No active profile.";
  values.hidden = !active;
  values.replaceChildren(...Object.entries(active?.settings || {}).map(([key, value]) => {
    const definition = definitions.get(key);
    return stat(definition?.label || runtime?.parameters[key]?.label || key, tuningValue(definition, value));
  }));

  const pending = status?.jobs.some((job) => ["activate", "restart", "stop", "rollback"].includes(job.action.action) &&
    !["succeeded", "failed", "cancelled"].includes(job.phase));
  const operator = status?.role === "operator";
  const ready = byId("ready").classList.contains("ok");
  byId("restart-runtime").disabled = !operator || tuningBusy || pending || !ready || !active;

  const {base, model, runtime: chosenRuntime, selected, future, setup} = tuningContext();
  const imported = model && catalog.imports.includes(ref(model.reference));
  const alreadyActive = ready && selected && selected.id === active?.id;
  const runningChanged = tuningEditor && !future && tuningEditor.active !== active?.id;
  const sourceProfile = tuningEditor ? (tuningEditor.input.base || tuningEditor.input.plan.profile) : base;
  const sourceModel = tuningEditor?.plan.model || model;
  const sourceRuntime = tuningEditor?.plan.runtime || chosenRuntime;
  byId("tuning-target").textContent = sourceProfile ?
    [sourceProfile.id, sourceModel?.name, sourceRuntime?.name].filter(Boolean).join(" · ") : "";
  const summary = runningChanged ? "The running profile changed. Cancel editing to load its settings." :
    tuningEditor ? (future ? "Save these settings for a future run." : "Save these settings as a new profile and restart inference.") :
    !base ? (future ? "Choose a saved profile or start a configuration in Runtimes." : "Start a profile or choose Future profile to prepare one.") :
    setup ? "Edit and save this runtime configuration before running it." :
    !future ? "Edit the settings for the running profile." :
    !imported ? "Verify and import this model in Library before applying a configuration." :
    !selected ? "Choose an approved combination of settings." :
    alreadyActive ? "This configuration is active." : `Activate ${selected.id} when you are ready to run it.`;
  byId("tuning-summary").textContent = summary;
  const apply = byId("tuning-apply");
  apply.hidden = future ? !!tuningEditor || !!setup : !tuningEditor;
  apply.textContent = future ? "Activate profile" : "Save and restart";
  apply.disabled = apply.hidden || !operator || tuningBusy || pending || !imported ||
    (future ? !selected || alreadyActive : runningChanged || !ready);
  tuningForm.elements.target.disabled = !!tuningEditor || tuningBusy;
  tuningForm.elements.profile.disabled = !!tuningEditor || tuningBusy;
  byId("tuning-defaults").hidden = !tuningEditor;
  byId("tuning-defaults").disabled = !operator || !tuningEditor || tuningBusy;
  byId("tuning-edit").textContent = tuningEditor ? "Cancel editing" : "Edit settings";
  byId("tuning-edit").disabled = !operator || tuningBusy || (!tuningEditor && (!base || !model || !chosenRuntime));
  byId("tuning-save").hidden = !future || !tuningEditor;
  byId("tuning-save").disabled = !operator || byId("tuning-save").hidden || tuningBusy;
  byId("tuning-name-label").hidden = !tuningEditor;
  tuningForm.elements.draft_name.disabled = !tuningEditor;
  tuningForm.elements.draft_name.required = !!tuningEditor;
  tuningForm.elements.variant.value = selected?.id || "";
}

function tuningControl(definition, parameter, model, candidates) {
  const {key, label, control, help, requires} = definition;
  const stops = candidates ? [...new Set(candidates.map((profile) => profile.settings[key]))].sort((a, b) => a - b) : null;
  const allowed = (value) => stops ? stops.includes(value) : value >= parameter.min && value <= parameter.max;
  const needsDraft = requires === "draft" && !model.files.some((file) => file.role === "draft");
  const disabled = (stops ? stops.length < 2 : parameter.min === parameter.max) || needsDraft;
  const field = node("fieldset", undefined, "tuning-control");
  const details = node("p", help, "muted");
  details.id = "tuning-help-" + key;
  field.append(node("legend", label));
  const listen = (input, read) => {
    input.setAttribute("aria-describedby", details.id);
    input.addEventListener("input", () => {
      tuningDraft[key] = read();
      updateTuningStatus();
    });
  };
  if (control === "range") {
    const row = node("div", undefined, "tuning-range");
    const slider = node("input");
    const input = node("input");
    // Slider indices represent the approved stops, which can be unevenly spaced.
    const setSlider = (stop) => {
      slider.value = stop;
      slider.setAttribute("aria-valuetext", tuningValue(definition, stops ? stops[stop] : stop));
    };
    Object.assign(slider, {type:"range", min:stops ? 0 : parameter.min, max:stops ? stops.length - 1 : parameter.max, step:1, disabled});
    Object.assign(input, {type:"number", min:parameter.min, max:parameter.max, step:1, disabled, value:tuningDraft[key] ?? "", required:true});
    slider.setAttribute("aria-label", label + " slider");
    input.setAttribute("aria-label", label + (definition.unit ? " (" + definition.unit + ")" : ""));
    setSlider(stops ? Math.max(0, stops.indexOf(tuningDraft[key])) : tuningDraft[key] ?? parameter.default);
    listen(slider, () => {
      setSlider(slider.valueAsNumber);
      input.value = stops ? stops[slider.valueAsNumber] : slider.valueAsNumber;
      return input.valueAsNumber;
    });
    listen(input, () => {
      if (allowed(input.valueAsNumber)) setSlider(stops ? stops.indexOf(input.valueAsNumber) : input.valueAsNumber);
      return Number.isNaN(input.valueAsNumber) ? null : input.valueAsNumber;
    });
    row.append(slider, input);
    field.append(row);
  } else if (control === "switch") {
    const caption = node("label", undefined, "tuning-switch");
    const input = node("input");
    const text = node("span", tuningValue(definition, tuningDraft[key]));
    Object.assign(input, {type:"checkbox", disabled, checked:tuningDraft[key] === 1});
    input.setAttribute("role", "switch");
    input.setAttribute("aria-label", label);
    listen(input, () => {
      text.textContent = tuningValue(definition, Number(input.checked));
      return Number(input.checked);
    });
    caption.append(input, text);
    field.append(caption);
  } else {
    const select = node("select");
    select.setAttribute("aria-label", label);
    select.replaceChildren(...definition.choices.filter(({value}) => allowed(value)).map(({label, value}) => option(label, value)));
    select.value = tuningDraft[key];
    select.disabled = disabled;
    listen(select, () => Number(select.value));
    field.append(select);
  }
  const defaultValue = needsDraft ? "Requires a compatible draft pack." : "Default " + tuningValue(definition, parameter.default);
  field.append(node("p", defaultValue, "muted"), details);
  return field;
}

function renderTuning(profile) {
  if (!catalog || !status) return;
  const select = tuningForm.elements.profile;
  const options = tuningProfiles().map((profile) => option(profile.id, profile.id));
  if (tuningSetup) options.unshift(option(tuningSetup.profile.id + " (draft)", "@draft"));
  setConfigOptions(select, options);
  if (profile) select.value = profile;
  if (!select.value && options.length === 1) select.value = options[0].value;
  if (tuningSource === undefined && !status.active_profile && profile === undefined) {
    tuningForm.elements.target.value = "future";
  }
  const {base, model, runtime, candidates, future, setup} = tuningContext();
  const source = tuningSelection();
  if (!tuningEditor && (!tuningDraft || tuningSource !== source)) tuningDraft = {...base?.settings};
  tuningSource = source;
  byId("tuning-profile-label").hidden = !future;
  const container = byId("tuning-controls");
  container.replaceChildren();
  const displayed = tuningEditor?.plan.runtime || runtime;
  const displayedModel = tuningEditor?.plan.model || model;
  const groups = new Map();
  if (displayedModel && displayed) {
    for (const definition of runtimeOptions(displayed)) {
      if (!groups.has(definition.group)) groups.set(definition.group, []);
      groups.get(definition.group).push(tuningControl(definition, displayed.parameters[definition.key], displayedModel,
        tuningEditor ? null : setup ? [base] : candidates));
    }
    for (const [label, controls] of groups) {
      const section = node("section", undefined, "tuning-group");
      const grid = node("div", undefined, "tuning-controls");
      grid.append(...controls);
      section.append(node("h3", label), grid);
      container.append(section);
    }
  }
  byId("tuning-variant-label").hidden = !future || !!tuningEditor || candidates.length < 2;
  setConfigOptions(tuningForm.elements.variant, candidates.map((profile) => option(profile.id, profile.id)));
  updateTuningStatus();
}

for (const control of [tuningForm.elements.target, tuningForm.elements.profile]) {
  control.addEventListener("change", () => {
    tuningFeedback.textContent = "";
    tuningEditor = undefined;
    tuningDraft = undefined;
    renderTuning();
  });
}
tuningForm.elements.variant.addEventListener("change", () => {
  const variant = tuningContext().candidates.find((profile) => profile.id === tuningForm.elements.variant.value);
  if (variant) tuningDraft = {...variant.settings};
  renderTuning();
});
byId("tuning-defaults").addEventListener("click", () => {
  const runtime = tuningEditor?.plan.runtime || tuningContext().runtime;
  if (!runtime) return;
  tuningDraft = Object.fromEntries(Object.entries(runtime.parameters).map(([key, parameter]) => [key, parameter.default]));
  renderTuning();
});
async function editTuning() {
  tuningFeedback.textContent = "";
  if (tuningEditor) {
    tuningEditor = undefined;
    tuningDraft = undefined;
    renderTuning();
    return;
  }
  const {base, selected, setup, future} = tuningContext();
  if (!base || tuningBusy) return;
  const source = tuningSelection();
  const input = setup ? {plan:setup} : {base:selected || base};
  tuningBusy = true;
  updateTuningStatus();
  try {
    const plan = await request(endpoints + "/runtime-setup/tuning", input);
    if (tuningSelection() !== source || status?.role !== "operator") return;
    tuningEditor = {plan, input, active:future ? undefined : base.id};
    tuningDraft = {...plan.profile.settings};
    tuningForm.elements.draft_name.value = setup ? base.id : plan.profile.id;
    renderTuning();
  } catch (error) { tuningFeedback.textContent = explain(error.message); }
  finally { tuningBusy = false; updateTuningStatus(); }
}
byId("tuning-edit").addEventListener("click", editTuning);
find('nav a[href="#customize"]').addEventListener("click", (event) => {
  if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || location.hash === "#customize") return;
  event.preventDefault();
  openTuning(status?.active_profile ? "running" : "future");
});
tuningForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  const {model, runtime, selected, future, setup} = tuningContext();
  if (tuningEditor) {
    const button = byId(future ? "tuning-save" : "tuning-apply");
    if (button.disabled) return;
    if (!future && !window.confirm("Save these settings and restart inference? Active requests will be drained first.")) return;
    const editor = tuningEditor;
    tuningBusy = true;
    tuningFeedback.textContent = "";
    updateTuningStatus();
    try {
      const plan = await request(endpoints + "/runtime-setup/tuning", {
        ...editor.input, name:tuningForm.elements.draft_name.value, settings:tuningDraft
      });
      await request(endpoints + "/runtime-setup/save", plan);
      tuningEditor = undefined;
      tuningDraft = undefined;
      if (setup) tuningSetup = undefined;
      await refreshCatalog();
      if (future) {
        renderTuning(plan.profile.id);
        tuningFeedback.textContent = "Future profile saved.";
      } else {
        await refreshStatus();
        if (status.active_profile?.id !== editor.active) {
          tuningFeedback.textContent = "Profile saved for later. The running profile changed.";
          return;
        }
        tuningFeedback.textContent = "Profile saved. Restarting inference.";
        await submitJob("activate", {profile:plan.profile.id});
      }
    } catch (error) { tuningFeedback.textContent = explain(error.message); }
    finally { tuningBusy = false; updateTuningStatus(); }
    return;
  }
  if (byId("tuning-apply").disabled || !selected) return;
  if (status.active_profile && !window.confirm("Apply this configuration and restart inference? Active requests will be drained first.")) return;
  tuningBusy = true;
  updateTuningStatus();
  const plan = {model, runtime, profile:selected};
  try {
    const check = await request(endpoints + "/runtime-setup/check", plan);
    if (!check.runtime_configured || check.driver_approved !== true) throw new Error("unapproved_plan");
    if (!check.model_verified) throw new Error("import_required");
    if (!check.profile_saved) {
      await request(endpoints + "/profiles", selected);
    }
    await submitJob("activate", {profile:selected.id});
    await refreshCatalog();
  } catch (error) { feedback(explain(error.message)); }
  finally { tuningBusy = false; updateTuningStatus(); }
});
byId("restart-runtime").addEventListener("click", async () => {
  const profile = status.active_profile;
  if (byId("restart-runtime").disabled || !profile ||
      !window.confirm("Restart " + profile.id + " with its current settings? Active requests will be drained first.")) return;
  tuningBusy = true;
  updateTuningStatus();
  try { await submitJob("restart", {profile:profile.id}); }
  catch (error) { feedback(explain(error.message)); }
  finally { tuningBusy = false; updateTuningStatus(); }
});

function updateCatalog() {
  const operator = status?.role === "operator";
  byId("hub-panel").hidden = !operator || !catalog.hub_discovery;
  const models = catalog.models.map((entry) => {
    const card = node("article",undefined,"panel");
    const head = node("div",undefined,"section-heading");
    const imported = catalog.imports.includes(ref(entry.reference));
    head.append(node("h2",entry.name),node("span",imported ? "Verified" : "Available",imported ? "badge ok" : "badge"));
    const details = node("dl",undefined,"details");
    details.append(stat("Architecture",entry.architecture),stat("Format",explain(entry.format)),stat("Quantization",entry.quantization),
      stat("Disk required",size(entry.files.reduce((sum,file) => sum+file.bytes,0))),stat("Source",entry.source.repo || "Offline"),
      stat("Sidecars",entry.files.filter((file) => file.role !== "weights").map((file) => explain(file.role)).join(", ") || "None"));
    card.append(head,details);
    if (operator) {
      const buttons = node("div",undefined,"actions");
      const verify = action(imported ? "Verify again" : "Verify and import", () => submitJob("import", {model:entry.reference}), true);
      const explanation = imported
        ? "Strix rechecks each file’s size and SHA-256 checksum against the model manifest."
        : entry.source.kind === "hugging_face"
          ? "Strix downloads the files for this pinned revision and compares each file’s size and SHA-256 checksum with the model manifest."
          : "Strix compares each staged file’s size and SHA-256 checksum with the model manifest before importing it.";
      buttons.append(verificationControl(verify, "verify-" + ref(entry.reference), explanation),
        action("Use model",() => { profileForm.elements.model.value = ref(entry.reference); updatePairing(); location.hash = "run"; }));
      if (catalog.model_deletion) {
        const remove = action("Delete model", async () => {
          if (window.confirm("Delete " + entry.name + " and its local files? Saved profiles for this revision will also be removed.")) {
            await submitJob("delete_model", {model:entry.reference});
          }
        });
        remove.classList.add("danger");
        buttons.append(remove);
      }
      card.append(buttons);
    }
    return card;
  });
  byId("model-list").replaceChildren(...(models.length ? models : [node("p","Register a model manifest to begin.","muted")]));
  const profiles = catalog.profiles.map((profile) => {
    const row = node("article",undefined,"row");
    const text = node("div");
    text.append(node("strong",profile.id),node("p",profile.model.id + " · " + profile.runtime.id + " · " + profile.alias));
    row.append(text);
    if (operator) {
      const buttons = node("div",undefined,"actions");
      buttons.append(action("Customize", () => openTuning(status.active_profile?.id === profile.id ? "running" : "future", profile.id)),
        action("Stage",() => submitJob("stage",{profile:profile.id})),
        action("Activate",() => submitJob("activate",{profile:profile.id}),true));
      row.append(buttons);
    }
    return row;
  });
  byId("profile-list").replaceChildren(...(profiles.length ? profiles : [node("p","No profiles saved.","muted")]));
  for (const [field, options] of [
    [profileForm.elements.model,catalog.models.map((entry) => option(entry.name,ref(entry.reference)))],
    [profileForm.elements.runtime,catalog.runtimes.map(({approved,manifest}) => option(manifest.name + (approved ? "" : " · approval required"),ref(manifest.reference)))]
  ]) {
    setConfigOptions(field, options);
  }
  settings();
  renderRuntimeCatalog();
  if (location.hash === "#customize") renderTuning();
}

function catalogJobs() {
  return status?.jobs.map((job) => job.id + job.phase).join();
}

async function refreshCatalog() {
  const observedJobs = catalogJobs();
  catalog = await request(endpoints + "/catalog");
  catalogJobVersion = observedJobs;
  updateCatalog();
}

async function refreshStatus() {
  status = await request(endpoints + "/status");
  updateStatus();
  if (catalog && catalogJobVersion !== catalogJobs()) await refreshCatalog();
}

function signedOut() {
  events?.close();
  byId("job-log").close();
  feedback("");
  runtimePlan = undefined;
  runtimePlanForm.reset();
  runtimePlanForm.hidden = true;
  byId("runtime-feedback").textContent = "";
  setRuntimeCheck(null);
  tuningForm.reset();
  tuningFeedback.textContent = "";
  tuningEditor = undefined;
  tuningDraft = undefined;
  tuningSetup = undefined;
  tuningSource = undefined;
  catalogJobVersion = undefined;
  byId("app").hidden = true;
  byId("login").hidden = false;
  byId("token").value = "";
}

async function connect() {
  await refreshStatus();
  await refreshCatalog();
  byId("login").hidden = true;
  byId("app").hidden = false;
  updateStatus();
  displayPage();
  events?.close();
  events = new EventSource(endpoints + "/events");
  events.addEventListener("changed",() => {
    if (pendingRefresh) return;
    pendingRefresh = setTimeout(async () => {
      pendingRefresh = null;
      try {
        await refreshStatus();
      } catch (error) {
        if (error.message === "sign_in_required") signedOut();
        else feedback(explain(error.message));
      }
    },180);
  });
  events.addEventListener("error", async () => {
    try { await refreshStatus(); } catch (error) { if (error.message === "sign_in_required") signedOut(); }
  });
}

byId("login-form").addEventListener("submit",async (event) => {
  event.preventDefault();
  try {
    await request(endpoints + "/login",{token:byId("token").value});
    byId("token").value = "";
    byId("login-error").textContent = "";
    await connect();
  } catch (error) { byId("login-error").textContent = explain(error.message); }
});
byId("logout").addEventListener("click", async () => {
  try { await request(endpoints + "/logout",{}); signedOut(); } catch (error) { feedback(explain(error.message)); }
});
window.addEventListener("hashchange",displayPage);
window.addEventListener("resize",chart);
byId("view-jobs").addEventListener("click",(event) => { if (location.hash === "#jobs") { event.preventDefault(); byId("jobs").scrollIntoView(); } });
profileForm.elements.model.addEventListener("change",updatePairing);
profileForm.elements.runtime.addEventListener("change",() => {
  byId("runtime-context").replaceChildren();
  byId("parameters").replaceChildren();
  settings();
});
profileForm.addEventListener("submit",async (event) => {
  event.preventDefault();
  const {model,runtime} = selections();
  if (!model || !runtime) return;
  const profile = {schema:1,id:profileForm.elements.id.value,alias:profileForm.elements.alias.value,
    model:model.reference,runtime:runtime.manifest.reference,settings:planSettings(profileForm)};
  const target = byId("preview");
  target.hidden = false;
  try {
    if (event.submitter?.value === "save") {
      await request(endpoints + "/profiles",profile);
      await refreshCatalog();
      target.textContent = "Profile saved.";
    } else {
      const preview = await request(endpoints + "/preview",profile);
      const estimate = preview.estimate;
      target.textContent = "Artifact " + size(estimate.artifact_bytes) + " · KV cache " + size(estimate.kv_bytes) +
        (estimate.kv_bytes == null ? "" : " estimated") + " · target " + estimate.target + " · " + (preview.imported ? "Verified" : "Import required") +
        " · " + (preview.approved ? "Approved runtime" : "Runtime approval required") +
        (preview.profile_approved == null ? "" : preview.profile_approved ? " · Approved profile" : " · Profile approval required") +
        " · active " + (preview.active_profile || "none") + " · " + estimate.detail;
    }
  } catch (error) { target.textContent = explain(error.message); }
});
for (const kind of ["model","runtime"]) {
  const form = byId(kind + "-form");
  form.addEventListener("submit",async (event) => {
    event.preventDefault();
    let manifest;
    try { manifest = JSON.parse(form.elements.manifest.value); } catch (_) { feedback("Enter a valid JSON manifest."); return; }
    try { await request(endpoints + "/" + kind + "s",manifest); form.reset(); await refreshCatalog(); feedback("Manifest registered."); }
    catch (error) { feedback(explain(error.message)); }
  });
}
for (const [id,kind] of [["overview-rollback","rollback"],["rollback","rollback"],["stop","stop"],["benchmark","benchmark"]]) {
  byId(id).addEventListener("click",async () => { try { await submitJob(kind); } catch (error) { feedback(explain(error.message)); } });
}
connect().catch(signedOut);
