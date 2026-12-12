//! Bounded authenticated model identity probe for an approved serving plan.
//! This is one readiness input, not proof of workload or artifact identity.
use crate::{
    domain::Adapter,
    orchestration::{ApprovalPolicy, ApprovedPlan},
};
use axum::body::{Body, to_bytes};
use hyper::{Request, StatusCode, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    time::Duration,
};
use tokio::{io::AsyncReadExt, net::TcpStream};
use tokio_stream::StreamExt;

/// Administrator selection; cluster-private HTTP requires a separately trusted
/// cluster network because this protocol sends the backend credential in cleartext.
#[derive(Clone, Copy)]
pub enum ProviderNetwork {
    HostLoopback,
    TrustedClusterNetwork,
}

pub struct ProviderProbe {
    address: SocketAddr,
    credential: PathBuf,
    #[cfg(test)]
    fixture_address: Option<SocketAddr>,
}

/// Runtime-reported counters. Missing samples remain unavailable, never zero.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProviderMetrics {
    pub active_requests: Option<u64>,
    pub queued_requests: Option<u64>,
    pub prompt_counter: Option<u64>,
    pub decode_counter: Option<u64>,
}

impl ProviderProbe {
    pub(crate) fn allowed_address(address: SocketAddr, network: ProviderNetwork) -> bool {
        address.port() != 0
            && match network {
                ProviderNetwork::HostLoopback => address.ip().is_loopback(),
                ProviderNetwork::TrustedClusterNetwork => match address.ip() {
                    IpAddr::V4(ip) => ip.is_private(),
                    IpAddr::V6(ip) => ip.is_unique_local(),
                },
            }
    }
    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }
    pub fn new(
        address: SocketAddr,
        credential: PathBuf,
        network: ProviderNetwork,
    ) -> Result<Self, &'static str> {
        if !Self::allowed_address(address, network) || !credential.is_absolute() {
            return Err("invalid_provider_configuration");
        }
        Ok(Self {
            address,
            credential,
            #[cfg(test)]
            fixture_address: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn route_fixture(&mut self, address: SocketAddr) {
        assert!(address.ip().is_loopback());
        self.fixture_address = Some(address);
    }

    fn connect_address(&self) -> SocketAddr {
        #[cfg(test)]
        if let Some(address) = self.fixture_address {
            return address;
        }
        self.address
    }

    /// Verify that the provider reports exactly the approved alias. The caller
    /// must separately verify orchestrator ownership, artifacts and health.
    pub async fn verify_identity(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
    ) -> Result<(), &'static str> {
        policy.authorize(plan)?;
        let bytes = self.get("/v1/models", 64 * 1024).await?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| "provider_protocol_error")?;
        let models = value
            .get("data")
            .and_then(serde_json::Value::as_array)
            .ok_or("provider_protocol_error")?;
        if models.len() != 1
            || models[0].get("id").and_then(serde_json::Value::as_str)
                != Some(plan.profile.alias.as_str())
        {
            return Err("provider_identity_mismatch");
        }
        Ok(())
    }

    /// Check the supported adapter's own health signal. This is not a workload
    /// ownership check and does not establish model identity by itself.
    pub async fn verify_health(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
    ) -> Result<(), &'static str> {
        policy.authorize(plan)?;
        match plan.runtime.adapter {
            Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1 => {
                let body = self.get("/health", 64 * 1024).await?;
                let value: serde_json::Value =
                    serde_json::from_slice(&body).map_err(|_| "provider_protocol_error")?;
                if value.get("status").and_then(serde_json::Value::as_str) != Some("ok") {
                    return Err("provider_unhealthy");
                }
            }
            Adapter::VllmRocmV1 => {
                self.get("/health", 64 * 1024).await?;
            }
            Adapter::StrataHipV1
            | Adapter::StrataFlashNextHipV1
            | Adapter::StrataQwen4HipV1
            | Adapter::StrataInklingHipV1 => {
                let body = self.get("/metrics/prometheus", 1024 * 1024).await?;
                verify_strata_health(&body)?;
            }
            _ => return Err("unsupported_runtime_adapter"),
        }
        Ok(())
    }

    /// Read bounded adapter metrics. A zero sample is not a drain guarantee:
    /// new requests can arrive between observation and workload shutdown.
    pub async fn metrics(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
    ) -> Result<ProviderMetrics, &'static str> {
        policy.authorize(plan)?;
        self.metrics_for_adapter(plan.runtime.adapter).await
    }

    pub(crate) async fn metrics_for_adapter(
        &self,
        adapter: Adapter,
    ) -> Result<ProviderMetrics, &'static str> {
        let path = match adapter {
            Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1 | Adapter::VllmRocmV1 => "/metrics",
            Adapter::StrataHipV1
            | Adapter::StrataFlashNextHipV1
            | Adapter::StrataQwen4HipV1
            | Adapter::StrataInklingHipV1 => "/metrics/prometheus",
            _ => return Err("unsupported_runtime_adapter"),
        };
        let body = self.get(path, 1024 * 1024).await?;
        parse_metrics(adapter, &body)
    }

    async fn credential(&self) -> Result<String, &'static str> {
        let file = tokio::fs::File::open(&self.credential)
            .await
            .map_err(|_| "provider_credential_unavailable")?;
        let mut raw = Vec::new();
        file.take(258)
            .read_to_end(&mut raw)
            .await
            .map_err(|_| "provider_credential_unavailable")?;
        if raw.len() > 257 {
            return Err("invalid_provider_credential");
        }
        let token = std::str::from_utf8(&raw)
            .map_err(|_| "invalid_provider_credential")?
            .trim();
        if !(32..=256).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err("invalid_provider_credential");
        }
        Ok(token.into())
    }

    /// Issue a fixed synthetic benchmark from the gateway process. Only bounded
    /// aggregate measurements are returned; generated content is discarded.
    pub(crate) async fn benchmark(
        &self,
        adapter: Adapter,
        alias: &str,
    ) -> Result<crate::telemetry::BenchmarkReading, &'static str> {
        if !crate::domain::id(alias)
            || !matches!(
                adapter,
                Adapter::AiBoxGgufV1
                    | Adapter::LlamaCppLocalV1
                    | Adapter::VllmRocmV1
                    | Adapter::StrataHipV1
                    | Adapter::StrataFlashNextHipV1
                    | Adapter::StrataQwen4HipV1
                    | Adapter::StrataInklingHipV1
            )
        {
            return Err("invalid_benchmark_request");
        }
        tokio::time::timeout(Duration::from_secs(100), async {
            let token = self.credential().await?;
            let mut body = serde_json::json!({"model":alias,"messages":[{"role":"user","content":"List as many common garden vegetables as you can, one per line."}],"max_tokens":100,"temperature":0,"seed":42,"stream":true,"stream_options":{"include_usage":true}});
            if matches!(adapter, Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1) {
                body["cache_prompt"] = serde_json::json!(false);
                body["timings_per_token"] = serde_json::json!(true);
            }
            let stream = TcpStream::connect(self.connect_address()).await.map_err(|_| "provider_unavailable")?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await.map_err(|_| "provider_unavailable")?;
            struct Guard(tokio::task::JoinHandle<Result<(), hyper::Error>>);
            impl Drop for Guard { fn drop(&mut self) { self.0.abort(); } }
            let _connection = Guard(tokio::spawn(connection));
            let request = Request::post("/v1/chat/completions")
                .header("host", self.address.to_string()).header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json").header("connection", "close")
                .body(Body::from(serde_json::to_vec(&body).map_err(|_| "benchmark_failed")?))
                .map_err(|_| "benchmark_failed")?;
            let start = std::time::Instant::now();
            let response = sender.send_request(request).await.map_err(|_| "benchmark_failed")?;
            if response.status() != StatusCode::OK || response.headers().get("content-type").and_then(|value| value.to_str().ok()).and_then(|value| value.split(';').next()).map(str::trim) != Some("text/event-stream") {
                return Err("benchmark_failed");
            }
            let mut body = Body::new(response.into_body()).into_data_stream();
            let mut pending = Vec::new();
            let mut total = 0usize;
            let mut events = 0usize;
            let mut done = false;
            let mut reading = crate::telemetry::BenchmarkReading { prompt_tokens: None, output_tokens: None, prefill_tokens_per_second: None, decode_tokens_per_second: None, ttft_ms: None, elapsed_ms: 0.0, runtime_memory_bytes: None, power_samples: vec![] };
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|_| "benchmark_failed")?;
                total = total.checked_add(chunk.len()).ok_or("benchmark_failed")?;
                if total > 1024 * 1024 { return Err("benchmark_failed"); }
                pending.extend_from_slice(&chunk);
                while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                    if end > 32_768 { return Err("benchmark_failed"); }
                    let line: Vec<_> = pending.drain(..=end).collect();
                    let line = std::str::from_utf8(&line).map_err(|_| "benchmark_failed")?.trim();
                    let Some(data) = line.strip_prefix("data:") else { continue; };
                    let data = data.trim();
                    if data == "[DONE]" { done = true; break; }
                    events += 1;
                    if events > 2048 { return Err("benchmark_failed"); }
                    let event: serde_json::Value = serde_json::from_str(data).map_err(|_| "benchmark_failed")?;
                    benchmark_event(&event, alias, start.elapsed().as_secs_f64() * 1000.0, &mut reading)?;
                }
                if done { break; }
                if pending.len() > 32_768 { return Err("benchmark_failed"); }
            }
            if !done { return Err("benchmark_failed"); }
            reading.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            Ok(reading)
        }).await.map_err(|_| "benchmark_deadline")?
    }

    async fn get(
        &self,
        path: &'static str,
        limit: usize,
    ) -> Result<axum::body::Bytes, &'static str> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let token = self.credential().await?;
            let stream = TcpStream::connect(self.connect_address())
                .await
                .map_err(|_| "provider_unavailable")?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|_| "provider_unavailable")?;
            struct Guard(tokio::task::JoinHandle<Result<(), hyper::Error>>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _connection = Guard(tokio::spawn(connection));
            let request = Request::get(path)
                .header("host", self.address.to_string())
                .header("authorization", format!("Bearer {token}"))
                .header("connection", "close")
                .body(Body::empty())
                .map_err(|_| "provider_protocol_error")?;
            let response = sender
                .send_request(request)
                .await
                .map_err(|_| "provider_unavailable")?;
            if response.status() != StatusCode::OK {
                return Err("provider_unavailable");
            }
            to_bytes(Body::new(response.into_body()), limit)
                .await
                .map_err(|_| "provider_protocol_error")
        })
        .await
        .map_err(|_| "provider_deadline")?
    }
}

fn benchmark_event(
    event: &serde_json::Value,
    alias: &str,
    elapsed_ms: f64,
    reading: &mut crate::telemetry::BenchmarkReading,
) -> Result<(), &'static str> {
    if !event.is_object()
        || event.get("error").is_some_and(|value| !value.is_null())
        || event
            .get("model")
            .is_some_and(|value| value.as_str() != Some(alias))
    {
        return Err("benchmark_failed");
    }
    if reading.ttft_ms.is_none()
        && event
            .pointer("/choices/0/delta")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|delta| {
                ["content", "reasoning_content"].iter().any(|key| {
                    delta
                        .get(*key)
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|text| !text.is_empty())
                })
            })
    {
        reading.ttft_ms = Some(elapsed_ms);
    }
    if let Some(usage) = event.get("usage").filter(|value| !value.is_null()) {
        if !usage.is_object() {
            return Err("benchmark_failed");
        }
        for (name, maximum, output) in [
            ("prompt_tokens", 131_072, &mut reading.prompt_tokens),
            ("completion_tokens", 100, &mut reading.output_tokens),
        ] {
            if let Some(value) = usage.get(name).filter(|value| !value.is_null()) {
                let count = value
                    .as_u64()
                    .filter(|count| *count <= maximum)
                    .ok_or("benchmark_failed")?;
                if output.is_some_and(|previous| previous != count) {
                    return Err("benchmark_failed");
                }
                *output = Some(count);
            }
        }
    }
    if let Some(timings) = event.get("timings").filter(|value| !value.is_null()) {
        if !timings.is_object() {
            return Err("benchmark_failed");
        }
        for (name, output) in [
            ("prompt_per_second", &mut reading.prefill_tokens_per_second),
            (
                "predicted_per_second",
                &mut reading.decode_tokens_per_second,
            ),
        ] {
            if let Some(value) = timings.get(name).filter(|value| !value.is_null()) {
                let rate = value
                    .as_f64()
                    .filter(|rate| rate.is_finite() && (0.0..=100_000_000.0).contains(rate))
                    .ok_or("benchmark_failed")?;
                *output = Some(rate);
            }
        }
    }
    Ok(())
}

fn parse_metrics(adapter: Adapter, body: &[u8]) -> Result<ProviderMetrics, &'static str> {
    let names = match adapter {
        Adapter::AiBoxGgufV1
        | Adapter::LlamaCppLocalV1
        | Adapter::StrataHipV1
        | Adapter::StrataFlashNextHipV1
        | Adapter::StrataQwen4HipV1
        | Adapter::StrataInklingHipV1 => [
            "llamacpp:requests_processing",
            "llamacpp:requests_deferred",
            "llamacpp:prompt_tokens_total",
            "llamacpp:tokens_predicted_total",
        ],
        Adapter::VllmRocmV1 => [
            "vllm:num_requests_running",
            "vllm:num_requests_waiting",
            "vllm:prompt_tokens_total",
            "vllm:generation_tokens_total",
        ],
        _ => return Err("unsupported_runtime_adapter"),
    };
    let text = std::str::from_utf8(body).map_err(|_| "provider_protocol_error")?;
    let mut values = [None; 4];
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let Some((raw, scalar)) = line.rsplit_once(char::is_whitespace) else {
            continue;
        };
        let metric = raw.split('{').next().unwrap_or("");
        let Some(index) = names.iter().position(|name| *name == metric) else {
            continue;
        };
        if values[index].is_some() {
            return Err("provider_protocol_error");
        }
        let number = scalar
            .parse::<f64>()
            .map_err(|_| "provider_protocol_error")?;
        if !number.is_finite()
            || !(0.0..9_007_199_254_740_992.0).contains(&number)
            || number.fract() != 0.0
        {
            return Err("provider_protocol_error");
        }
        values[index] = Some(number as u64);
    }
    Ok(ProviderMetrics {
        active_requests: values[0],
        queued_requests: values[1],
        prompt_counter: values[2],
        decode_counter: values[3],
    })
}

fn verify_strata_health(body: &[u8]) -> Result<(), &'static str> {
    let text = std::str::from_utf8(body).map_err(|_| "provider_protocol_error")?;
    let mut found = false;
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let Some((name, value)) = line.rsplit_once(char::is_whitespace) else {
            continue;
        };
        let metric = name.split('{').next().unwrap_or("");
        if metric != "strata:model_loaded" {
            continue;
        }
        if found {
            return Err("provider_protocol_error");
        }
        found = true;
        if value.parse::<f64>().ok() != Some(1.0) {
            return Err("provider_unhealthy");
        }
    }
    if !found {
        return Err("provider_unhealthy");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ProviderNetwork, ProviderProbe, benchmark_event, parse_metrics, verify_strata_health,
    };
    use crate::{
        domain::{Adapter, Profile},
        engine::Catalog,
        orchestration::{ApprovalPolicy, ApprovedPlan},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn benchmark_events_reject_wrong_identity_and_invalid_counts() {
        let mut reading = crate::telemetry::BenchmarkReading {
            prompt_tokens: None,
            output_tokens: None,
            prefill_tokens_per_second: None,
            decode_tokens_per_second: None,
            ttft_ms: None,
            elapsed_ms: 0.0,
            runtime_memory_bytes: None,
            power_samples: vec![],
        };
        assert!(
            benchmark_event(
                &serde_json::json!({"model":"other"}),
                "fixture",
                10.0,
                &mut reading
            )
            .is_err()
        );
        assert!(
            benchmark_event(
                &serde_json::json!({"usage":{"completion_tokens":101}}),
                "fixture",
                10.0,
                &mut reading
            )
            .is_err()
        );
        benchmark_event(&serde_json::json!({"model":"fixture","choices":[{"delta":{"content":"discarded"}}],"usage":{"prompt_tokens":20,"completion_tokens":5},"timings":{"prompt_per_second":42.0,"predicted_per_second":3.5}}), "fixture", 12.0, &mut reading).unwrap();
        assert_eq!(
            (
                reading.prompt_tokens,
                reading.output_tokens,
                reading.ttft_ms
            ),
            (Some(20), Some(5), Some(12.0))
        );
        assert_eq!(
            (
                reading.prefill_tokens_per_second,
                reading.decode_tokens_per_second
            ),
            (Some(42.0), Some(3.5))
        );
        benchmark_event(
            &serde_json::json!({"model":"fixture","timings":{"prompt_per_second":42.0,"predicted_per_second":4.5}}),
            "fixture",
            13.0,
            &mut reading,
        )
        .unwrap();
        assert_eq!(reading.decode_tokens_per_second, Some(4.5));
        assert!(
            benchmark_event(
                &serde_json::json!({"usage":{"completion_tokens":6}}),
                "fixture",
                13.0,
                &mut reading
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn synthetic_benchmark_stream_returns_only_bounded_aggregates() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                header.push(stream.read_u8().await.unwrap());
            }
            let header = String::from_utf8(header).unwrap();
            assert!(header.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
            assert!(header.contains(&format!("authorization: Bearer {}\r\n", "x".repeat(32))));
            let length: usize = header
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["model"], "fixture");
            assert_eq!(body["max_tokens"], 100);
            let data = "data: {\"model\":\"fixture\",\"choices\":[{\"delta\":{\"content\":\"discarded\"}}]}\n\ndata: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n";
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len()).as_bytes()).await.unwrap();
        });
        let credential =
            std::env::temp_dir().join(format!("strix-benchmark-key-{}", crate::random().unwrap()));
        std::fs::write(&credential, "x".repeat(32)).unwrap();
        let probe =
            ProviderProbe::new(address, credential.clone(), ProviderNetwork::HostLoopback).unwrap();
        let reading = probe
            .benchmark(Adapter::AiBoxGgufV1, "fixture")
            .await
            .unwrap();
        assert_eq!(
            (reading.prompt_tokens, reading.output_tokens),
            (Some(12), Some(7))
        );
        assert!(reading.ttft_ms.is_some());
        assert!(reading.power_samples.is_empty());
        assert!(reading.runtime_memory_bytes.is_none());
        server.await.unwrap();
        std::fs::remove_file(credential).unwrap();
    }

    #[tokio::test]
    async fn identity_probe_requires_approved_plan_and_exact_model_list() {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let model = catalog.models.remove(0);
        let runtime = catalog.runtimes.remove(0);
        let profile = Profile {
            schema: 1,
            id: "fixture".into(),
            model: model.reference.clone(),
            runtime: runtime.reference.clone(),
            alias: "fixture".into(),
            settings: runtime
                .parameters
                .iter()
                .map(|(k, v)| (k.clone(), v.default))
                .collect(),
        };
        let plan = ApprovedPlan {
            profile,
            model,
            runtime,
        };
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let key =
            std::env::temp_dir().join(format!("strix-provider-key-{}", crate::random().unwrap()));
        std::fs::write(&key, format!("{}\n", "x".repeat(32))).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for body in [
                r#"{"data":[{"id":"fixture"}]}"#,
                r#"{"data":[{"id":"wrong"}]}"#,
                r#"{"data":[{"id":"fixture"},{"id":"extra"}]}"#,
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 4096);
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.starts_with("GET /v1/models HTTP/1.1\r\n"));
                assert!(header.contains(&format!("authorization: Bearer {}\r\n", "x".repeat(32))));
                stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
        });
        let probe =
            ProviderProbe::new(address, key.clone(), ProviderNetwork::HostLoopback).unwrap();
        let mut changed = plan.clone();
        changed.profile.alias = "other".into();
        assert_eq!(
            probe.verify_identity(&policy, &changed).await,
            Err("unapproved_plan")
        );
        assert_eq!(probe.verify_identity(&policy, &plan).await, Ok(()));
        assert_eq!(
            probe.verify_identity(&policy, &plan).await,
            Err("provider_identity_mismatch")
        );
        assert_eq!(
            probe.verify_identity(&policy, &plan).await,
            Err("provider_identity_mismatch")
        );
        server.await.unwrap();
        std::fs::remove_file(key).unwrap();
    }

    #[test]
    fn rejects_public_and_wrong_network_targets() {
        let key = "/tmp/key".into();
        assert!(
            ProviderProbe::new(
                "8.8.8.8:8080".parse().unwrap(),
                key,
                ProviderNetwork::TrustedClusterNetwork
            )
            .is_err()
        );
        assert!(
            ProviderProbe::new(
                "10.0.0.1:8080".parse().unwrap(),
                "/tmp/key".into(),
                ProviderNetwork::HostLoopback
            )
            .is_err()
        );
    }

    #[test]
    fn strata_health_rejects_missing_duplicate_or_unloaded_metrics() {
        assert_eq!(
            verify_strata_health(b"# HELP test\nstrata:model_loaded{engine=\"0\"} 1\n"),
            Ok(())
        );
        assert_eq!(
            verify_strata_health(b"strata:model_loaded 0\n"),
            Err("provider_unhealthy")
        );
        assert_eq!(
            verify_strata_health(b"other_metric 1\n"),
            Err("provider_unhealthy")
        );
        assert_eq!(
            verify_strata_health(b"strata:model_loaded 1\nstrata:model_loaded 1\n"),
            Err("provider_protocol_error")
        );
    }

    #[test]
    fn request_metrics_preserve_unknown_and_reject_ambiguous_values() {
        let sample = parse_metrics(Adapter::VllmRocmV1, b"# HELP x\nvllm:num_requests_running{engine=\"0\"} 0\nvllm:num_requests_waiting 2\nvllm:prompt_tokens_total 123\n").unwrap();
        assert_eq!(sample.active_requests, Some(0));
        assert_eq!(sample.queued_requests, Some(2));
        assert_eq!(sample.prompt_counter, Some(123));
        assert_eq!(sample.decode_counter, None);
        for input in [
            "vllm:num_requests_running 0\nvllm:num_requests_running 1\n",
            "vllm:num_requests_running NaN\n",
            "vllm:num_requests_running -1\n",
            "vllm:num_requests_running 0.5\n",
            "vllm:num_requests_running 9007199254740992\n",
        ] {
            assert_eq!(
                parse_metrics(Adapter::VllmRocmV1, input.as_bytes()),
                Err("provider_protocol_error")
            );
        }
        let llama = parse_metrics(
            Adapter::AiBoxGgufV1,
            b"llamacpp:requests_processing 3\nllamacpp:requests_deferred 0\n",
        )
        .unwrap();
        assert_eq!(llama.active_requests, Some(3));
        assert_eq!(llama.queued_requests, Some(0));
        assert_eq!(
            parse_metrics(Adapter::MockV1, b""),
            Err("unsupported_runtime_adapter")
        );
    }
}
