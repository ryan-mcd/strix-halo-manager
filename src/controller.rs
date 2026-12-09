use nix::fcntl::{Flock, FlockArg};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};
use strix_manager::{
    engine::{Catalog, Engine},
    host::{self, Client},
    kubernetes_backend::{Config as KubernetesConfig, KubernetesBackend},
    podman_backend::{Config as PodmanConfig, PodmanBackend},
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

pub(super) fn start(demo: bool) -> store::Result<RunningController> {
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
