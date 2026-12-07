#![forbid(unsafe_code)]

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path as RoutePath, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        Html, IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use strix_manager::{
    domain::{self, Action, Model, Profile, Runtime},
    engine::{Catalog, Engine},
    host::{self, Client},
    kubernetes_backend::{Config as KubernetesConfig, KubernetesBackend},
    now,
    podman_backend::{Config as PodmanConfig, PodmanBackend},
    random,
    store::{Enqueue, Store},
};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use tokio_stream::{StreamExt, wrappers::WatchStream};

type ApiResult<T> = Result<T, ApiError>;

struct ApiError(StatusCode, &'static str);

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

#[derive(Copy, Clone, Eq, PartialEq)]
enum Role {
    Viewer,
    Operator,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
        }
    }
}

struct Session {
    role: Role,
    expires: i64,
}

struct App {
    engine: Engine,
    origin: String,
    secure: bool,
    operator: String,
    viewer: String,
    sessions: Mutex<HashMap<String, Session>>,
    streams: Arc<Semaphore>,
}

type Shared = Arc<App>;

impl App {
    fn check_origin(&self, headers: &HeaderMap) -> ApiResult<()> {
        if headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            != Some(self.origin.as_str())
        {
            return Err(ApiError(StatusCode::FORBIDDEN, "origin_mismatch"));
        }
        Ok(())
    }

    fn cookie_name(&self) -> &str {
        if self.secure {
            "__Host-strix"
        } else {
            "strix-demo"
        }
    }

    fn session_id<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        headers
            .get(header::COOKIE)?
            .to_str()
            .ok()?
            .split(';')
            .find_map(|cookie| {
                let (name, value) = cookie.trim().split_once('=')?;
                (name == self.cookie_name() && domain::hex_len(value, 64)).then_some(value)
            })
    }

    fn access(&self, headers: &HeaderMap, mutation: bool) -> ApiResult<Role> {
        if mutation {
            self.check_origin(headers)?;
        }
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "session_error"))?;
        let valid = self
            .session_id(headers)
            .and_then(|key| sessions.get(key))
            .filter(|session| session.expires > now());
        let role = valid
            .ok_or(ApiError(StatusCode::UNAUTHORIZED, "sign_in_required"))?
            .role;
        if mutation && role != Role::Operator {
            return Err(ApiError(StatusCode::FORBIDDEN, "operator_required"));
        }
        Ok(role)
    }

    fn cookie(&self, value: &str, age: u64) -> HeaderValue {
        let secure = if self.secure { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{}={value}; Path=/; Max-Age={age}; HttpOnly; SameSite=Strict{secure}",
            self.cookie_name()
        ))
        .expect("static cookie attributes and hex token")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    token: String,
}

async fn login(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(input): Json<Credentials>,
) -> ApiResult<impl IntoResponse> {
    app.check_origin(&headers)?;
    let role = if bool::from(input.token.as_bytes().ct_eq(app.operator.as_bytes())) {
        Role::Operator
    } else if bool::from(input.token.as_bytes().ct_eq(app.viewer.as_bytes())) {
        Role::Viewer
    } else {
        return Err(ApiError(StatusCode::UNAUTHORIZED, "invalid_credentials"));
    };
    let id = random().map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "session_error"))?;
    let mut sessions = app
        .sessions
        .lock()
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "session_error"))?;
    sessions.retain(|_, session| session.expires > now());
    if let Some(previous) = app.session_id(&headers) {
        sessions.remove(previous);
    }
    if sessions.len() >= 128 {
        return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "session_limit"));
    }
    sessions.insert(
        id.clone(),
        Session {
            role,
            expires: now() + 8 * 3600,
        },
    );
    Ok((
        [(header::SET_COOKIE, app.cookie(&id, 8 * 3600))],
        Json(json!({"role":role.name()})),
    ))
}

async fn logout(State(app): State<Shared>, headers: HeaderMap) -> ApiResult<impl IntoResponse> {
    app.check_origin(&headers)?;
    if let Some(id) = app.session_id(&headers) {
        app.sessions
            .lock()
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "session_error"))?
            .remove(id);
    }
    Ok((
        [(header::SET_COOKIE, app.cookie("", 0))],
        StatusCode::NO_CONTENT,
    ))
}

async fn status(State(app): State<Shared>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let role = app.access(&headers, false)?;
    let store = app.engine.store().map_err(db_error)?;
    let deployment = store.deployment().map_err(db_error)?;
    let active_profile = deployment
        .active
        .as_ref()
        .map(|id| store.profile(id))
        .transpose()
        .map_err(db_error)?
        .flatten();
    let history = store.history().map_err(db_error)?;
    Ok(Json(json!({
        "role": role.name(), "simulated": app.engine.demo(), "now": now(),
        "deployment": deployment, "jobs":store.jobs().map_err(db_error)?,
        "active_profile":active_profile, "history":history, "benchmarks":store.benchmarks().map_err(db_error)?,
    })))
}

async fn catalog(State(app): State<Shared>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    app.access(&headers, false)?;
    let store = app.engine.store().map_err(db_error)?;
    let runtimes: Vec<_> = store
        .runtimes()
        .map_err(db_error)?
        .into_iter()
        .map(|runtime| json!({"approved":app.engine.approved(&runtime), "manifest":runtime}))
        .collect();
    Ok(Json(json!({
        "models":store.models().map_err(db_error)?,"runtimes":runtimes,
        "profiles":store.profiles().map_err(db_error)?, "imports":store.imports().map_err(db_error)?,
        "hub_discovery": app.engine.hub_discovery_enabled()
    })))
}

async fn register_model(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(model): Json<Model>,
) -> ApiResult<StatusCode> {
    app.access(&headers, true)?;
    if !model.valid() {
        return Err(rejected("invalid_artifact_manifest"));
    }
    if !app
        .engine
        .store()
        .map_err(db_error)?
        .save_model(&model)
        .map_err(db_error)?
    {
        return Err(ApiError(StatusCode::CONFLICT, "immutable_revision"));
    }
    app.engine.changed();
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
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(input): Json<HubSearch>,
) -> ApiResult<Json<strix_manager::hub::GgufRepository>> {
    app.access(&headers, true)?;
    Ok(Json(
        app.engine.hub_search(input.repo).await.map_err(rejected)?,
    ))
}

async fn hub_add(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(input): Json<HubAdd>,
) -> ApiResult<Json<Value>> {
    app.access(&headers, true)?;
    let plan = app
        .engine
        .hub_add(input.repo, input.commit, input.path)
        .await
        .map_err(rejected)?;
    Ok(Json(
        json!({"model": plan.model.reference, "profile": plan.profile.id}),
    ))
}

async fn register_runtime(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(runtime): Json<Runtime>,
) -> ApiResult<StatusCode> {
    app.access(&headers, true)?;
    if !runtime.valid() {
        return Err(rejected("invalid_runtime_manifest"));
    }
    if !app
        .engine
        .store()
        .map_err(db_error)?
        .save_runtime(&runtime)
        .map_err(db_error)?
    {
        return Err(ApiError(StatusCode::CONFLICT, "immutable_revision"));
    }
    app.engine.changed();
    Ok(StatusCode::CREATED)
}

fn preview_profile(app: &App, profile: &Profile) -> ApiResult<Value> {
    let store = app.engine.store().map_err(db_error)?;
    let model = store
        .model(&profile.model)
        .map_err(db_error)?
        .ok_or(rejected("model_missing"))?;
    let runtime = store
        .runtime(&profile.runtime)
        .map_err(db_error)?
        .ok_or(rejected("runtime_missing"))?;
    let preview =
        domain::preview(&model, &runtime, profile, app.engine.demo()).map_err(rejected)?;
    Ok(
        json!({"estimate":preview,"approved":app.engine.approved(&runtime),
        "profile_approved":app.engine.profile_approved(&model, &runtime, profile),
        "imported":store.imported(&model.reference).map_err(db_error)?,
        "active_profile":store.deployment().map_err(db_error)?.active}),
    )
}

async fn preview(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(profile): Json<Profile>,
) -> ApiResult<Json<Value>> {
    app.access(&headers, true)?;
    Ok(Json(preview_profile(&app, &profile)?))
}

async fn save_profile(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(profile): Json<Profile>,
) -> ApiResult<StatusCode> {
    app.access(&headers, true)?;
    preview_profile(&app, &profile)?;
    if !app
        .engine
        .store()
        .map_err(db_error)?
        .save_profile(&profile)
        .map_err(db_error)?
    {
        return Err(ApiError(StatusCode::CONFLICT, "profile_already_exists"));
    }
    app.engine.changed();
    Ok(StatusCode::CREATED)
}

async fn enqueue(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> ApiResult<impl IntoResponse> {
    app.access(&headers, true)?;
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
    match app
        .engine
        .store()
        .map_err(db_error)?
        .enqueue(key, &action)
        .map_err(db_error)?
    {
        Enqueue::Accepted(id) => {
            app.engine.notice.notify_one();
            app.engine.changed();
            Ok((StatusCode::ACCEPTED, Json(json!({"job_id":id}))))
        }
        Enqueue::Conflict => Err(ApiError(StatusCode::CONFLICT, "idempotency_conflict")),
        Enqueue::Full => Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "queue_full")),
    }
}

async fn cancel(
    State(app): State<Shared>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    app.access(&headers, true)?;
    if !app
        .engine
        .store()
        .map_err(db_error)?
        .cancel(id)
        .map_err(db_error)?
    {
        return Err(ApiError(StatusCode::CONFLICT, "job_not_cancellable"));
    }
    app.engine.changed();
    Ok(StatusCode::NO_CONTENT)
}

async fn job_log(
    State(app): State<Shared>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    app.access(&headers, false)?;
    let (job, events) = app
        .engine
        .store()
        .map_err(db_error)?
        .job_log(id)
        .map_err(db_error)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "job_not_found"))?;
    Ok(Json(json!({"job":job,"events":events})))
}

async fn events(State(app): State<Shared>, headers: HeaderMap) -> ApiResult<impl IntoResponse> {
    app.access(&headers, false)?;
    let permit = app
        .streams
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS, "stream_limit"))?;
    let clock = strix_manager::now();
    let updates = WatchStream::new(app.engine.version.subscribe())
        .take_while(move |_| now() < clock + 60 && app.access(&headers, false).is_ok())
        .map(move |revision| {
            let _permit = &permit;
            Ok::<_, Infallible>(Event::default().event("changed").data(revision.to_string()))
        });
    Ok(Sse::new(updates).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn metrics(State(app): State<Shared>, headers: HeaderMap) -> ApiResult<impl IntoResponse> {
    let viewer_token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| bool::from(token.as_bytes().ct_eq(app.viewer.as_bytes())));
    if !viewer_token {
        app.access(&headers, false)?;
    }
    let store = app.engine.store().map_err(db_error)?;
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

async fn hardening(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

fn router(app: Shared) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/app.js"),
                )
            }),
        )
        .route(
            "/app.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/app.css"),
                )
            }),
        )
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/v1/login", post(login))
        .route("/api/v1/logout", post(logout))
        .route("/api/v1/status", get(status))
        .route("/api/v1/catalog", get(catalog))
        .route("/api/v1/models", post(register_model))
        .route("/api/v1/hub/search", post(hub_search))
        .route("/api/v1/hub/models", post(hub_add))
        .route("/api/v1/runtimes", post(register_runtime))
        .route("/api/v1/preview", post(preview))
        .route("/api/v1/profiles", post(save_profile))
        .route("/api/v1/jobs", post(enqueue))
        .route("/api/v1/jobs/{id}/log", get(job_log))
        .route("/api/v1/jobs/{id}/cancel", post(cancel))
        .route("/api/v1/events", get(events))
        .route("/metrics", get(metrics))
        .layer(DefaultBodyLimit::max(55_000))
        .layer(axum::middleware::from_fn(hardening))
        .with_state(app)
}

fn configured_origin(value: &str, secure: bool) -> bool {
    let Ok(uri) = value.parse::<axum::http::Uri>() else {
        return false;
    };
    uri.authority()
        .is_some_and(|authority| !authority.as_str().contains('@'))
        && uri.scheme_str() == Some(if secure { "https" } else { "http" })
        && uri.query().is_none()
        && uri.path() == "/"
        && !value.ends_with('/')
}

fn optional_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn catalog_file(path: &Path) -> Result<Catalog, Box<dyn std::error::Error + Send + Sync>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(1_048_577)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 {
        return Err("catalog exceeds size limit".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn podman_config(path: &Path) -> Result<PodmanConfig, Box<dyn std::error::Error + Send + Sync>> {
    use nix::{
        fcntl::{OFlag, open},
        sys::stat::Mode,
    };
    use std::{io::Read, os::unix::fs::MetadataExt};
    if !path.is_absolute() || path.canonicalize()?.as_path() != path {
        return Err("Podman config path must be absolute and canonical".into());
    }
    let uid = nix::unistd::geteuid().as_raw();
    for parent in path.ancestors().skip(1) {
        let metadata = std::fs::metadata(parent)?;
        if !metadata.is_dir()
            || (metadata.uid() != 0 && metadata.uid() != uid)
            || metadata.mode() & 0o022 != 0
        {
            return Err("Podman config parent is not trusted".into());
        }
    }
    let file = std::fs::File::from(open(
        path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || (metadata.uid() != 0 && metadata.uid() != uid)
        || metadata.mode() & 0o022 != 0
        || metadata.nlink() != 1
        || metadata.len() > 1_048_576
    {
        return Err("Podman config is not trusted".into());
    }
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 {
        return Err("Podman config exceeds size limit".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// Kubernetes ConfigMap projections use a kubelet-managed symlink. Trust the
/// containing directories and the opened file's owner and mode, not its name.
fn kubernetes_config(
    path: &Path,
) -> Result<KubernetesConfig, Box<dyn std::error::Error + Send + Sync>> {
    use std::{io::Read, os::unix::fs::MetadataExt};
    if !path.is_absolute() {
        return Err("Kubernetes config path must be absolute".into());
    }
    let uid = nix::unistd::geteuid().as_raw();
    for parent in path.ancestors().skip(1) {
        let metadata = std::fs::metadata(parent)?;
        if !metadata.is_dir()
            || (metadata.uid() != 0 && metadata.uid() != uid)
            || metadata.mode() & 0o022 != 0
        {
            return Err("Kubernetes config parent is not trusted".into());
        }
    }
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || (metadata.uid() != 0 && metadata.uid() != uid)
        || metadata.mode() & 0o022 != 0
        || metadata.nlink() != 1
        || metadata.len() > 1_048_576
    {
        return Err("Kubernetes config is not trusted".into());
    }
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 {
        return Err("Kubernetes config exceeds size limit".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn healthcheck() -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};

    let port = std::env::var("STRIX_LISTEN")
        .ok()
        .and_then(|value| value.parse::<SocketAddr>().ok())
        .map_or(8090, |address| address.port());
    let wait = Duration::from_secs(1);
    let mut connection =
        std::net::TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), wait)?;
    connection.set_read_timeout(Some(wait))?;
    connection.set_write_timeout(Some(wait))?;
    connection.write_all(b"GET /healthz HTTP/1.0\r\n\r\n")?;
    let mut status = String::new();
    BufReader::new(connection.take(128)).read_line(&mut status)?;
    if status.split_ascii_whitespace().nth(1) == Some("204") {
        Ok(())
    } else {
        Err(std::io::Error::other("console liveness check failed"))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let arguments: Vec<_> = std::env::args_os().collect();
    if arguments.len() == 2 && arguments[1] == "healthcheck" {
        return Ok(healthcheck()?);
    }
    if arguments
        .get(1)
        .is_some_and(|arg| arg == "import-worker" || arg == "verify-worker")
    {
        use tokio::io::AsyncReadExt;
        let [_, _, id, revision] = arguments.as_slice() else {
            return Err("usage: strix-manager import-worker MODEL_ID REVISION".into());
        };
        let id = id.to_str().ok_or("invalid model identifier")?;
        let revision = revision.to_str().ok_or("invalid model revision")?;
        let mut approval = Vec::new();
        tokio::fs::File::open("/run/strix-import/approval.json")
            .await?
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut approval)
            .await?;
        let (policy, model) = strix_manager::import_worker::select_model(&approval, id, revision)?;
        let verify = arguments[1] == "verify-worker";
        let ca = if !verify
            && matches!(
                model.source,
                strix_manager::domain::Source::HuggingFace { .. }
            ) {
            let mut ca = Vec::new();
            tokio::fs::File::open("/run/strix-import/hub-ca.pem")
                .await?
                .take(4 * 1024 * 1024 + 1)
                .read_to_end(&mut ca)
                .await?;
            Some(ca)
        } else {
            None
        };
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let cancelled = Box::pin(async move {
            tokio::select! { _ = terminate.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        });
        if verify {
            strix_manager::import_worker::verify(
                policy,
                model,
                Path::new("/var/lib/strix-models"),
                nix::unistd::geteuid().as_raw(),
                cancelled,
            )
            .await?;
        } else {
            strix_manager::import_worker::import(
                policy,
                model,
                Path::new("/var/lib/strix-models"),
                Path::new("/var/lib/strix-source"),
                nix::unistd::geteuid().as_raw(),
                ca.as_deref(),
                cancelled,
            )
            .await?;
        }
        return Ok(());
    }
    if arguments.get(1).is_some_and(|arg| arg == "backup") {
        let [_, _, source, target] = arguments.as_slice() else {
            return Err("usage: strix-manager backup SOURCE DESTINATION".into());
        };
        if !Path::new(source).is_file() || Path::new(target).exists() {
            return Err("source must exist and destination must be new".into());
        }
        Store::open(Path::new(source), false)?.backup(Path::new(target))?;
        return Ok(());
    }
    let demo = arguments.get(1).is_some_and(|arg| arg == "--demo") && arguments.len() == 2;
    if !demo && arguments.len() != 1 {
        return Err("usage: strix-manager [--demo]".into());
    }
    if nix::unistd::geteuid().is_root() {
        if std::env::var("STRIX_ALLOW_ROOT").as_deref() != Ok("1") {
            return Err(
                "run the console as an unprivileged account or set STRIX_ALLOW_ROOT=1".into(),
            );
        }
        eprintln!("warning: console is running as root");
    }
    let dir = optional_path("STRIX_STATE")
        .unwrap_or_else(|| PathBuf::from(if demo { "demo-data" } else { "/state" }));
    std::fs::create_dir_all(&dir)?;
    use nix::fcntl::{Flock, FlockArg};
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("console.lock"))?;
    let _lock = Flock::lock(lock, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| error)?;
    let listen: SocketAddr = std::env::var("STRIX_LISTEN")
        .unwrap_or("127.0.0.1:8090".into())
        .parse()?;
    if demo && !listen.ip().is_loopback() {
        return Err("demo must bind a loopback address".into());
    }
    let origin = if demo {
        std::env::var("STRIX_ORIGIN").unwrap_or_else(|_| format!("http://{listen}"))
    } else {
        std::env::var("STRIX_ORIGIN")?
    };
    let secure = !(demo
        || std::env::var("STRIX_ALLOW_HTTP").as_deref() == Ok("1")
            && origin.starts_with("http://"));
    if !configured_origin(&origin, secure) || (demo && origin != format!("http://{listen}")) {
        return Err("invalid external origin".into());
    }
    let operator =
        host::secret(&optional_path("STRIX_OPERATOR_FILE").ok_or("STRIX_OPERATOR_FILE missing")?)?;
    let viewer =
        host::secret(&optional_path("STRIX_VIEWER_FILE").ok_or("STRIX_VIEWER_FILE missing")?)?;
    if operator == viewer {
        return Err("viewer and operator credentials must differ".into());
    }
    let backend = std::env::var("STRIX_BACKEND").unwrap_or_else(|_| "legacy".into());
    if !(backend == "legacy"
        || !demo
            && matches!(
                backend.as_str(),
                "podman-experimental" | "kubernetes-experimental"
            ))
    {
        return Err("invalid STRIX_BACKEND".into());
    }
    let client = if demo || backend != "legacy" {
        None
    } else {
        Some(Client {
            socket: optional_path("STRIX_SOCKET")
                .unwrap_or_else(|| PathBuf::from("/host/control.sock")),
            secret: host::secret(
                &optional_path("STRIX_BROKER_TOKEN_FILE")
                    .ok_or("STRIX_BROKER_TOKEN_FILE missing")?,
            )?,
        })
    };
    let catalog = if let Some(path) = optional_path("STRIX_CATALOG_FILE") {
        catalog_file(&path)?
    } else if demo {
        serde_json::from_str(include_str!("../fixtures/catalog.json"))?
    } else {
        return Err("STRIX_CATALOG_FILE missing".into());
    };
    let store = Store::open(&dir.join("console.sqlite"), true)?;
    let engine = if backend == "podman-experimental" {
        let path = optional_path("STRIX_PODMAN_CONFIG").ok_or("STRIX_PODMAN_CONFIG missing")?;
        let backend = PodmanBackend::new(podman_config(&path)?)?;
        eprintln!("warning: experimental Podman backend is not hardware-qualified");
        Engine::with_backend(store, Arc::new(backend), catalog)?
    } else if backend == "kubernetes-experimental" {
        let path =
            optional_path("STRIX_KUBERNETES_CONFIG").ok_or("STRIX_KUBERNETES_CONFIG missing")?;
        let backend = KubernetesBackend::new(kubernetes_config(&path)?)?;
        eprintln!("warning: experimental Kubernetes backend is not cluster or hardware qualified");
        Engine::with_backend(store, Arc::new(backend), catalog)?
    } else {
        Engine::new(store, client, &dir, catalog)?
    };
    tokio::spawn(engine.clone().work());
    tokio::spawn(engine.clone().monitor());
    let app = Arc::new(App {
        engine,
        origin,
        operator,
        viewer,
        secure,
        sessions: Default::default(),
        streams: Arc::new(Semaphore::new(16)),
    });
    let listener = tokio::net::TcpListener::bind(listen).await?;
    println!("Strix Manager listening on {listen} (demo={demo})");
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let (shutdown, receiver) = tokio::sync::oneshot::channel::<()>();
    let mut server = tokio::spawn(async move {
        axum::serve(listener, router(app))
            .with_graceful_shutdown(async {
                let _ = receiver.await;
            })
            .await
    });
    tokio::select! {
        result = &mut server => result??,
        _ = async { tokio::select! { _ = terminate.recv() => {}, _ = tokio::signal::ctrl_c() => {} } } => {
            let _ = shutdown.send(());
            match tokio::time::timeout(Duration::from_secs(8), &mut server).await {
                Ok(result) => result??,
                Err(_) => server.abort(),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn kubernetes_config_accepts_trusted_projection_and_rejects_writable_file() {
        let root = std::env::current_dir().unwrap().join(format!(
            ".strix-config-test-{}",
            strix_manager::random().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let data = root.join("data");
        std::fs::create_dir(&data).unwrap();
        let target = data.join("backend.json");
        let value = serde_json::json!({"api_host":"127.0.0.1","api_port":443,"ca_path":"/ca","token_path":"/token","journal":"/journal","workload":{"namespace":"strix","installation":"node-1","storage":{"mode":"existing","claim":"models"},"gpu_resource":"amd.com/gpu","credential_secret":"runtime-key","run_as_uid":1000,"run_as_gid":1000,"service_port":8080,"service_cluster_ip":"10.0.0.20"},"import":{"image":"example.org/worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","approval_config_map":"approval","offline_source_claim":null},"existing_claim_uid":"claim-1","service_uid":"service-1","gateway_control":"127.0.0.1:9091","gateway_credential":"/gateway","provider_credential":"/provider","plans":[]});
        std::fs::write(&target, value.to_string()).unwrap();
        let projected = root.join("backend.json");
        symlink("data/backend.json", &projected).unwrap();
        assert!(kubernetes_config(&projected).is_ok());
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(kubernetes_config(&projected).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
