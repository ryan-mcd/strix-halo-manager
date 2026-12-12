//! A bounded admission gate for the inference traffic between a trusted gateway
//! and a fixed local provider. It does not store prompts or replies; the fixed
//! synthetic benchmark inspects streamed events only to derive measurements.
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Request, Response, StatusCode, header},
    routing::{any, post},
};
use hyper::{client::conn::http1, header::HeaderName};
use hyper_util::rt::TokioIo;
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpStream, sync::Notify};
use tokio_stream::StreamExt;

const MAX_IN_FLIGHT: usize = 256;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum GateMode {
    #[default]
    Open,
    Draining,
    Held,
    Persistent,
    Suspended,
}

#[derive(Default)]
struct Counts {
    mode: GateMode,
    active: usize,
    generation: u64,
}

#[derive(Default)]
pub struct AdmissionGate {
    counts: Mutex<Counts>,
    changed: Notify,
}

struct RequestPermit(Arc<AdmissionGate>);

impl Drop for RequestPermit {
    fn drop(&mut self) {
        if let Ok(mut counts) = self.0.counts.lock() {
            counts.active -= 1;
            self.0.changed.notify_waiters();
        }
    }
}

/// Holding this capability keeps admission closed. Dropping it restores the
/// state before the drain, including on cancellation or timeout.
pub struct ClosedGate {
    gate: Arc<AdmissionGate>,
    armed: bool,
    restore: GateMode,
    generation: u64,
}

impl ClosedGate {
    /// Keep the gate closed after the drain request has completed. A separate
    /// authenticated resume is then needed, including after client failure.
    pub fn persist(mut self) -> Result<(), &'static str> {
        let mut counts = self.gate.counts.lock().map_err(|_| "gate_unavailable")?;
        if counts.mode != GateMode::Held || counts.generation != self.generation {
            return Err("gate_unavailable");
        }
        counts.mode = GateMode::Persistent;
        self.armed = false;
        Ok(())
    }
}

impl Drop for ClosedGate {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut counts) = self.gate.counts.lock()
            && counts.generation == self.generation
            && matches!(counts.mode, GateMode::Draining | GateMode::Held)
        {
            counts.mode = self.restore;
            self.gate.changed.notify_waiters();
        }
    }
}

impl AdmissionGate {
    /// Start closed so a gateway restart cannot admit requests during a switch.
    pub fn initially_closed() -> Self {
        Self {
            counts: Mutex::new(Counts {
                mode: GateMode::Persistent,
                active: 0,
                generation: 0,
            }),
            changed: Notify::new(),
        }
    }

    /// Resume only a persistently closed gate, never an in-progress drain.
    pub fn resume(&self) -> Result<(), &'static str> {
        let mut counts = self.counts.lock().map_err(|_| "gate_unavailable")?;
        match counts.mode {
            GateMode::Persistent | GateMode::Suspended => {
                counts.mode = GateMode::Open;
                Ok(())
            }
            GateMode::Open => Ok(()),
            GateMode::Draining | GateMode::Held => Err("gate_busy"),
        }
    }

    /// Stop admitting new requests without asserting that existing requests
    /// have completed. A later drain must still wait for them.
    fn suspend(&self) -> Result<(), &'static str> {
        let mut counts = self.counts.lock().map_err(|_| "gate_unavailable")?;
        if !matches!(counts.mode, GateMode::Suspended | GateMode::Persistent) {
            counts.generation = counts.generation.checked_add(1).ok_or("gate_unavailable")?;
            counts.mode = GateMode::Suspended;
            self.changed.notify_waiters();
        }
        Ok(())
    }

    fn persistently_closed(&self) -> Result<bool, &'static str> {
        Ok(self.counts.lock().map_err(|_| "gate_unavailable")?.mode == GateMode::Persistent)
    }

    fn admit(self: &Arc<Self>) -> Result<RequestPermit, &'static str> {
        let mut counts = self.counts.lock().map_err(|_| "gate_unavailable")?;
        if counts.mode != GateMode::Open {
            return Err("gate_closed");
        }
        if counts.active >= MAX_IN_FLIGHT {
            return Err("gate_busy");
        }
        counts.active = counts.active.checked_add(1).ok_or("gate_unavailable")?;
        Ok(RequestPermit(self.clone()))
    }

    /// Reject new requests and wait for all admitted response bodies to finish
    /// or disconnect. On timeout or cancellation, restore the previous state.
    pub async fn quiesce(self: &Arc<Self>, timeout: Duration) -> Result<ClosedGate, &'static str> {
        let (restore, generation) = {
            let mut counts = self.counts.lock().map_err(|_| "gate_unavailable")?;
            if !matches!(counts.mode, GateMode::Open | GateMode::Suspended) {
                return Err("gate_closed");
            }
            let restore = counts.mode;
            counts.generation = counts.generation.checked_add(1).ok_or("gate_unavailable")?;
            counts.mode = GateMode::Draining;
            (restore, counts.generation)
        };
        let guard = ClosedGate {
            gate: self.clone(),
            armed: true,
            restore,
            generation,
        };
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let mut counts = self.counts.lock().map_err(|_| "gate_unavailable")?;
                    if counts.mode != GateMode::Draining || counts.generation != generation {
                        return Err("gate_suspended");
                    }
                    if counts.active == 0 {
                        counts.mode = GateMode::Held;
                        return Ok::<(), &'static str>(());
                    }
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "gate_drain_timeout")??;
        Ok(guard)
    }
}

#[derive(Clone)]
struct Proxy {
    gate: Arc<AdmissionGate>,
    target: SocketAddr,
}

/// Construct a proxy to an administrator-selected loopback provider. Its
/// listener and the provider must be isolated from untrusted bypass traffic.
pub fn router(gate: Arc<AdmissionGate>, target: SocketAddr) -> Result<Router, &'static str> {
    router_with_network(gate, target, crate::provider::ProviderNetwork::HostLoopback)
}

/// Cluster-private HTTP requires an independently trusted and isolated network.
pub fn router_with_network(
    gate: Arc<AdmissionGate>,
    target: SocketAddr,
    network: crate::provider::ProviderNetwork,
) -> Result<Router, &'static str> {
    if !crate::provider::ProviderProbe::allowed_address(target, network) {
        return Err("invalid_gateway_target");
    }
    Ok(Router::new()
        .fallback(any(forward))
        .with_state(Proxy { gate, target }))
}

#[derive(Clone)]
struct Control {
    gate: Arc<AdmissionGate>,
    token: Arc<str>,
    operation: Arc<tokio::sync::Mutex<()>>,
    benchmark: Option<Arc<crate::provider::ProviderProbe>>,
}

/// Create the gateway's control plane. Bind this router to a protected loopback
/// listener, separate from the proxy listener, and keep the credential private.
pub fn control_router(gate: Arc<AdmissionGate>, token: String) -> Result<Router, &'static str> {
    control_router_inner(gate, token, None)
}

/// Enable fixed synthetic benchmarks using a separately configured provider
/// credential. Only aggregate measurements leave this gateway process.
pub fn control_router_with_benchmark(
    gate: Arc<AdmissionGate>,
    token: String,
    target: SocketAddr,
    credential: PathBuf,
) -> Result<Router, &'static str> {
    control_router_with_benchmark_network(
        gate,
        token,
        target,
        credential,
        crate::provider::ProviderNetwork::HostLoopback,
    )
}

pub fn control_router_with_benchmark_network(
    gate: Arc<AdmissionGate>,
    token: String,
    target: SocketAddr,
    credential: PathBuf,
    network: crate::provider::ProviderNetwork,
) -> Result<Router, &'static str> {
    let probe = crate::provider::ProviderProbe::new(target, credential, network)?;
    control_router_inner(gate, token, Some(Arc::new(probe)))
}

fn control_router_inner(
    gate: Arc<AdmissionGate>,
    token: String,
    benchmark: Option<Arc<crate::provider::ProviderProbe>>,
) -> Result<Router, &'static str> {
    if !crate::domain::hex_len(&token, 64) {
        return Err("invalid_gateway_control_token");
    }
    Ok(Router::new()
        .route("/v1/drain", post(control_drain))
        .route("/v1/suspend", post(control_suspend))
        .route("/v1/resume", post(control_resume))
        .route("/v1/benchmark", post(control_benchmark))
        .layer(DefaultBodyLimit::max(2048))
        .with_state(Control {
            gate,
            token: token.into(),
            operation: Arc::new(tokio::sync::Mutex::new(())),
            benchmark,
        }))
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BenchmarkRequest {
    adapter: crate::domain::Adapter,
    alias: String,
}

async fn control_benchmark(
    State(control): State<Control>,
    headers: HeaderMap,
    Json(request): Json<BenchmarkRequest>,
) -> Result<Json<crate::telemetry::BenchmarkReading>, StatusCode> {
    if !authorized(&headers, &control.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if !crate::domain::id(&request.alias)
        || !matches!(
            request.adapter,
            crate::domain::Adapter::AiBoxGgufV1
                | crate::domain::Adapter::LlamaCppLocalV1
                | crate::domain::Adapter::VllmRocmV1
                | crate::domain::Adapter::StrataHipV1
                | crate::domain::Adapter::StrataFlashNextHipV1
                | crate::domain::Adapter::StrataQwen4HipV1
                | crate::domain::Adapter::StrataInklingHipV1
        )
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let provider = control
        .benchmark
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let _operation = control.operation.lock().await;
    let _closed = control
        .gate
        .quiesce(Duration::from_secs(10))
        .await
        .map_err(|_| StatusCode::CONFLICT)?;
    let metrics = provider
        .metrics_for_adapter(request.adapter)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if metrics.active_requests != Some(0) || metrics.queued_requests != Some(0) {
        return Err(StatusCode::CONFLICT);
    }
    let reading = provider
        .benchmark(request.adapter, &request.alias)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    Ok(Json(reading))
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    use subtle::ConstantTimeEq;
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| value.as_bytes().ct_eq(token.as_bytes()).into())
}

async fn control_drain(State(control): State<Control>, headers: HeaderMap) -> StatusCode {
    if !authorized(&headers, &control.token) {
        return StatusCode::UNAUTHORIZED;
    }
    let _operation = control.operation.lock().await;
    match control.gate.persistently_closed() {
        Ok(true) => return StatusCode::NO_CONTENT,
        Ok(false) => {}
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE,
    }
    match control.gate.quiesce(Duration::from_secs(60)).await {
        Ok(closed) => match closed.persist() {
            Ok(()) => StatusCode::NO_CONTENT,
            Err(_) => StatusCode::SERVICE_UNAVAILABLE,
        },
        Err("gate_drain_timeout") => StatusCode::GATEWAY_TIMEOUT,
        Err(_) => StatusCode::CONFLICT,
    }
}

async fn control_resume(State(control): State<Control>, headers: HeaderMap) -> StatusCode {
    if !authorized(&headers, &control.token) {
        return StatusCode::UNAUTHORIZED;
    }
    let _operation = control.operation.lock().await;
    match control.gate.resume() {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::CONFLICT,
    }
}

async fn control_suspend(State(control): State<Control>, headers: HeaderMap) -> StatusCode {
    if !authorized(&headers, &control.token) {
        return StatusCode::UNAUTHORIZED;
    }
    match control.gate.suspend() {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::CONFLICT,
    }
}

/// Fixed-operation client for a separately running local gateway. The token
/// path and address are administrator configuration, never browser input.
pub struct ControlClient {
    address: SocketAddr,
    credential: PathBuf,
}

impl ControlClient {
    pub fn new(address: SocketAddr, credential: PathBuf) -> Result<Self, &'static str> {
        if !address.ip().is_loopback() || address.port() == 0 || !credential.is_absolute() {
            return Err("invalid_gateway_control_configuration");
        }
        Ok(Self {
            address,
            credential,
        })
    }

    pub async fn drain(&self) -> Result<(), &'static str> {
        self.call("/v1/drain", Duration::from_secs(65)).await
    }

    pub async fn resume(&self) -> Result<(), &'static str> {
        self.call("/v1/resume", Duration::from_secs(10)).await
    }

    pub async fn suspend(&self) -> Result<(), &'static str> {
        self.call("/v1/suspend", Duration::from_secs(10)).await
    }

    pub async fn benchmark(
        &self,
        adapter: crate::domain::Adapter,
        alias: &str,
    ) -> Result<crate::telemetry::BenchmarkReading, &'static str> {
        if !crate::domain::id(alias)
            || !matches!(
                adapter,
                crate::domain::Adapter::AiBoxGgufV1
                    | crate::domain::Adapter::LlamaCppLocalV1
                    | crate::domain::Adapter::VllmRocmV1
                    | crate::domain::Adapter::StrataHipV1
                    | crate::domain::Adapter::StrataFlashNextHipV1
                    | crate::domain::Adapter::StrataQwen4HipV1
                    | crate::domain::Adapter::StrataInklingHipV1
            )
        {
            return Err("invalid_benchmark_request");
        }
        tokio::time::timeout(Duration::from_secs(130), async {
            let token = crate::host::secret(&self.credential)
                .map_err(|_| "gateway_credential_unavailable")?;
            let stream =
                tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(self.address))
                    .await
                    .map_err(|_| "gateway_unavailable")?
                    .map_err(|_| "gateway_unavailable")?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|_| "gateway_unavailable")?;
            let _connection = Connection(tokio::spawn(connection));
            let body = serde_json::to_vec(&BenchmarkRequest {
                adapter,
                alias: alias.into(),
            })
            .map_err(|_| "gateway_control_error")?;
            let request = Request::post("/v1/benchmark")
                .header(header::HOST, self.address.to_string())
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONNECTION, "close")
                .body(Body::from(body))
                .map_err(|_| "gateway_control_error")?;
            let response = sender
                .send_request(request)
                .await
                .map_err(|_| "gateway_unavailable")?;
            if response.status() != StatusCode::OK {
                return Err("benchmark_failed_or_busy");
            }
            let bytes = axum::body::to_bytes(Body::new(response.into_body()), 16 * 1024)
                .await
                .map_err(|_| "benchmark_failed")?;
            let reading: crate::telemetry::BenchmarkReading =
                serde_json::from_slice(&bytes).map_err(|_| "benchmark_failed")?;
            if !reading.elapsed_ms.is_finite()
                || !(0.0..=100_000.0).contains(&reading.elapsed_ms)
                || reading
                    .ttft_ms
                    .is_some_and(|n| !n.is_finite() || n < 0.0 || n > reading.elapsed_ms)
                || reading.prompt_tokens.is_some_and(|n| n > 131_072)
                || reading.output_tokens.is_some_and(|n| n > 100)
                || [
                    reading.prefill_tokens_per_second,
                    reading.decode_tokens_per_second,
                ]
                .into_iter()
                .flatten()
                .any(|n| !n.is_finite() || !(0.0..=100_000_000.0).contains(&n))
                || reading.runtime_memory_bytes.is_some()
                || !reading.power_samples.is_empty()
            {
                return Err("benchmark_failed");
            }
            Ok(reading)
        })
        .await
        .map_err(|_| "benchmark_deadline")?
    }

    async fn call(&self, path: &'static str, deadline: Duration) -> Result<(), &'static str> {
        tokio::time::timeout(deadline, async {
            let token = crate::host::secret(&self.credential)
                .map_err(|_| "gateway_credential_unavailable")?;
            let stream =
                tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(self.address))
                    .await
                    .map_err(|_| "gateway_unavailable")?
                    .map_err(|_| "gateway_unavailable")?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|_| "gateway_unavailable")?;
            let _connection = Connection(tokio::spawn(connection));
            let request = Request::post(path)
                .header(header::HOST, self.address.to_string())
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONNECTION, "close")
                .body(Body::empty())
                .map_err(|_| "gateway_control_error")?;
            let response = sender
                .send_request(request)
                .await
                .map_err(|_| "gateway_unavailable")?;
            match response.status() {
                StatusCode::NO_CONTENT => Ok(()),
                StatusCode::GATEWAY_TIMEOUT => Err("gateway_drain_timeout"),
                _ => Err("gateway_control_error"),
            }
        })
        .await
        .map_err(|_| "gateway_control_deadline")?
    }
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let names: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in names {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

struct Connection(tokio::task::JoinHandle<Result<(), hyper::Error>>);
impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn forward(State(proxy): State<Proxy>, mut request: Request<Body>) -> Response<Body> {
    if request.method() == hyper::Method::CONNECT || request.headers().contains_key(header::UPGRADE)
    {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let permit = match proxy.gate.admit() {
        Ok(permit) => permit,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    strip_hop_headers(request.headers_mut());
    let stream = match tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect(proxy.target),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        _ => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let (mut sender, connection) = match http1::handshake(TokioIo::new(stream)).await {
        Ok(pair) => pair,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let connection = Connection(tokio::spawn(connection));
    let response =
        match tokio::time::timeout(Duration::from_secs(120), sender.send_request(request)).await {
            Ok(Ok(response)) => response,
            _ => return StatusCode::BAD_GATEWAY.into_response(),
        };
    let (mut parts, body) = response.into_parts();
    strip_hop_headers(&mut parts.headers);
    let stream = Body::new(body).into_data_stream().map(move |item| {
        let _held = (&permit, &connection);
        item
    });
    Response::from_parts(parts, Body::from_stream(stream))
}

use axum::response::IntoResponse;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn control_request(address: SocketAddr, path: &str, token: &str) -> String {
        let mut client = TcpStream::connect(address).await.unwrap();
        client.write_all(format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        String::from_utf8(response).unwrap()
    }

    #[tokio::test]
    async fn benchmark_rejects_busy_provider_and_reopens_gate() {
        let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_address = provider.local_addr().unwrap();
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = requests.clone();
        let app = Router::new()
            .route(
                "/metrics",
                axum::routing::get(|| async {
                    "llamacpp:requests_processing 1\nllamacpp:requests_deferred 0\n"
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move || {
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            );
        let provider_task = tokio::spawn(async move { axum::serve(provider, app).await.unwrap() });
        let root =
            std::env::temp_dir().join(format!("strix-gate-bench-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let serving = root.join("serving");
        let control = root.join("control");
        std::fs::write(&serving, "x".repeat(32)).unwrap();
        std::fs::write(&control, "a".repeat(64)).unwrap();
        let gate = Arc::new(AdmissionGate::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app =
            control_router_with_benchmark(gate.clone(), "a".repeat(64), provider_address, serving)
                .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = ControlClient::new(address, control).unwrap();
        assert!(matches!(
            client
                .benchmark(crate::domain::Adapter::AiBoxGgufV1, "fixture")
                .await,
            Err("benchmark_failed_or_busy")
        ));
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(gate.admit().is_ok());
        server.abort();
        provider_task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn control_authenticates_and_persists_drained_state() {
        let gate = Arc::new(AdmissionGate::initially_closed());
        let token = "a".repeat(64);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = control_router(gate.clone(), token.clone()).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert!(
            control_request(address, "/v1/resume", &"b".repeat(64))
                .await
                .contains("401 Unauthorized")
        );
        assert!(matches!(gate.admit(), Err("gate_closed")));
        assert!(
            control_request(address, "/v1/suspend", &"b".repeat(64))
                .await
                .contains("401 Unauthorized")
        );
        assert!(
            control_request(address, "/v1/resume", &token)
                .await
                .contains("204 No Content")
        );
        let request = gate.admit().unwrap();
        let token_copy = token.clone();
        let drain =
            tokio::spawn(async move { control_request(address, "/v1/drain", &token_copy).await });
        loop {
            if matches!(gate.admit(), Err("gate_closed")) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!drain.is_finished());
        drop(request);
        assert!(drain.await.unwrap().contains("204 No Content"));
        assert!(matches!(gate.admit(), Err("gate_closed")));
        assert!(
            control_request(address, "/v1/drain", &token)
                .await
                .contains("204 No Content")
        );
        assert!(
            control_request(address, "/v1/resume", &token)
                .await
                .contains("204 No Content")
        );
        assert!(gate.admit().is_ok());
        let credential =
            std::env::temp_dir().join(format!("strix-gate-token-{}", crate::random().unwrap()));
        std::fs::write(&credential, &token).unwrap();
        let client = ControlClient::new(address, credential.clone()).unwrap();
        let in_flight = gate.admit().unwrap();
        client.suspend().await.unwrap();
        assert!(matches!(gate.admit(), Err("gate_closed")));
        let pending_drain = tokio::spawn(async move {
            client.drain().await.unwrap();
            client
        });
        tokio::task::yield_now().await;
        assert!(!pending_drain.is_finished());
        drop(in_flight);
        let client = pending_drain.await.unwrap();
        client.resume().await.unwrap();
        client.drain().await.unwrap();
        assert!(matches!(gate.admit(), Err("gate_closed")));
        client.resume().await.unwrap();
        assert!(gate.admit().is_ok());
        std::fs::remove_file(credential).unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn draining_blocks_admission_until_permits_finish_and_reopens_on_timeout() {
        let gate = Arc::new(AdmissionGate::default());
        let request = gate.admit().unwrap();
        let wait = gate.clone();
        let task = tokio::spawn(async move { wait.quiesce(Duration::from_secs(2)).await });
        tokio::task::yield_now().await;
        assert!(matches!(gate.admit(), Err("gate_closed")));
        drop(request);
        let closed = task.await.unwrap().unwrap();
        assert!(matches!(gate.admit(), Err("gate_closed")));
        drop(closed);
        let request = gate.admit().unwrap();
        assert!(matches!(
            gate.quiesce(Duration::from_millis(5)).await,
            Err("gate_drain_timeout")
        ));
        assert!(gate.admit().is_ok());
        drop(request);
    }

    #[tokio::test]
    async fn suspended_gate_remains_closed_on_drain_timeout_and_requires_a_real_drain() {
        let gate = Arc::new(AdmissionGate::default());
        let request = gate.admit().unwrap();
        gate.suspend().unwrap();
        assert!(matches!(gate.admit(), Err("gate_closed")));
        assert!(matches!(
            gate.quiesce(Duration::from_millis(5)).await,
            Err("gate_drain_timeout")
        ));
        assert!(matches!(gate.admit(), Err("gate_closed")));
        let wait = gate.clone();
        let drain = tokio::spawn(async move { wait.quiesce(Duration::from_secs(2)).await });
        while gate.counts.lock().unwrap().mode != GateMode::Draining {
            tokio::task::yield_now().await;
        }
        assert!(!drain.is_finished());
        drop(request);
        drain.await.unwrap().unwrap().persist().unwrap();
        assert!(matches!(gate.admit(), Err("gate_closed")));
        gate.resume().unwrap();
        assert!(gate.admit().is_ok());
    }

    #[tokio::test]
    async fn suspension_interrupts_an_active_drain_and_invalidates_held_guards() {
        let gate = Arc::new(AdmissionGate::default());
        let request = gate.admit().unwrap();
        let wait = gate.clone();
        let drain = tokio::spawn(async move { wait.quiesce(Duration::from_secs(2)).await });
        while gate.counts.lock().unwrap().mode != GateMode::Draining {
            tokio::task::yield_now().await;
        }
        gate.suspend().unwrap();
        assert!(matches!(drain.await.unwrap(), Err("gate_suspended")));
        assert!(matches!(gate.admit(), Err("gate_closed")));
        drop(request);
        let held = gate.quiesce(Duration::from_secs(2)).await.unwrap();
        gate.suspend().unwrap();
        assert!(held.persist().is_err());
        assert!(matches!(gate.admit(), Err("gate_closed")));
        gate.resume().unwrap();
        assert!(gate.admit().is_ok());
    }

    #[tokio::test]
    async fn control_suspends_without_waiting_for_an_in_progress_drain() {
        let gate = Arc::new(AdmissionGate::default());
        let token = "a".repeat(64);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = control_router(gate.clone(), token.clone()).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let request = gate.admit().unwrap();
        let token_copy = token.clone();
        let drain =
            tokio::spawn(async move { control_request(address, "/v1/drain", &token_copy).await });
        loop {
            if matches!(gate.admit(), Err("gate_closed")) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            tokio::time::timeout(
                Duration::from_secs(1),
                control_request(address, "/v1/suspend", &token)
            )
            .await
            .unwrap()
            .contains("204 No Content")
        );
        assert!(drain.await.unwrap().contains("409 Conflict"));
        assert!(matches!(gate.admit(), Err("gate_closed")));
        drop(request);
        assert!(
            control_request(address, "/v1/drain", &token)
                .await
                .contains("204 No Content")
        );
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_drain_reopens_admission() {
        let gate = Arc::new(AdmissionGate::default());
        let request = gate.admit().unwrap();
        let wait = gate.clone();
        let task = tokio::spawn(async move { wait.quiesce(Duration::from_secs(10)).await });
        tokio::task::yield_now().await;
        assert!(matches!(gate.admit(), Err("gate_closed")));
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        assert!(gate.admit().is_ok());
        drop(request);
    }

    #[tokio::test]
    async fn streaming_proxy_keeps_request_active_until_body_finishes() {
        let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = provider.local_addr().unwrap();
        let (finish, finish_rx) = tokio::sync::oneshot::channel::<()>();
        let upstream = tokio::spawn(async move {
            let (mut stream, _) = provider.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let n = stream.read(&mut request).await.unwrap();
            assert!(
                std::str::from_utf8(&request[..n])
                    .unwrap()
                    .starts_with("GET /v1/test")
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\none\r\n")
                .await
                .unwrap();
            finish_rx.await.unwrap();
            stream.write_all(b"3\r\ntwo\r\n0\r\n\r\n").await.unwrap();
        });
        let gate = Arc::new(AdmissionGate::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_address = listener.local_addr().unwrap();
        let app = router(gate.clone(), address).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = TcpStream::connect(proxy_address).await.unwrap();
        client
            .write_all(b"GET /v1/test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut first = [0u8; 4096];
        let n = client.read(&mut first).await.unwrap();
        assert!(std::str::from_utf8(&first[..n]).unwrap().contains("200 OK"));
        let draining = gate.clone();
        let task = tokio::spawn(async move { draining.quiesce(Duration::from_secs(2)).await });
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        finish.send(()).unwrap();
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.unwrap();
        let closed = task.await.unwrap().unwrap();
        assert!(matches!(gate.admit(), Err("gate_closed")));
        drop(closed);
        upstream.await.unwrap();
        server.abort();
    }

    #[test]
    fn gateway_cluster_network_requires_explicit_private_target() {
        let gate = Arc::new(AdmissionGate::default());
        assert!(router(gate.clone(), "10.0.0.20:8080".parse().unwrap()).is_err());
        assert!(
            router_with_network(
                gate.clone(),
                "10.0.0.20:8080".parse().unwrap(),
                crate::provider::ProviderNetwork::TrustedClusterNetwork
            )
            .is_ok()
        );
        assert!(
            router_with_network(
                gate.clone(),
                "203.0.113.1:8080".parse().unwrap(),
                crate::provider::ProviderNetwork::TrustedClusterNetwork
            )
            .is_err()
        );
        assert!(
            router_with_network(
                gate,
                "127.0.0.1:8080".parse().unwrap(),
                crate::provider::ProviderNetwork::TrustedClusterNetwork
            )
            .is_err()
        );
    }
}
