use crate::controller_driver::{DriverFixture, Platform, PlatformDriver};
use nix::fcntl::{Flock, FlockArg};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};
use strix_manager::{
    engine::{Catalog, Engine},
    host::{self, Client},
    store::{self, Store},
};
use tokio::task::JoinHandle;

pub(super) struct RunningController {
    pub(super) engine: Engine,
    worker: JoinHandle<()>,
    monitor: JoinHandle<()>,
    _lock: Flock<File>,
}

impl Drop for RunningController {
    fn drop(&mut self) {
        self.worker.abort();
        self.monitor.abort();
    }
}

pub(super) fn start(
    demo: bool,
    controller_credential: Option<&str>,
) -> store::Result<RunningController> {
    let dir = optional_path("STRIX_STATE")
        .unwrap_or_else(|| PathBuf::from(if demo { "demo-data" } else { "/state" }));
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("console.lock"))?;
    // Keep the existing filename so combined and standalone processes contend
    // for the same state directory lock.
    let lock = Flock::lock(lock, FlockArg::LockExclusiveNonblock)
        .map_err(|(_, error)| format!("could not acquire state directory lock: {error}"))?;
    let backend = std::env::var("STRIX_BACKEND").unwrap_or_else(|_| "legacy".into());
    if !(backend == "legacy"
        || !demo
            && matches!(
                backend.as_str(),
                "podman-experimental" | "kubernetes-experimental" | "driver-fixture"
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
    let database = dir.join("console.sqlite");
    let platform = match backend.as_str() {
        "podman-experimental" => Some(Platform::Podman),
        "kubernetes-experimental" => Some(Platform::Kubernetes),
        _ => None,
    };
    let store = if platform.is_some() {
        Store::open_for_platform_driver(&database)?
    } else {
        Store::open(&database, true)?
    };
    let engine = if let Some(platform) = platform {
        let credential =
            controller_credential.ok_or("platform driver requires a standalone controller")?;
        let driver =
            PlatformDriver::from_env(platform, credential, store.driver_operation_namespace()?)?;
        Engine::with_backend(store, Arc::new(driver), catalog)?
    } else if backend == "driver-fixture" {
        let credential =
            controller_credential.ok_or("driver fixture requires a standalone controller")?;
        Engine::with_backend(
            store,
            Arc::new(DriverFixture::from_env(credential)?),
            catalog,
        )?
    } else {
        Engine::new(store, client, &dir, catalog)?
    };
    let worker = tokio::spawn(engine.clone().work());
    let monitor = tokio::spawn(engine.clone().monitor());
    Ok(RunningController {
        engine,
        worker,
        monitor,
        _lock: lock,
    })
}

pub(super) fn optional_path(name: &str) -> Option<PathBuf> {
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
