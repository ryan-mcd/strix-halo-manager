use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path as RoutePath, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    convert::Infallible,
    sync::{Arc, LazyLock},
    time::Duration,
};
use strix_manager::{
    domain::{
        self, Action, Adapter, FileRole, Model, Options, Parameter, Profile, Revision, Runtime,
    },
    engine::Engine,
    now,
    orchestration::ApprovedPlan,
    runtime_image,
    store::{self, Deployment, Enqueue, Job},
    telemetry::{Benchmark, Sample},
};
use subtle::ConstantTimeEq;
use tokio_stream::{StreamExt, wrappers::WatchStream};

pub(crate) const PREFIX: &str = "/internal/v1";
static RUNTIME_OPTIONS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(strix_manager::runtime_options::JSON)
        .expect("compiled runtime options must be valid JSON")
});

pub(crate) type ApiResult<T> = Result<T, ApiError>;

pub(crate) struct ApiError(pub(crate) StatusCode, pub(crate) &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

fn db_error(error: Box<dyn std::error::Error + Send + Sync>) -> ApiError {
    eprintln!("database error: {error}");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "database_error")
}

fn rejected(code: &'static str) -> ApiError {
    ApiError(StatusCode::UNPROCESSABLE_ENTITY, code)
}

pub(crate) fn operations(engine: Engine) -> Router {
    Router::new().nest(
        PREFIX,
        Router::new()
            .route("/status", get(status))
            .route("/catalog", get(catalog))
            .route("/models", post(register_model))
            .route("/hub/search", post(hub_search))
            .route("/hub/models", post(hub_add))
            .route("/runtimes", post(register_runtime))
            .route("/runtime-setup/strata-qwen4", post(strata_qwen4_plan))
            .route("/runtime-setup/strata-inkling", post(strata_inkling_plan))
            .route("/runtime-setup/llama-cpp", post(llama_cpp_plan))
            .route("/runtime-setup/vllm", post(vllm_plan))
            .route("/runtime-setup/image", post(runtime_plan_image))
            .route("/runtime-setup/check", post(check_runtime_plan))
            .route("/runtime-setup/save", post(save_runtime_plan))
            .route("/runtime-setup/tuning", post(tuning_plan))
            .route("/preview", post(preview))
            .route("/profiles", post(save_profile))
            .route("/jobs", post(enqueue))
            .route("/jobs/{id}/log", get(job_log))
            .route("/jobs/{id}/cancel", post(cancel))
            .route("/events", get(events))
            .route("/metrics", get(metrics))
            .layer(DefaultBodyLimit::max(55_000))
            .with_state(engine),
    )
}

pub(crate) fn authenticated(router: Router, credential: String) -> Router {
    router.layer(middleware::from_fn_with_state(
        Arc::<str>::from(credential),
        require_credential,
    ))
}

async fn require_credential(
    State(credential): State<Arc<str>>,
    request: Request,
    next: Next,
) -> Response {
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| value.as_bytes().ct_eq(credential.as_bytes()).into());
    if !authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

async fn status(State(engine): State<Engine>) -> ApiResult<Json<Status>> {
    Ok(Json(read_status(&engine).map_err(db_error)?))
}

#[derive(Serialize)]
struct Status {
    simulated: bool,
    now: i64,
    deployment: Deployment,
    jobs: Vec<Job>,
    active_profile: Option<Profile>,
    history: Vec<Sample>,
    benchmarks: Vec<Benchmark>,
}

fn read_status(engine: &Engine) -> store::Result<Status> {
    let store = engine.store()?;
    let deployment = store.deployment()?;
    let active_profile = match deployment.active.as_deref() {
        Some(id) => store.profile(id)?,
        None => None,
    };
    let history = store.history()?;
    Ok(Status {
        simulated: engine.demo(),
        now: now(),
        deployment,
        jobs: store.jobs()?,
        active_profile,
        history,
        benchmarks: store.benchmarks()?,
    })
}

async fn catalog(State(engine): State<Engine>) -> ApiResult<Json<Value>> {
    let store = engine.store().map_err(db_error)?;
    let models = store.models().map_err(db_error)?;
    let profiles = store.profiles().map_err(db_error)?;
    let runtimes: Vec<_> = store
        .runtimes()
        .map_err(db_error)?
        .into_iter()
        .map(|runtime| json!({"approved":engine.approved(&store, &runtime), "manifest":runtime}))
        .collect();
    let tuning_profiles: Vec<_> = engine
        .tuning_profiles()
        .iter()
        .filter(|candidate| {
            models
                .iter()
                .any(|model| model.reference == candidate.model)
                && !profiles
                    .iter()
                    .any(|profile| profile.id == candidate.id && profile != *candidate)
        })
        .collect();
    Ok(Json(json!({
        "models":models, "runtimes":runtimes, "profiles":profiles,
        "imports":store.imports().map_err(db_error)?,
        "runtime_options": *RUNTIME_OPTIONS, "tuning_profiles": tuning_profiles,
        "runtime_image_defaults": {
            "ai_box_gguf_v1": runtime_image::default_image(Adapter::AiBoxGgufV1),
            "vllm_rocm_v1": runtime_image::default_image(Adapter::VllmRocmV1),
            "strata_qwen4_hip_v1": runtime_image::default_image(Adapter::StrataQwen4HipV1),
            "strata_inkling_hip_v1": runtime_image::default_image(Adapter::StrataInklingHipV1),
            "strata_flash_next_hip_v1": runtime_image::default_image(Adapter::StrataFlashNextHipV1)
        },
        "hub_discovery": engine.hub_discovery_enabled(),
        "model_deletion": engine.model_deletion_enabled()
    })))
}

fn require_model_available(store: &store::Store, model: &domain::Revision) -> ApiResult<()> {
    if store.model_deletion_pending(model).map_err(db_error)? {
        return Err(ApiError(StatusCode::CONFLICT, "model_deleting"));
    }
    Ok(())
}

async fn register_model(
    State(engine): State<Engine>,
    Json(model): Json<Model>,
) -> ApiResult<StatusCode> {
    if !model.valid() {
        return Err(rejected("invalid_artifact_manifest"));
    }
    let _edit = engine.catalog_edit().await;
    let mut store = engine.store().map_err(db_error)?;
    require_model_available(&store, &model.reference)?;
    if !store.save_model(&model).map_err(db_error)? {
        return Err(ApiError(StatusCode::CONFLICT, "immutable_revision"));
    }
    engine.changed();
    Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HubSearch {
    repo: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HubAdd {
    repo: String,
    commit: String,
    path: String,
}

async fn hub_search(
    State(engine): State<Engine>,
    Json(input): Json<HubSearch>,
) -> ApiResult<Json<strix_manager::hub::GgufRepository>> {
    Ok(Json(engine.hub_search(input.repo).await.map_err(rejected)?))
}

async fn hub_add(
    State(engine): State<Engine>,
    Json(input): Json<HubAdd>,
) -> ApiResult<Json<Value>> {
    let plan = engine
        .hub_add(input.repo, input.commit, input.path)
        .await
        .map_err(rejected)?;
    Ok(Json(
        json!({"model": plan.model.reference, "profile": plan.profile.id}),
    ))
}

async fn register_runtime(
    State(engine): State<Engine>,
    Json(mut runtime): Json<Runtime>,
) -> ApiResult<StatusCode> {
    let image = resolve_runtime_image(&runtime, Some(&runtime.image)).await?;
    if image != runtime.image {
        runtime.image = image;
        runtime.reference.revision = image_revision(&runtime.image).into();
        revise_runtime(&mut runtime)?;
    }
    if !runtime.valid() {
        return Err(rejected("invalid_runtime_manifest"));
    }
    let _edit = engine.catalog_edit().await;
    if !engine
        .store()
        .map_err(db_error)?
        .save_runtime(&runtime)
        .map_err(db_error)?
    {
        return Err(ApiError(StatusCode::CONFLICT, "immutable_revision"));
    }
    engine.changed();
    Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderImage {
    image: Option<String>,
    #[serde(default)]
    tuning: bool,
}

async fn strata_qwen4_plan(Json(input): Json<ProviderImage>) -> ApiResult<Json<ApprovedPlan>> {
    strata_preset(
        input,
        include_str!("../fixtures/strata-qwen4.runtime.json"),
        include_str!("../fixtures/strata-qwen4.model.json"),
        "qwen4-35b-a3b-ud-q8_k_xl",
    )
    .await
}

async fn strata_inkling_plan(Json(input): Json<ProviderImage>) -> ApiResult<Json<ApprovedPlan>> {
    strata_preset(
        input,
        include_str!("../fixtures/strata-inkling.runtime.json"),
        include_str!("../fixtures/strata-inkling.model.json"),
        "inkling-2-mini-ud-q8_k_xl",
    )
    .await
}

async fn strata_preset(
    input: ProviderImage,
    runtime: &str,
    model: &str,
    profile_id: &str,
) -> ApiResult<Json<ApprovedPlan>> {
    let mut runtime: Runtime = serde_json::from_str(runtime).map_err(invalid_preset)?;
    let model: Model = serde_json::from_str(model).map_err(invalid_preset)?;
    runtime.image = resolve_runtime_image(&runtime, input.image.as_deref()).await?;
    runtime.reference.revision = image_revision(&runtime.image).into();
    if input.tuning {
        runtime
            .capabilities
            .push(strix_manager::runtime_options::PACKAGED_TUNING.into());
        revise_runtime(&mut runtime)?;
    }
    if !runtime.valid() {
        return Err(rejected("invalid_provider_image"));
    }
    let id = if input.tuning {
        format!("{profile_id}-tuning")
    } else {
        profile_id.into()
    };
    Ok(Json(preset_plan(model, runtime, id, profile_id.into())))
}

fn invalid_preset(_: serde_json::Error) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "invalid_runtime_preset")
}

async fn resolve_runtime_image(runtime: &Runtime, image: Option<&str>) -> ApiResult<String> {
    let default;
    let image = match image.filter(|value| !value.is_empty()) {
        Some(image) => image,
        None => {
            default = runtime_image::default_image(runtime.adapter);
            default.as_deref().unwrap_or(&runtime.image)
        }
    };
    runtime_image::resolve(image).await.map_err(rejected)
}

fn image_revision(image: &str) -> &str {
    image
        .split_once("@sha256:")
        .expect("resolved image digest")
        .1
}

fn preset_plan(model: Model, runtime: Runtime, id: String, alias: String) -> ApprovedPlan {
    let profile = Profile {
        schema: 1,
        id,
        alias,
        model: model.reference.clone(),
        runtime: runtime.reference.clone(),
        settings: runtime
            .parameters
            .iter()
            .map(|(key, parameter)| (key.clone(), parameter.default))
            .collect(),
    };
    ApprovedPlan {
        model,
        runtime,
        profile,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LlamaPreset {
    image: Option<String>,
    model: Revision,
}

async fn llama_cpp_plan(
    State(engine): State<Engine>,
    Json(input): Json<LlamaPreset>,
) -> ApiResult<Json<ApprovedPlan>> {
    let model = engine
        .store()
        .map_err(db_error)?
        .model(&input.model)
        .map_err(db_error)?
        .ok_or(rejected("model_missing"))?;
    let runtime = serde_json::from_str(include_str!("../deploy/runtime.example.json"))
        .map_err(invalid_preset)?;
    project_preset(
        model,
        runtime,
        input.image.as_deref(),
        "llama",
        engine.demo(),
    )
    .await
}

async fn vllm_plan(
    State(engine): State<Engine>,
    Json(input): Json<ProviderImage>,
) -> ApiResult<Json<ApprovedPlan>> {
    let model = serde_json::from_str(include_str!("../deploy/vllm.model.example.json"))
        .map_err(invalid_preset)?;
    let mut runtime: Runtime =
        serde_json::from_str(include_str!("../deploy/vllm.runtime.example.json"))
            .map_err(invalid_preset)?;
    runtime.version = "Project build · ROCm 10.1 · Python 3.14".into();
    runtime.capabilities.push("vllm_python314".into());
    project_preset(
        model,
        runtime,
        input.image.as_deref(),
        "vllm",
        engine.demo(),
    )
    .await
}

async fn project_preset(
    model: Model,
    mut runtime: Runtime,
    image: Option<&str>,
    preset: &str,
    demo: bool,
) -> ApiResult<Json<ApprovedPlan>> {
    runtime.image = resolve_runtime_image(&runtime, image).await?;
    runtime.reference.revision = image_revision(&runtime.image).into();
    revise_runtime(&mut runtime)?;
    let alias = model.reference.id.clone();
    let key = format!("{}:{}", model.reference.key(), runtime.reference.key());
    let id = format!("{preset}-{}", &hex::encode(Sha256::digest(key))[..16]);
    let plan = preset_plan(model, runtime, id, alias);
    domain::preview(&plan.model, &plan.runtime, &plan.profile, demo).map_err(rejected)?;
    Ok(Json(plan))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanImage {
    plan: ApprovedPlan,
    image: Option<String>,
}

async fn runtime_plan_image(
    State(engine): State<Engine>,
    Json(PlanImage { mut plan, image }): Json<PlanImage>,
) -> ApiResult<Json<ApprovedPlan>> {
    let image = resolve_runtime_image(&plan.runtime, image.as_deref()).await?;
    if plan.runtime.image != image {
        plan.runtime.image = image;
        plan.runtime.reference.revision = image_revision(&plan.runtime.image).into();
        revise_runtime(&mut plan.runtime)?;
        plan.profile.runtime = plan.runtime.reference.clone();
        let base = plan.profile.id.get(..48).unwrap_or(&plan.profile.id);
        plan.profile.id = format!("{base}-{}", &plan.runtime.reference.revision[..12]);
    }
    domain::preview(&plan.model, &plan.runtime, &plan.profile, engine.demo()).map_err(rejected)?;
    Ok(Json(plan))
}

fn revise_runtime(runtime: &mut Runtime) -> ApiResult<()> {
    let payload = serde_json::to_vec(runtime)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "invalid_runtime_preset"))?;
    runtime.reference.revision = hex::encode(Sha256::digest(payload));
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TuningRequest {
    base: Option<Profile>,
    plan: Option<ApprovedPlan>,
    name: Option<String>,
    settings: Option<Options>,
}

async fn tuning_plan(
    State(engine): State<Engine>,
    Json(input): Json<TuningRequest>,
) -> ApiResult<Json<ApprovedPlan>> {
    let mut plan = match (input.base, input.plan) {
        (Some(profile), None) => {
            let plan = profile_inputs(&engine, profile)?;
            let store = engine.store().map_err(db_error)?;
            if !engine.approved(&store, &plan.runtime) {
                return Err(rejected("runtime_unapproved"));
            }
            plan
        }
        (None, Some(plan)) => plan,
        _ => return Err(rejected("invalid_runtime_plan")),
    };
    domain::preview(&plan.model, &plan.runtime, &plan.profile, engine.demo()).map_err(rejected)?;
    let has_draft = plan
        .model
        .files
        .iter()
        .any(|file| file.role == FileRole::Draft);
    let mut parameters = plan.runtime.parameters.clone();
    for option in strix_manager::runtime_options::definitions(&plan.runtime) {
        let Some(bounds) = &option.parameter else {
            continue;
        };
        if !has_draft && matches!(option.key.as_str(), "mtp" | "mtp_draft_tokens") {
            continue;
        }
        let parameter = parameters
            .entry(option.key.clone())
            .or_insert_with(|| Parameter {
                label: option.label.clone(),
                min: bounds.min,
                max: bounds.max,
                default: bounds.default,
            });
        parameter.min = parameter.min.max(bounds.min);
        parameter.max = parameter.max.min(bounds.max);
        if parameter.min > parameter.max {
            return Err(rejected("invalid_settings"));
        }
        parameter.default = parameter.default.clamp(parameter.min, parameter.max);
        plan.profile
            .settings
            .entry(option.key.clone())
            .or_insert(parameter.default);
    }
    if parameters != plan.runtime.parameters {
        plan.runtime.parameters = parameters;
        revise_runtime(&mut plan.runtime)?;
        plan.profile.runtime = plan.runtime.reference.clone();
    }
    plan.profile.id = input.name.unwrap_or_else(|| {
        format!(
            "{}-tuned",
            &plan.profile.id[..plan.profile.id.len().min(58)]
        )
    });
    if let Some(settings) = input.settings {
        plan.profile.settings = settings;
    }
    domain::preview(&plan.model, &plan.runtime, &plan.profile, engine.demo()).map_err(rejected)?;
    let policy = strix_manager::orchestration::ApprovalPolicy::new(vec![plan.clone()])
        .map_err(|_| rejected("invalid_settings"))?;
    strix_manager::orchestration::runtime_command(&policy, &plan).map_err(rejected)?;
    Ok(Json(plan))
}

#[derive(Serialize)]
struct RuntimeSetupStatus {
    runtime_configured: bool,
    driver_approved: Option<bool>,
    model_verified: bool,
    profile_saved: bool,
    can_save: bool,
    save_error: Option<&'static str>,
}

fn runtime_plan_entries(store: &store::Store, plan: &ApprovedPlan) -> ApiResult<(bool, bool)> {
    let profile = store.profile(&plan.profile.id).map_err(db_error)?;
    if store
        .model(&plan.model.reference)
        .map_err(db_error)?
        .is_some_and(|saved| saved != plan.model)
        || store
            .runtime(&plan.runtime.reference)
            .map_err(db_error)?
            .is_some_and(|saved| saved != plan.runtime)
        || profile.as_ref().is_some_and(|saved| saved != &plan.profile)
    {
        return Err(ApiError(StatusCode::CONFLICT, "immutable_revision"));
    }
    Ok((
        store.imported(&plan.model.reference).map_err(db_error)?,
        profile.is_some(),
    ))
}

async fn check_runtime_plan(
    State(engine): State<Engine>,
    Json(plan): Json<ApprovedPlan>,
) -> ApiResult<Json<RuntimeSetupStatus>> {
    domain::preview(&plan.model, &plan.runtime, &plan.profile, engine.demo()).map_err(rejected)?;
    let (runtime_configured, model_verified, profile_saved) = {
        let store = engine.store().map_err(db_error)?;
        let (model_verified, profile_saved) = runtime_plan_entries(&store, &plan)?;
        (
            engine.approved(&store, &plan.runtime),
            model_verified,
            profile_saved,
        )
    };
    let driver_approved = engine.preview_approval(plan.clone()).await;
    let save_error = if runtime_configured && driver_approved == Some(true) {
        None
    } else {
        engine.register_runtime_plan(plan, true).await.err()
    };
    Ok(Json(RuntimeSetupStatus {
        runtime_configured,
        driver_approved,
        model_verified,
        profile_saved,
        can_save: save_error.is_none(),
        save_error,
    }))
}

async fn save_runtime_plan(
    State(engine): State<Engine>,
    Json(plan): Json<ApprovedPlan>,
) -> ApiResult<StatusCode> {
    domain::preview(&plan.model, &plan.runtime, &plan.profile, engine.demo()).map_err(rejected)?;
    let _edit = engine.catalog_edit().await;
    let configured = {
        let store = engine.store().map_err(db_error)?;
        runtime_plan_entries(&store, &plan)?;
        require_model_available(&store, &plan.model.reference)?;
        engine.approved(&store, &plan.runtime)
    };
    if !configured || engine.preview_approval(plan.clone()).await != Some(true) {
        engine
            .register_runtime_plan(plan.clone(), false)
            .await
            .map_err(rejected)?;
    }
    let mut store = engine.store().map_err(db_error)?;
    require_model_available(&store, &plan.model.reference)?;
    if !store.save_approved_plan(&plan).map_err(db_error)? {
        return Err(ApiError(StatusCode::CONFLICT, "immutable_revision"));
    }
    engine.changed();
    Ok(StatusCode::CREATED)
}

fn profile_inputs(engine: &Engine, profile: Profile) -> ApiResult<ApprovedPlan> {
    let store = engine.store().map_err(db_error)?;
    let model = store
        .model(&profile.model)
        .map_err(db_error)?
        .ok_or(rejected("model_missing"))?;
    let runtime = store
        .runtime(&profile.runtime)
        .map_err(db_error)?
        .ok_or(rejected("runtime_missing"))?;
    Ok(ApprovedPlan {
        model,
        runtime,
        profile,
    })
}

async fn preview(
    State(engine): State<Engine>,
    Json(profile): Json<Profile>,
) -> ApiResult<Json<Value>> {
    let plan = profile_inputs(&engine, profile)?;
    let preview = domain::preview(&plan.model, &plan.runtime, &plan.profile, engine.demo())
        .map_err(rejected)?;
    let (approved, imported, active) = {
        let store = engine.store().map_err(db_error)?;
        (
            engine.approved(&store, &plan.runtime),
            store.imported(&plan.model.reference).map_err(db_error)?,
            store.deployment().map_err(db_error)?.active,
        )
    };
    let profile_approved = engine.preview_approval(plan).await;
    Ok(Json(
        json!({"estimate":preview, "approved":approved, "profile_approved":profile_approved,
                   "imported":imported, "active_profile":active}),
    ))
}

async fn save_profile(
    State(engine): State<Engine>,
    Json(profile): Json<Profile>,
) -> ApiResult<StatusCode> {
    let plan = profile_inputs(&engine, profile)?;
    domain::preview(&plan.model, &plan.runtime, &plan.profile, engine.demo()).map_err(rejected)?;
    let _edit = engine.catalog_edit().await;
    let mut store = engine.store().map_err(db_error)?;
    require_model_available(&store, &plan.model.reference)?;
    if store
        .model(&plan.model.reference)
        .map_err(db_error)?
        .is_none()
    {
        return Err(rejected("model_missing"));
    }
    if !store.save_profile(&plan.profile).map_err(db_error)? {
        return Err(ApiError(StatusCode::CONFLICT, "profile_already_exists"));
    }
    engine.changed();
    Ok(StatusCode::CREATED)
}

async fn enqueue(
    State(engine): State<Engine>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> ApiResult<impl IntoResponse> {
    match &action {
        Action::Import { model } | Action::DeleteModel { model } if !model.valid() => {
            return Err(rejected("invalid_revision"));
        }
        Action::DeleteModel { .. } if !engine.model_deletion_enabled() => {
            return Err(rejected("model_deletion_unavailable"));
        }
        Action::Stage { profile } | Action::Activate { profile } | Action::Restart { profile }
            if !domain::id(profile) =>
        {
            return Err(rejected("invalid_profile_id"));
        }
        _ => {}
    }
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .filter(|key| domain::id(key))
        .ok_or(ApiError(
            StatusCode::BAD_REQUEST,
            "idempotency_key_required",
        ))?;
    match engine
        .store()
        .map_err(db_error)?
        .enqueue(key, &action)
        .map_err(db_error)?
    {
        Enqueue::Accepted(id) => {
            engine.notice.notify_one();
            engine.changed();
            Ok((StatusCode::ACCEPTED, Json(json!({"job_id":id}))))
        }
        Enqueue::Conflict => Err(ApiError(StatusCode::CONFLICT, "idempotency_conflict")),
        Enqueue::Full => Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "queue_full")),
    }
}

async fn cancel(
    State(engine): State<Engine>,
    RoutePath(id): RoutePath<i64>,
) -> ApiResult<StatusCode> {
    if !engine
        .store()
        .map_err(db_error)?
        .cancel(id)
        .map_err(db_error)?
    {
        return Err(ApiError(StatusCode::CONFLICT, "job_not_cancellable"));
    }
    engine.changed();
    Ok(StatusCode::NO_CONTENT)
}

async fn job_log(
    State(engine): State<Engine>,
    RoutePath(id): RoutePath<i64>,
) -> ApiResult<Json<Value>> {
    let (job, events) = engine
        .store()
        .map_err(db_error)?
        .job_log(id)
        .map_err(db_error)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "job_not_found"))?;
    Ok(Json(json!({"job":job,"events":events})))
}

async fn events(State(engine): State<Engine>) -> impl IntoResponse {
    let updates = WatchStream::new(engine.version.subscribe()).map(|revision| {
        Ok::<_, Infallible>(Event::default().event("changed").data(revision.to_string()))
    });
    Sse::new(updates).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn metrics(State(engine): State<Engine>) -> ApiResult<impl IntoResponse> {
    let store = engine.store().map_err(db_error)?;
    let mut output = String::from("# TYPE strix_console_sample_age_seconds gauge\n");
    if let Some(last) = store.history().map_err(db_error)?.last() {
        output.push_str(&format!(
            "strix_console_sample_age_seconds {}\n",
            now().saturating_sub(last.timestamp)
        ));
        if now().saturating_sub(last.timestamp) <= 30 && !last.simulated {
            if let Some(power) = last.soc_watts {
                output.push_str(&format!(
                    "# TYPE strix_soc_power_watts gauge\nstrix_soc_power_watts {power}\n"
                ));
            }
            if let Some(bytes) = last.host_available_bytes {
                output.push_str(&format!("# TYPE strix_host_available_memory_bytes gauge\nstrix_host_available_memory_bytes {bytes}\n"));
            }
            for (name, kind, value) in [
                (
                    "strix_gpu_busy_percent",
                    "gauge",
                    last.gpu_busy_percent.map(|value| value as f64),
                ),
                (
                    "strix_gpu_temperature_celsius",
                    "gauge",
                    last.gpu_temperature_celsius,
                ),
                (
                    "strix_host_memory_pressure_10s_percent",
                    "gauge",
                    last.host_memory_pressure_percent,
                ),
                (
                    "strix_service_oom_kills_total",
                    "counter",
                    last.service_oom_kills.map(|value| value as f64),
                ),
                ("strix_kv_cache_fraction", "gauge", last.kv_cache_fraction),
            ] {
                if let Some(value) = value {
                    output.push_str(&format!("# TYPE {name} {kind}\n{name} {value}\n"));
                }
            }
            if let Some(counts) = &last.request_counts {
                for (outcome, count) in [
                    ("finished", counts.finished),
                    ("completed", counts.completed),
                    ("failed", counts.failed),
                    ("cancelled", counts.cancelled),
                ] {
                    if let Some(count) = count {
                        let name = format!("strix_runtime_requests_{outcome}_total");
                        output.push_str(&format!("# TYPE {name} counter\n{name} {count}\n"));
                    }
                }
            }
        }
    }
    Ok((
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        output,
    ))
}
