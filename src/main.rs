#![forbid(unsafe_code)]

mod controller;
mod controller_api;
mod controller_driver;
mod controller_transport;
mod podman_artifact_worker;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use controller::optional_path;
use controller_api::{ApiError, ApiResult};
use controller_transport::{ControllerClient, ControllerLink, TlsListener};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use strix_manager::{domain, host, now, random, store::Store};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use tokio_stream::StreamExt;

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
    controller: ControllerLink,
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

fn controller_unavailable() -> ApiError {
    ApiError(StatusCode::BAD_GATEWAY, "controller_unavailable")
}

async fn forward(app: &App, request: Request) -> ApiResult<Response> {
    let path = request.uri().path();
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let mut upstream = Request::builder()
        .method(request.method())
        .uri(format!("{}{path}", controller_api::PREFIX));
    for name in [header::CONTENT_TYPE.as_str(), "idempotency-key"] {
        if let Some(value) = request.headers().get(name) {
            upstream = upstream.header(name, value);
        }
    }
    let request = upstream
        .body(if request.method() == Method::POST {
            request.into_body()
        } else {
            Body::empty()
        })
        .map_err(|_| controller_unavailable())?;
    let response = app.controller.send(request).await.map_err(|error| {
        eprintln!("controller request failed: {error}");
        controller_unavailable()
    })?;
    if response.status() == StatusCode::UNAUTHORIZED {
        eprintln!("controller rejected its client credential");
        return Err(controller_unavailable());
    }
    let mut output = Response::builder().status(response.status());
    if let Some(content_type) = response.headers().get(header::CONTENT_TYPE) {
        output = output.header(header::CONTENT_TYPE, content_type);
    }
    output
        .body(response.into_body())
        .map_err(|_| controller_unavailable())
}

async fn status(State(app): State<Shared>, mut request: Request) -> ApiResult<Response> {
    let role = app.access(request.headers(), false)?;
    // The browser router handles HEAD after the role has been added to the response.
    *request.method_mut() = Method::GET;
    let response = forward(&app, request).await?;
    if !response.status().is_success() {
        return Ok(response);
    }
    let bytes = tokio::time::timeout(
        Duration::from_secs(5),
        to_bytes(response.into_body(), 8 * 1024 * 1024),
    )
    .await
    .map_err(|_| controller_unavailable())?
    .map_err(|_| controller_unavailable())?;
    let mut status: serde_json::Map<String, Value> =
        serde_json::from_slice(&bytes).map_err(|_| controller_unavailable())?;
    status.insert("role".into(), json!(role.name()));
    Ok(Json(status).into_response())
}

async fn operation(State(app): State<Shared>, request: Request) -> ApiResult<Response> {
    app.access(request.headers(), request.method() == Method::POST)?;
    forward(&app, request).await
}

async fn events(State(app): State<Shared>, request: Request) -> ApiResult<Response> {
    app.access(request.headers(), false)?;
    let permit = app
        .streams
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS, "stream_limit"))?;
    let headers = request.headers().clone();
    let started = tokio::time::Instant::now();
    let response = forward(&app, request).await?;
    if !response.status().is_success() {
        return Ok(response);
    }
    let (parts, body) = response.into_parts();
    let updates = body.into_data_stream().take_while(move |_| {
        let _permit = &permit;
        started.elapsed() < Duration::from_secs(60) && app.access(&headers, false).is_ok()
    });
    Ok(Response::from_parts(parts, Body::from_stream(updates)))
}

async fn metrics(State(app): State<Shared>, request: Request) -> ApiResult<Response> {
    let headers = request.headers();
    let viewer_token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| bool::from(token.as_bytes().ct_eq(app.viewer.as_bytes())));
    if !viewer_token {
        app.access(headers, false)?;
    }
    forward(&app, request).await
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
        .route("/api/v1/catalog", get(operation))
        .route("/api/v1/models", post(operation))
        .route("/api/v1/hub/search", post(operation))
        .route("/api/v1/hub/models", post(operation))
        .route("/api/v1/runtimes", post(operation))
        .route("/api/v1/runtime-setup/strata-qwen4", post(operation))
        .route("/api/v1/runtime-setup/strata-inkling", post(operation))
        .route("/api/v1/runtime-setup/llama-cpp", post(operation))
        .route("/api/v1/runtime-setup/vllm", post(operation))
        .route("/api/v1/runtime-setup/image", post(operation))
        .route("/api/v1/runtime-setup/check", post(operation))
        .route("/api/v1/runtime-setup/save", post(operation))
        .route("/api/v1/runtime-setup/tuning", post(operation))
        .route("/api/v1/preview", post(operation))
        .route("/api/v1/profiles", post(operation))
        .route("/api/v1/jobs", post(operation))
        .route("/api/v1/jobs/{id}/log", get(operation))
        .route("/api/v1/jobs/{id}/cancel", post(operation))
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

fn controller_listen() -> strix_manager::store::Result<SocketAddr> {
    Ok(std::env::var("STRIX_CONTROLLER_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8091".into())
        .parse()?)
}

fn controller_healthcheck() -> strix_manager::store::Result<()> {
    let mut address = controller_listen()?;
    match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            address.set_ip(std::net::Ipv4Addr::LOCALHOST.into())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            address.set_ip(std::net::Ipv6Addr::LOCALHOST.into())
        }
        _ => {}
    }
    std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    Ok(())
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Mode {
    Combined,
    Console,
    Controller,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let arguments: Vec<_> = std::env::args_os().collect();
    if arguments.len() == 2 && arguments[1] == "healthcheck" {
        if std::env::var("STRIX_HEALTHCHECK_MODE").as_deref() == Ok("controller") {
            return controller_healthcheck();
        }
        return Ok(healthcheck()?);
    }
    if arguments.len() == 3 && arguments[1] == "healthcheck" && arguments[2] == "controller" {
        return controller_healthcheck();
    }
    if arguments
        .get(1)
        .is_some_and(|arg| arg == "podman-artifact-worker")
    {
        return podman_artifact_worker::run(&arguments[2..]).await;
    }
    if arguments.get(1).is_some_and(|arg| {
        arg == "import-worker" || arg == "verify-worker" || arg == "delete-model-worker"
    }) {
        use tokio::io::AsyncReadExt;
        let [_, _, id, revision, operator_plan @ ..] = arguments.as_slice() else {
            return Err("artifact worker requires MODEL_ID REVISION".into());
        };
        let id = id.to_str().ok_or("invalid model identifier")?;
        let revision = revision.to_str().ok_or("invalid model revision")?;
        let mut approval = Vec::new();
        tokio::fs::File::open("/run/strix-import/approval.json")
            .await?
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut approval)
            .await?;
        let (policy, model) = match operator_plan {
            [] => strix_manager::import_worker::select_model(&approval, id, revision)?,
            [plan] => strix_manager::import_worker::select_operator_model(
                &approval,
                plan.to_str().ok_or("invalid runtime plan")?,
                id,
                revision,
            )?,
            _ => return Err("too many artifact worker arguments".into()),
        };
        if arguments[1] == "delete-model-worker" {
            return Ok(strix_manager::artifacts::delete_model(
                &policy,
                &model,
                Path::new("/var/lib/strix-models"),
                nix::unistd::geteuid().as_raw(),
            )?);
        }
        let verify = arguments[1] == "verify-worker";
        let ca = if !verify
            && matches!(
                model.source,
                strix_manager::domain::Source::HuggingFace { .. }
            ) {
            match tokio::fs::File::open("/run/strix-import/hub-ca.pem").await {
                Ok(file) => {
                    let mut ca = Vec::new();
                    file.take(4 * 1024 * 1024 + 1).read_to_end(&mut ca).await?;
                    Some(ca)
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && !operator_plan.is_empty() =>
                {
                    Some(tokio::fs::read("/etc/ssl/certs/ca-certificates.crt").await?)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            }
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
    let (mode, demo) = match arguments.as_slice() {
        [_] => (Mode::Combined, false),
        [_, option] if option == "--demo" => (Mode::Combined, true),
        [_, mode] if mode == "console" => (Mode::Console, false),
        [_, mode, option] if mode == "console" && option == "--demo" => (Mode::Console, true),
        [_, mode] if mode == "controller" => (Mode::Controller, false),
        [_, mode, option] if mode == "controller" && option == "--demo" => (Mode::Controller, true),
        _ => return Err("usage: strix-manager [--demo] | {console,controller} [--demo]".into()),
    };
    let component = if mode == Mode::Controller {
        "controller"
    } else {
        "console"
    };
    if nix::unistd::geteuid().is_root() {
        if std::env::var("STRIX_ALLOW_ROOT").as_deref() != Ok("1") {
            return Err(format!(
                "run the {component} as an unprivileged account or set STRIX_ALLOW_ROOT=1"
            )
            .into());
        }
        eprintln!("warning: {component} is running as root");
    }
    if mode == Mode::Controller {
        return run_controller_mode(demo).await;
    }
    if mode == Mode::Combined
        && matches!(
            std::env::var("STRIX_BACKEND").as_deref(),
            Ok("podman-experimental" | "kubernetes-experimental" | "driver-fixture")
        )
    {
        return Err("portable backends require separate controller and console commands".into());
    }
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
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let local = match mode {
        Mode::Combined => Some(controller::start(demo, None)?),
        _ => None,
    };
    let controller = match &local {
        Some(local) => ControllerLink::Local(controller_api::operations(local.engine.clone())),
        None => {
            let credential = controller_transport::credential()?;
            if credential == viewer || credential == operator {
                return Err("controller credential must differ from browser credentials".into());
            }
            ControllerLink::Remote(Box::new(ControllerClient::from_env(credential)?))
        }
    };
    let app = Arc::new(App {
        controller,
        origin,
        operator,
        viewer,
        secure,
        sessions: Default::default(),
        streams: Arc::new(Semaphore::new(16)),
    });
    println!("Strix Manager listening on {listen} (demo={demo})");
    serve(listener, router(app)).await
}

async fn run_controller_mode(demo: bool) -> strix_manager::store::Result<()> {
    use strix_manager::transport_tls::InternalTransport;

    let listen = controller_listen()?;
    let transport = InternalTransport::from_env("STRIX_CONTROLLER_TRANSPORT")?;
    let tls = controller_transport::server_tls()?;
    match transport {
        InternalTransport::Tls if tls.is_none() && (!demo || !listen.ip().is_loopback()) => {
            return Err("controller requires TLS outside loopback demo mode".into());
        }
        InternalTransport::Mesh => {
            if tls.is_some() {
                return Err("controller TLS files are incompatible with mesh transport".into());
            }
            let private = match listen.ip() {
                IpAddr::V4(ip) => ip.is_private(),
                IpAddr::V6(ip) => ip.is_unique_local(),
            };
            if !listen.ip().is_loopback() && !private {
                return Err("controller mesh listener requires a private or loopback IP".into());
            }
        }
        _ => {}
    }
    let credential = controller_transport::credential()?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let controller = controller::start(demo, Some(&credential))?;
    let address = listener.local_addr()?;
    let router = controller_api::authenticated(
        controller_api::operations(controller.engine.clone()),
        credential,
    );
    println!(
        "Strix Controller listening on {address} (demo={demo}, tls={})",
        tls.is_some()
    );
    match tls {
        Some(tls) => serve(TlsListener::new(listener, tls), router).await,
        None => serve(listener, router).await,
    }
}

async fn serve(
    listener: impl axum::serve::Listener<Addr = SocketAddr>,
    router: Router,
) -> strix_manager::store::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let (shutdown, receiver) = tokio::sync::oneshot::channel::<()>();
    let mut server = tokio::spawn(async move {
        axum::serve(listener, router)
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
