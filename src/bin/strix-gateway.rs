#![forbid(unsafe_code)]

use std::{net::SocketAddr, path::Path, sync::Arc};
use strix_manager::{
    gateway::{self, AdmissionGate},
    host,
    provider::ProviderNetwork,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listen: SocketAddr = std::env::var("STRIX_GATEWAY_LISTEN")?.parse()?;
    let target: SocketAddr = std::env::var("STRIX_GATEWAY_TARGET")?.parse()?;
    let control: SocketAddr = std::env::var("STRIX_GATEWAY_CONTROL")?.parse()?;
    if !control.ip().is_loopback()
        || control.port() == 0
        || listen.port() == 0
        || listen.port() == control.port()
        || listen.port() == target.port()
        || control.port() == target.port()
    {
        return Err("invalid gateway listener configuration".into());
    }
    let token = host::secret(Path::new(&std::env::var("STRIX_GATEWAY_TOKEN_FILE")?))?;
    let gate = Arc::new(AdmissionGate::initially_closed());
    let network = match std::env::var("STRIX_GATEWAY_TRUST_CLUSTER_NETWORK").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("0") => ProviderNetwork::HostLoopback,
        Ok("1") => ProviderNetwork::TrustedClusterNetwork,
        _ => return Err("invalid gateway network setting".into()),
    };
    let proxy = gateway::router_with_network(gate.clone(), target, network)?;
    let admin = if let Some(credential) = std::env::var_os("STRIX_GATEWAY_SERVING_CREDENTIAL") {
        gateway::control_router_with_benchmark_network(
            gate,
            token,
            target,
            credential.into(),
            network,
        )?
    } else {
        gateway::control_router(gate, token)?
    };
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let admin_listener = tokio::net::TcpListener::bind(control).await?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let mut proxy_shutdown = receiver.clone();
    let mut admin_shutdown = receiver;
    let mut servers = tokio::spawn(async move {
        tokio::try_join!(
            async {
                axum::serve(listener, proxy)
                    .with_graceful_shutdown(async move {
                        let _ = proxy_shutdown.changed().await;
                    })
                    .await
            },
            async {
                axum::serve(admin_listener, admin)
                    .with_graceful_shutdown(async move {
                        let _ = admin_shutdown.changed().await;
                    })
                    .await
            },
        )
    });
    tokio::select! {
        result = &mut servers => { result??; }
        _ = async { tokio::select! { _ = terminate.recv() => {}, _ = tokio::signal::ctrl_c() => {} } } => {
            let _ = shutdown.send(true);
            match tokio::time::timeout(std::time::Duration::from_secs(8), &mut servers).await {
                Ok(result) => { result??; }
                Err(_) => servers.abort(),
            }
        }
    }
    Ok(())
}
