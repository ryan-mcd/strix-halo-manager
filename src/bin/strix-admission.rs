#![forbid(unsafe_code)]

use axum::body::{Body, to_bytes};
use hyper::{
    Request, Response, StatusCode, body::Incoming, server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{io::Read, net::SocketAddr, path::Path, sync::Arc, time::Duration};
use strix_manager::kube_admission::{AdmissionGuard, GuardConfig};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

fn bounded_file(
    path: &Path,
    limit: u64,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > limit {
        return Err("invalid admission file size".into());
    }
    Ok(bytes)
}

async fn handle(
    request: Request<Incoming>,
    guard: Arc<AdmissionGuard>,
) -> Result<Response<Body>, std::convert::Infallible> {
    let response = if request.method() == hyper::Method::GET && request.uri().path() == "/healthz" {
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .unwrap()
    } else if request.method() == hyper::Method::POST && request.uri().path() == "/validate" {
        let input = to_bytes(Body::new(request.into_body()), 1024 * 1024).await;
        let review = input
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| guard.review(&value).ok());
        match review {
            Some(value) => Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(value.to_string()))
                .unwrap(),
            None => Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Body::empty())
                .unwrap(),
        }
    } else {
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap()
    };
    Ok(response)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = bounded_file(
        Path::new(&std::env::var("STRIX_ADMISSION_CONFIG")?),
        1024 * 1024,
    )?;
    let config: GuardConfig = serde_json::from_slice(&config)?;
    let guard = Arc::new(AdmissionGuard::new(config)?);
    let cert = bounded_file(
        Path::new(&std::env::var("STRIX_ADMISSION_TLS_CERT")?),
        1024 * 1024,
    )?;
    let key = bounded_file(
        Path::new(&std::env::var("STRIX_ADMISSION_TLS_KEY")?),
        1024 * 1024,
    )?;
    let certs =
        rustls_pemfile::certs(&mut std::io::Cursor::new(cert)).collect::<Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut std::io::Cursor::new(key))?
        .ok_or("missing TLS private key")?;
    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let listen: SocketAddr = std::env::var("STRIX_ADMISSION_LISTEN")?.parse()?;
    if listen.port() == 0 {
        return Err("invalid admission listener".into());
    }
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let slots = Arc::new(Semaphore::new(64));
    loop {
        let (socket, _) = listener.accept().await?;
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let acceptor = acceptor.clone();
        let guard = guard.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_secs(5), acceptor.accept(socket)).await
            else {
                return;
            };
            let service = service_fn(move |request| handle(request, guard.clone()));
            let _ = tokio::time::timeout(
                Duration::from_secs(15),
                http1::Builder::new().serve_connection(TokioIo::new(stream), service),
            )
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::{Request, client::conn::http1 as client_http};
    use strix_manager::{
        domain::{Adapter, Format, Profile},
        engine::Catalog,
        kubernetes::{WorkloadConfig, workload},
        orchestration::{ApprovalPolicy, ApprovedPlan, KubernetesStorage},
    };

    #[tokio::test]
    async fn tls_endpoint_returns_allow_and_deny_admission_reviews() {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../../fixtures/catalog.json")).unwrap();
        let mut model = catalog.models.remove(0);
        let mut runtime = catalog.runtimes.remove(0);
        model.format = Format::Gguf;
        model.files[0].path = "model.gguf".into();
        runtime.adapter = Adapter::AiBoxGgufV1;
        runtime.formats = vec![Format::Gguf];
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
        let workload_config = WorkloadConfig {
            namespace: "strix".into(),
            installation: "node-1".into(),
            storage: KubernetesStorage::Existing {
                claim: "models".into(),
            },
            gpu_resource: "amd.com/gpu".into(),
            credential_secret: "runtime-key".into(),
            run_as_uid: 1000,
            run_as_gid: 1000,
            service_port: 8080,
            node_placement: Some("node-1".into()),
            service_cluster_ip: Some("10.0.0.20".parse().unwrap()),
        };
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let object = workload(&policy, &plan, &workload_config)
            .unwrap()
            .deployment;
        let guard = Arc::new(
            AdmissionGuard::new(GuardConfig {
                manager_service_account: "strix-manager".into(),
                workload: workload_config,
                plans: vec![plan],
                import: None,
            })
            .unwrap(),
        );
        let certs = rustls_pemfile::certs(
            &mut &include_bytes!("../../fixtures/kubernetes-tls/server.pem")[..],
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../../fixtures/kubernetes-tls/server-key.der").to_vec(),
        )
        .into();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (socket, _) = listener.accept().await.unwrap();
                let stream = acceptor.accept(socket).await.unwrap();
                let guard = guard.clone();
                let service = service_fn(move |request| handle(request, guard.clone()));
                http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                    .unwrap();
            }
        });
        let mut roots = rustls::RootCertStore::empty();
        for cert in
            rustls_pemfile::certs(&mut &include_bytes!("../../fixtures/kubernetes-tls/ca.pem")[..])
        {
            roots.add(cert.unwrap()).unwrap();
        }
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        for privileged in [false, true] {
            let mut candidate = object.clone();
            if privileged {
                candidate["spec"]["template"]["spec"]["containers"][0]["securityContext"]["privileged"] =
                    serde_json::json!(true);
            }
            let review = serde_json::json!({"apiVersion":"admission.k8s.io/v1","kind":"AdmissionReview","request":{"uid":"request-1","operation":"CREATE","namespace":"strix","name":"strix-node-1","resource":{"group":"apps","version":"v1","resource":"deployments"},"userInfo":{"username":"system:serviceaccount:strix:strix-manager"},"object":candidate}});
            let socket = tokio::net::TcpStream::connect(address).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("127.0.0.1")
                .unwrap()
                .to_owned();
            let stream = connector.connect(name, socket).await.unwrap();
            let (mut sender, connection) =
                client_http::handshake(TokioIo::new(stream)).await.unwrap();
            let task = tokio::spawn(connection);
            let request = Request::post("/validate")
                .header("host", "localhost")
                .header("connection", "close")
                .header("content-type", "application/json")
                .body(Body::from(review.to_string()))
                .unwrap();
            let response = sender.send_request(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(Body::new(response.into_body()), 4096)
                .await
                .unwrap();
            let reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["response"]["uid"], "request-1");
            assert_eq!(reply["response"]["allowed"], !privileged);
            task.await.unwrap().unwrap();
        }
        let socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1")
            .unwrap()
            .to_owned();
        let stream = connector.connect(name, socket).await.unwrap();
        let (mut sender, connection) = client_http::handshake(TokioIo::new(stream)).await.unwrap();
        let task = tokio::spawn(connection);
        let request = Request::get("/healthz")
            .header("host", "localhost")
            .header("connection", "close")
            .body(Body::empty())
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        task.await.unwrap().unwrap();
        server.await.unwrap();
    }
}
