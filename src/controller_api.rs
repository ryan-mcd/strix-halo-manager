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
use std::{convert::Infallible, sync::Arc, time::Duration};
use strix_manager::{
    domain::{self, Action, Model, Profile, Runtime},
    engine::Engine,
    now,
    orchestration::ApprovedPlan,
    store::{self, Deployment, Enqueue, Job},
    telemetry::{Benchmark, Sample},
};
use subtle::ConstantTimeEq;
use tokio_stream::{StreamExt, wrappers::WatchStream};

pub(crate) const PREFIX: &str = "/internal/v1";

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
    let runtimes: Vec<_> = store
        .runtimes()
        .map_err(db_error)?
        .into_iter()
        .map(|runtime| json!({"approved":engine.approved(&runtime), "manifest":runtime}))
        .collect();
    Ok(Json(json!({
        "models":store.models().map_err(db_error)?,"runtimes":runtimes,
        "profiles":store.profiles().map_err(db_error)?, "imports":store.imports().map_err(db_error)?,
        "hub_discovery": engine.hub_discovery_enabled()
    })))
}

async fn register_model(
    State(engine): State<Engine>,
    Json(model): Json<Model>,
) -> ApiResult<StatusCode> {
    if !model.valid() {
        return Err(rejected("invalid_artifact_manifest"));
    }
    if !engine
        .store()
        .map_err(db_error)?
        .save_model(&model)
        .map_err(db_error)?
    {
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
    Json(runtime): Json<Runtime>,
) -> ApiResult<StatusCode> {
    if !runtime.valid() {
        return Err(rejected("invalid_runtime_manifest"));
    }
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
            engine.approved(&plan.runtime),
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
    if !engine
        .store()
        .map_err(db_error)?
        .save_profile(&plan.profile)
        .map_err(db_error)?
    {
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
        Action::Import { model } if !model.valid() => return Err(rejected("invalid_revision")),
        Action::Stage { profile } | Action::Activate { profile } if !domain::id(profile) => {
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
