#![forbid(unsafe_code)]

pub mod artifacts;
pub mod domain;
pub mod driver;
pub mod engine;
pub mod gateway;
pub mod host;
pub mod hub;
pub mod import_worker;
pub mod kube_admission;
pub mod kube_import;
pub mod kubernetes;
pub mod kubernetes_backend;
pub mod orchestration;
pub mod podman;
pub mod podman_backend;
pub mod provider;
pub mod runtime_image;
pub mod runtime_options;
pub mod store;
pub mod telemetry;
pub mod transport_tls;

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn random() -> std::io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(hex::encode(bytes))
}
