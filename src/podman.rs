//! Typed, bounded calls to a locally configured Podman API socket.
//!
//! Used by the experimental Podman lifecycle backend. Socket access is equivalent
//! to the authority of the account running Podman and must never come from the UI.
use axum::body::{Body, to_bytes};
use hyper::{Method, Request, StatusCode, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::net::UnixStream;

const RESPONSE_LIMIT: usize = 4096;
const INVENTORY_LIMIT: usize = 4 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);

/// Minimal observed metadata; this does not establish ownership or readiness.
#[derive(Debug, Clone, Deserialize)]
pub struct ContainerSummary {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Names")]
    pub names: Vec<String>,
    #[serde(rename = "Image")]
    pub image: String,
    #[serde(rename = "State")]
    pub state: String,
    #[serde(rename = "Labels", default)]
    pub labels: Option<BTreeMap<String, String>>,
}

/// Find the single container bearing an administrator-chosen installation ID.
/// Labels locate candidates only; they do not establish authorization or readiness.
pub fn managed_candidate<'a>(
    records: &'a [ContainerSummary],
    installation_id: &str,
) -> Result<Option<&'a ContainerSummary>, &'static str> {
    if !crate::domain::id(installation_id) {
        return Err("invalid_installation_id");
    }
    let mut matches = records.iter().filter(|record| {
        record
            .labels
            .as_ref()
            .and_then(|labels| labels.get("io.strix-manager.installation"))
            .is_some_and(|value| value == installation_id)
    });
    let first = matches.next();
    if matches.next().is_some() {
        return Err("multiple_managed_workloads");
    }
    Ok(first)
}

pub struct PodmanClient {
    socket: PathBuf,
}

/// Administrator-provided paths on the Podman host. These must be mounted at
/// identical paths in the console; they must never be taken from a request.
#[derive(Clone)]
pub struct PodmanLaunchConfig {
    pub installation_id: String,
    pub model_directory: PathBuf,
    pub credential_file: PathBuf,
    pub artifact_owner_uid: u32,
    /// Explicit permission to apply Podman's shared SELinux relabel to the
    /// dedicated model directory and serving credential on the Podman host.
    pub selinux_shared_relabel: bool,
    /// Administrator-selected GPU integration; never supplied by browser input.
    pub gpu: PodmanGpu,
    pub api_mode: PodmanApiMode,
    /// Network mode for the Podman service (rootless pasta or bridge).
    pub network: PodmanNetwork,
    /// Opt-in administrator-pinned internal network for an unexposed provider.
    pub private_network: Option<PrivateNetwork>,
    /// Loopback port consumed by the existing inference gateway.
    pub gateway_port: u16,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PodmanGpu {
    /// Resolved by a separately installed, administrator-trusted CDI spec.
    Cdi { name: String },
    /// The same device nodes must be visible to the console and Podman service.
    Direct { render_node: PathBuf },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodmanApiMode {
    Rootless,
    Rootful,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodmanNetwork {
    Bridge,
    Pasta,
}

/// Administrator-pinned internal bridge identity and provider address. This is
/// a read-only validation primitive; it does not yet enable private networking
/// for inference workloads.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivateNetwork {
    pub name: String,
    pub id: String,
    pub provider_ip: std::net::Ipv4Addr,
}

impl PrivateNetwork {
    fn provider_mac(&self) -> String {
        let [a, b, c, d] = self.provider_ip.octets();
        format!("02:53:{a:02x}:{b:02x}:{c:02x}:{d:02x}")
    }

    fn valid(&self) -> bool {
        crate::domain::id(&self.name)
            && crate::domain::hex_len(&self.id, 64)
            && self.provider_ip.is_private()
            && !self.provider_ip.is_broadcast()
    }

    fn matches_inspection(&self, value: &serde_json::Value) -> bool {
        self.valid()
            && value.get("name").and_then(serde_json::Value::as_str) == Some(self.name.as_str())
            && value.get("id").and_then(serde_json::Value::as_str) == Some(self.id.as_str())
            && value.get("driver").and_then(serde_json::Value::as_str) == Some("bridge")
            && value.get("internal").and_then(serde_json::Value::as_bool) == Some(true)
            && self.matches_subnet(value)
    }

    fn matches_subnet(&self, value: &serde_json::Value) -> bool {
        let Some(subnets) = value
            .get("subnets")
            .and_then(serde_json::Value::as_array)
            .filter(|subnets| !subnets.is_empty() && subnets.len() <= 16)
        else {
            return false;
        };
        let provider = u32::from(self.provider_ip);
        let mut matches = 0;
        for subnet in subnets {
            let Some((address, prefix)) = subnet
                .get("subnet")
                .and_then(serde_json::Value::as_str)
                .and_then(|subnet| subnet.split_once('/'))
            else {
                return false;
            };
            let (Ok(address), Ok(prefix)) =
                (address.parse::<std::net::IpAddr>(), prefix.parse::<u8>())
            else {
                return false;
            };
            let std::net::IpAddr::V4(address) = address else {
                if prefix > 128 {
                    return false;
                }
                continue;
            };
            if !(1..=30).contains(&prefix) {
                return false;
            }
            let mask = u32::MAX << (32 - prefix);
            let base = u32::from(address);
            if base & mask != base {
                return false;
            }
            let broadcast = base | !mask;
            let Some(gateway) = subnet
                .get("gateway")
                .and_then(serde_json::Value::as_str)
                .and_then(|gateway| gateway.parse::<std::net::Ipv4Addr>().ok())
                .map(u32::from)
            else {
                return false;
            };
            if gateway <= base || gateway >= broadcast || gateway & mask != base {
                return false;
            }
            if provider & mask == base {
                if provider == base || provider == broadcast || provider == gateway {
                    return false;
                }
                matches += 1;
            }
        }
        matches == 1
    }

    /// Validate the live container endpoint after inspecting the pinned
    /// network. This does not establish ownership of the container itself.
    pub fn matches_running_container(&self, container: &serde_json::Value) -> bool {
        let Some(networks) = container
            .pointer("/NetworkSettings/Networks")
            .and_then(serde_json::Value::as_object)
            .filter(|networks| networks.len() == 1)
        else {
            return false;
        };
        let Some(endpoint) = networks.get(&self.name) else {
            return false;
        };
        self.valid()
            && container
                .pointer("/State/Running")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            && container
                .pointer("/HostConfig/NetworkMode")
                .and_then(serde_json::Value::as_str)
                == Some("bridge")
            && container
                .pointer("/HostConfig/PortBindings")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|bindings| bindings.is_empty())
            && endpoint
                .get("NetworkID")
                .and_then(serde_json::Value::as_str)
                == Some(self.id.as_str())
            && endpoint
                .get("IPAddress")
                .and_then(serde_json::Value::as_str)
                .and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok())
                == Some(self.provider_ip)
            && endpoint
                .get("MacAddress")
                .and_then(serde_json::Value::as_str)
                == Some(self.provider_mac().as_str())
    }
}

fn valid_amd_cdi(value: &str) -> bool {
    value.strip_prefix("amd.com/gpu=").is_some_and(|device| {
        !device.is_empty()
            && device.len() <= 64
            && device
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    })
}

fn direct_device(path: &Path) -> Result<(serde_json::Value, serde_json::Value), &'static str> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| "podman_gpu_unavailable")?;
    if !meta.file_type().is_char_device() {
        return Err("podman_gpu_unavailable");
    }
    let major = nix::sys::stat::major(meta.rdev());
    let minor = nix::sys::stat::minor(meta.rdev());
    Ok((
        serde_json::json!({"path":path,"type":"c","major":major,"minor":minor,"fileMode":meta.mode() & 0o777}),
        serde_json::json!({"allow":true,"type":"c","major":major,"minor":minor,"access":"rw"}),
    ))
}

fn gpu_spec(gpu: &PodmanGpu, mode: PodmanApiMode) -> Result<serde_json::Value, &'static str> {
    match gpu {
        PodmanGpu::Cdi { name } if valid_amd_cdi(name) => Ok(serde_json::json!({"gpus":[name]})),
        PodmanGpu::Cdi { .. } => Err("invalid_podman_configuration"),
        PodmanGpu::Direct { render_node } => {
            let valid = render_node
                .to_str()
                .and_then(|p| p.strip_prefix("/dev/dri/renderD"))
                .is_some_and(|suffix| {
                    !suffix.is_empty()
                        && suffix.len() <= 6
                        && suffix.bytes().all(|c| c.is_ascii_digit())
                });
            if !valid {
                return Err("invalid_podman_configuration");
            }
            let (kfd, kfd_rule) = direct_device(Path::new("/dev/kfd"))?;
            let (render, render_rule) = direct_device(render_node)?;
            Ok(direct_gpu_spec(
                mode,
                [kfd, render],
                [kfd_rule, render_rule],
            ))
        }
    }
}

fn direct_gpu_spec(
    mode: PodmanApiMode,
    devices: [serde_json::Value; 2],
    rules: [serde_json::Value; 2],
) -> serde_json::Value {
    let mut result = serde_json::json!({"devices": devices});
    if matches!(mode, PodmanApiMode::Rootful) {
        result["device_cgroup_rule"] = serde_json::json!(rules);
    }
    result
}

/// A container created by this client in this process. A label discovered by
/// inventory cannot be converted into this capability.
pub struct CreatedContainer {
    id: String,
    socket: PathBuf,
    installation_id: String,
    gateway_port: u16,
    private_network: Option<Box<PrivateNetwork>>,
    plan_digest: [u8; 32],
    requested_spec: serde_json::Value,
}

impl CreatedContainer {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Observed Podman state, not proof of GPU release or provider readiness.
#[derive(Debug, PartialEq, Eq)]
pub enum CreatedState {
    Created,
    Running,
    Stopped,
}

/// A journal-backed observation. Running alone does not establish readiness;
/// callers must additionally verify provider health and model identity.
pub enum ReconciledContainer {
    Inactive,
    Owned {
        plan: Box<crate::orchestration::ApprovedPlan>,
        container: CreatedContainer,
        state: CreatedState,
    },
}

fn plan_digest(plan: &crate::orchestration::ApprovedPlan) -> Result<[u8; 32], &'static str> {
    let bytes = serde_json::to_vec(plan).map_err(|_| "invalid_podman_configuration")?;
    Ok(Sha256::digest(bytes).into())
}

fn canonical_file(path: &Path) -> bool {
    path.is_absolute() && path.canonicalize().ok().as_deref() == Some(path) && path.is_file()
}

async fn verify_artifacts(
    policy: &crate::orchestration::ApprovalPolicy,
    plan: &crate::orchestration::ApprovedPlan,
    config: &PodmanLaunchConfig,
) -> Result<(), &'static str> {
    let policy = policy.clone();
    let model = plan.model.clone();
    let directory = config.model_directory.clone();
    let owner = config.artifact_owner_uid;
    tokio::task::spawn_blocking(move || {
        crate::artifacts::verify_approved_files(&policy, &model, &directory, owner)
    })
    .await
    .map_err(|_| "artifact_verification_failed")?
}

// The JSON argument is produced only by runtime_command for an approved plan.
// A private temporary file avoids mounting mutable host configuration into the
// runtime; the exact argument is also checked during container inspection.
const STRATA_LAUNCHER: &str = r#"import os,re,sys,tempfile
with open('/run/secrets/ai-box-api-key') as source: raw=source.read(258)
if len(raw)>257: raise SystemExit('Invalid serving credential')
key=raw.strip()
if not re.fullmatch(r'[A-Za-z0-9_-]{32,256}', key): raise SystemExit('Invalid serving credential')
if len(sys.argv)!=2: raise SystemExit('Invalid runtime configuration')
with tempfile.NamedTemporaryFile(mode='w',prefix='strix-strata-',suffix='.json',dir='/tmp',delete=False) as config:
 config.write(sys.argv[1])
os.environ['STRATA_API_KEY']=key
command=['/opt/strata/terminal/serve/server.py','--engine','strata','--config',config.name,'--offline','--strict-model','--host','0.0.0.0','--port','8080']
os.execv(sys.executable,[sys.executable,*command])"#;

fn request_spec(
    policy: &crate::orchestration::ApprovalPolicy,
    plan: &crate::orchestration::ApprovedPlan,
    config: &PodmanLaunchConfig,
) -> Result<serde_json::Value, &'static str> {
    let mut command = crate::orchestration::runtime_command(policy, plan)?;
    if !crate::domain::id(&config.installation_id)
        || !canonical_file(&config.credential_file)
        || config.gateway_port == 0
    {
        return Err("invalid_podman_configuration");
    }
    if let Some(network) = &config.private_network
        && (!network.valid()
            || !matches!(config.network, PodmanNetwork::Bridge)
            || config.gateway_port != 8080)
    {
        return Err("invalid_podman_configuration");
    }
    let gpu = gpu_spec(&config.gpu, config.api_mode)?;
    if let Some(strata_config) = command.strata_config.take() {
        command.args = vec![
            "-c".into(),
            STRATA_LAUNCHER.into(),
            serde_json::to_string(&strata_config).map_err(|_| "invalid_podman_configuration")?,
        ];
    }
    let mut spec = serde_json::json!({
        "name": format!("strix-{}", config.installation_id), "image": plan.runtime.image,
        "entrypoint": command.entrypoint, "command": command.args,
        "labels": {"io.strix-manager.installation": config.installation_id},
        "no_new_privileges": true, "cap_drop": ["ALL"], "read_only_filesystem": true, "read_write_tmpfs": true,
        "netns": {"nsmode": match config.network { PodmanNetwork::Bridge => "bridge", PodmanNetwork::Pasta => "pasta" }},
        "portmappings": [{"host_ip":"127.0.0.1", "host_port":config.gateway_port, "container_port":8080, "range":1, "protocol":"tcp"}],
        "env": {"HOME":"/tmp", "HF_HUB_OFFLINE":"1", "TRANSFORMERS_OFFLINE":"1", "PYTHONNOUSERSITE":"1"}, "shm_size": 1073741824,
        "mounts": [
            {"type":"bind", "source":config.model_directory, "destination":"/models", "options":["rbind","ro","nosuid","nodev"]},
            {"type":"bind", "source":config.credential_file, "destination":"/run/secrets/ai-box-api-key", "options":["bind","ro","nosuid","nodev"]}
        ]
    });
    if let Some(network) = &config.private_network {
        spec.as_object_mut()
            .ok_or("podman_protocol_error")?
            .remove("portmappings");
        spec["networks"] = serde_json::json!({network.name.clone(): {"static_ips":[network.provider_ip.to_string()], "static_mac":network.provider_mac()}});
        spec["labels"]["io.strix-manager.network-id"] = serde_json::json!(network.id);
    }
    if config.selinux_shared_relabel {
        for mount in spec["mounts"]
            .as_array_mut()
            .ok_or("podman_protocol_error")?
        {
            mount["options"]
                .as_array_mut()
                .ok_or("podman_protocol_error")?
                .push(serde_json::json!("z"));
        }
    }
    // Opt-in only in the disposable hardware fixture; the shipped backend
    // keeps the runtime's default logging to avoid exposing request content.
    #[cfg(test)]
    if matches!(std::env::var("STRIX_GPU_TEST_TRACE").as_deref(), Ok("1")) {
        spec["env"]["LLAMA_ARG_LOG_VERBOSITY"] = serde_json::json!("5");
    }
    spec.as_object_mut()
        .ok_or("podman_protocol_error")?
        .extend(gpu.as_object().ok_or("podman_protocol_error")?.clone());
    Ok(spec)
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct OwnershipRecord {
    version: u8,
    id: String,
    socket: String,
    plan_digest: String,
    spec_digest: String,
    #[serde(default)]
    operation: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PendingRecord {
    version: u8,
    operation: String,
    socket: String,
    plan_digest: String,
    spec_digest: String,
}

fn spec_digest(spec: &serde_json::Value) -> Result<String, &'static str> {
    let bytes = serde_json::to_vec(spec).map_err(|_| "invalid_podman_configuration")?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

pub(crate) fn journal_dir(path: &Path) -> Result<std::fs::File, &'static str> {
    use nix::fcntl::{OFlag, open};
    if !path.is_absolute() || path.canonicalize().ok().as_deref() != Some(path) {
        return Err("invalid_podman_journal");
    }
    let fd = open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .map_err(|_| "invalid_podman_journal")?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| "invalid_podman_journal")?;
    if !meta.is_dir() || meta.uid() != nix::unistd::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err("invalid_podman_journal");
    }
    Ok(file)
}

const JOURNAL_NAME: &str = "podman-ownership.json";
const INTENT_NAME: &str = "podman-intent.json";

pub(crate) fn read_private_record<T: serde::de::DeserializeOwned>(
    directory: &Path,
    name: &'static str,
) -> Result<T, &'static str> {
    use nix::fcntl::{OFlag, openat};
    let dir = journal_dir(directory)?;
    let fd = openat(
        &dir,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .map_err(|_| "invalid_podman_journal")?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| "invalid_podman_journal")?;
    if !meta.is_file()
        || meta.uid() != nix::unistd::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > 4096
    {
        return Err("invalid_podman_journal");
    }
    let mut data = Vec::new();
    file.take(4097)
        .read_to_end(&mut data)
        .map_err(|_| "invalid_podman_journal")?;
    if data.len() > 4096 {
        return Err("invalid_podman_journal");
    }
    serde_json::from_slice(&data).map_err(|_| "invalid_podman_journal")
}

fn read_ownership(directory: &Path) -> Result<OwnershipRecord, &'static str> {
    read_private_record(directory, JOURNAL_NAME)
}

pub(crate) fn write_private_record<T: Serialize>(
    directory: &Path,
    name: &'static str,
    record: &T,
) -> Result<(), &'static str> {
    use nix::fcntl::{OFlag, openat};
    let dir = journal_dir(directory)?;
    let data = serde_json::to_vec(record).map_err(|_| "invalid_podman_journal")?;
    if data.len() > 4096 {
        return Err("invalid_podman_journal");
    }
    let temporary = format!(
        ".ownership-{}",
        crate::random().map_err(|_| "podman_journal_failed")?
    );
    let fd = openat(
        &dir,
        temporary.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .map_err(|_| "podman_journal_failed")?;
    let result = (|| {
        let mut file = std::fs::File::from(fd);
        file.write_all(&data).map_err(|_| "podman_journal_failed")?;
        file.sync_all().map_err(|_| "podman_journal_failed")?;
        match rustix::fs::renameat_with(
            &dir,
            temporary.as_str(),
            &dir,
            name,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => return Err("podman_journal_exists"),
            Err(_) => return Err("podman_journal_failed"),
        }
        dir.sync_all().map_err(|_| "podman_journal_failed")?;
        Ok(())
    })();
    let _ = rustix::fs::unlinkat(&dir, temporary.as_str(), rustix::fs::AtFlags::empty());
    result
}

fn clear_intent(directory: &Path, expected: &PendingRecord) -> Result<(), &'static str> {
    let dir = journal_dir(directory)?;
    let current: PendingRecord = read_private_record(directory, INTENT_NAME)?;
    if &current != expected {
        return Err("podman_journal_mismatch");
    }
    rustix::fs::unlinkat(&dir, INTENT_NAME, rustix::fs::AtFlags::empty())
        .map_err(|_| "podman_journal_failed")?;
    dir.sync_all().map_err(|_| "podman_journal_failed")
}

struct ConnectionGuard(tokio::task::JoinHandle<Result<(), hyper::Error>>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl PodmanClient {
    pub fn new(socket: PathBuf) -> Result<Self, &'static str> {
        if !socket.is_absolute() || socket.as_os_str().is_empty() {
            return Err("invalid_podman_socket");
        }
        Ok(Self { socket })
    }

    /// Probe the unversioned Docker-compatible endpoint; performs no mutation.
    pub async fn ping(&self) -> Result<(), &'static str> {
        if self.get("/_ping", RESPONSE_LIMIT).await?.as_ref() != b"OK" {
            return Err("podman_protocol_error");
        }
        Ok(())
    }

    /// Verify a pinned network without creating or modifying it. Rechecking
    /// container membership and endpoint ownership remains a separate step.
    pub async fn verify_private_network(
        &self,
        network: &PrivateNetwork,
    ) -> Result<(), &'static str> {
        if !network.valid() {
            return Err("invalid_podman_network");
        }
        let path = format!("/v4.0.0/libpod/networks/{}/json", network.id);
        let body = self
            .request(Method::GET, &path, None, &[StatusCode::OK], INVENTORY_LIMIT)
            .await?;
        let value = serde_json::from_slice(&body).map_err(|_| "podman_protocol_error")?;
        if !network.matches_inspection(&value) {
            return Err("podman_network_changed");
        }
        Ok(())
    }

    /// Observe all containers. Caller must separately verify ownership and GPU use.
    pub async fn inventory(&self) -> Result<Vec<ContainerSummary>, &'static str> {
        let body = self
            .get("/v4.0.0/libpod/containers/json?all=true", INVENTORY_LIMIT)
            .await?;
        let records: Vec<ContainerSummary> =
            serde_json::from_slice(&body).map_err(|_| "podman_protocol_error")?;
        if records.len() > 1024
            || records
                .iter()
                .any(|record| !crate::domain::hex_len(&record.id, 64))
        {
            return Err("podman_protocol_error");
        }
        Ok(records)
    }

    pub async fn preflight(
        &self,
        policy: &crate::orchestration::ApprovalPolicy,
        plan: &crate::orchestration::ApprovedPlan,
        config: &PodmanLaunchConfig,
    ) -> Result<(), &'static str> {
        request_spec(policy, plan, config)?;
        self.ping().await?;
        if let Some(network) = &config.private_network {
            self.verify_private_network(network).await?;
        }
        verify_artifacts(policy, plan, config).await
    }

    /// Create a verified workload. This preliminary primitive is not a backend.
    /// Callers must serialize operations and handle ambiguous API timeouts.
    pub async fn create_approved(
        &self,
        policy: &crate::orchestration::ApprovalPolicy,
        plan: &crate::orchestration::ApprovedPlan,
        config: &PodmanLaunchConfig,
    ) -> Result<CreatedContainer, &'static str> {
        let spec = request_spec(policy, plan, config)?;
        verify_artifacts(policy, plan, config).await?;
        self.submit_spec(plan, config, spec).await
    }

    async fn submit_spec(
        &self,
        plan: &crate::orchestration::ApprovedPlan,
        config: &PodmanLaunchConfig,
        spec: serde_json::Value,
    ) -> Result<CreatedContainer, &'static str> {
        if let Some(network) = &config.private_network {
            self.verify_private_network(network).await?;
        }
        let body = serde_json::to_vec(&spec).map_err(|_| "podman_protocol_error")?;
        let response = self
            .request(
                Method::POST,
                "/v4.0.0/libpod/containers/create",
                Some(body),
                &[StatusCode::CREATED],
                RESPONSE_LIMIT,
            )
            .await?;
        #[derive(Deserialize)]
        struct Created {
            #[serde(rename = "Id")]
            id: String,
        }
        let created: Created =
            serde_json::from_slice(&response).map_err(|_| "podman_protocol_error")?;
        if !crate::domain::hex_len(&created.id, 64) {
            return Err("podman_protocol_error");
        }
        Ok(CreatedContainer {
            id: created.id,
            socket: self.socket.clone(),
            installation_id: config.installation_id.clone(),
            gateway_port: config.gateway_port,
            private_network: config.private_network.clone().map(Box::new),
            plan_digest: plan_digest(plan)?,
            requested_spec: spec,
        })
    }

    /// Persist a unique intent before contacting Podman, then record the created
    /// container. If the API result is ambiguous, the intent remains for recovery.
    /// Caller must serialize lifecycle operations and honor the journal trust boundary.
    pub async fn create_recorded(
        &self,
        directory: &Path,
        policy: &crate::orchestration::ApprovalPolicy,
        plan: &crate::orchestration::ApprovedPlan,
        config: &PodmanLaunchConfig,
    ) -> Result<CreatedContainer, &'static str> {
        let mut spec = request_spec(policy, plan, config)?;
        verify_artifacts(policy, plan, config).await?;
        let dir = journal_dir(directory)?;
        match rustix::fs::statat(&dir, JOURNAL_NAME, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err("podman_journal_exists"),
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err("podman_journal_failed"),
        }
        let operation = crate::random().map_err(|_| "podman_journal_failed")?;
        spec["labels"]["io.strix-manager.operation"] = serde_json::json!(operation);
        let intent = PendingRecord {
            version: 1,
            operation,
            socket: self.socket.to_str().ok_or("invalid_podman_journal")?.into(),
            plan_digest: hex::encode(plan_digest(plan)?),
            spec_digest: spec_digest(&spec)?,
        };
        write_private_record(directory, INTENT_NAME, &intent)?;
        let container = self.submit_spec(plan, config, spec).await?;
        self.save_ownership(&container, directory)?;
        clear_intent(directory, &intent)?;
        Ok(container)
    }

    /// Reconcile a private journal and Podman inventory after a restart.
    /// A discovered label is never enough to adopt a container. The config
    /// resolver must use only administrator-controlled configuration.
    /// Caller must serialize this with all lifecycle and journal operations.
    pub async fn reconcile<F>(
        &self,
        directory: &Path,
        policy: &crate::orchestration::ApprovalPolicy,
        installation_id: &str,
        config_for: F,
    ) -> Result<ReconciledContainer, &'static str>
    where
        F: FnOnce(&crate::orchestration::ApprovedPlan) -> Result<PodmanLaunchConfig, &'static str>,
    {
        let dir = journal_dir(directory)?;
        let exists =
            |name| match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(_) => Err("podman_journal_failed"),
            };
        let pending = exists(INTENT_NAME)?;
        let owned = exists(JOURNAL_NAME)?;
        if !pending && !owned {
            let inventory = self.inventory().await?;
            return if managed_candidate(&inventory, installation_id)?.is_some() {
                Err("podman_unrecorded_workload")
            } else {
                Ok(ReconciledContainer::Inactive)
            };
        }
        let digest = if pending {
            let intent: PendingRecord = read_private_record(directory, INTENT_NAME)?;
            intent.plan_digest
        } else {
            read_ownership(directory)?.plan_digest
        };
        let mut matches = policy
            .plans()
            .iter()
            .filter(|plan| plan_digest(plan).is_ok_and(|actual| hex::encode(actual) == digest));
        let plan = matches.next().ok_or("podman_journal_unapproved")?.clone();
        if matches.next().is_some() {
            return Err("podman_journal_unapproved");
        }
        let config = config_for(&plan)?;
        if config.installation_id != installation_id {
            return Err("invalid_podman_configuration");
        }
        let container = if pending {
            self.recover_pending(directory, policy, &plan, &config)
                .await?
        } else {
            let recorded = self.recorded_container(directory, policy, &plan, &config)?;
            let inventory = self.inventory().await?;
            match managed_candidate(&inventory, installation_id)? {
                Some(candidate) if candidate.id == recorded.id => {}
                None if !inventory.iter().any(|entry| entry.id == recorded.id) => {
                    // The remove may have completed before its reply was lost.
                    self.retire_ownership(&recorded, directory).await?;
                    return Ok(ReconciledContainer::Inactive);
                }
                _ => return Err("podman_journal_mismatch"),
            }
            verify_artifacts(policy, &plan, &config).await?;
            recorded
        };
        let inventory = self.inventory().await?;
        let candidate = managed_candidate(&inventory, installation_id)?
            .ok_or("podman_recorded_workload_missing")?;
        if candidate.id != container.id {
            return Err("podman_journal_mismatch");
        }
        let state = self.state_created(&container).await?;
        Ok(ReconciledContainer::Owned {
            plan: Box::new(plan),
            container,
            state,
        })
    }

    /// Reconcile an interrupted recorded create. No matching container remains
    /// unresolved because Podman may still be processing the original request.
    /// A matching label is only a locator: the returned object must also pass
    /// the current approval, artifact and container inspection checks.
    pub async fn recover_pending(
        &self,
        directory: &Path,
        policy: &crate::orchestration::ApprovalPolicy,
        plan: &crate::orchestration::ApprovedPlan,
        config: &PodmanLaunchConfig,
    ) -> Result<CreatedContainer, &'static str> {
        let intent: PendingRecord = read_private_record(directory, INTENT_NAME)?;
        let mut spec = request_spec(policy, plan, config)?;
        if intent.version != 1
            || !crate::domain::hex_len(&intent.operation, 64)
            || self.socket.to_str() != Some(intent.socket.as_str())
            || intent.plan_digest != hex::encode(plan_digest(plan)?)
        {
            return Err("podman_journal_mismatch");
        }
        spec["labels"]["io.strix-manager.operation"] = serde_json::json!(intent.operation);
        if spec_digest(&spec)? != intent.spec_digest {
            return Err("podman_journal_mismatch");
        }
        verify_artifacts(policy, plan, config).await?;
        let records = self.inventory().await?;
        let mut matches = records.iter().filter(|record| {
            record.labels.as_ref().is_some_and(|labels| {
                labels.get("io.strix-manager.operation") == Some(&intent.operation)
                    && labels.get("io.strix-manager.installation") == Some(&config.installation_id)
            })
        });
        let candidate = matches.next().ok_or("podman_pending_unresolved")?;
        if matches.next().is_some() {
            return Err("multiple_managed_workloads");
        }
        let container = CreatedContainer {
            id: candidate.id.clone(),
            socket: self.socket.clone(),
            installation_id: config.installation_id.clone(),
            gateway_port: config.gateway_port,
            private_network: config.private_network.clone().map(Box::new),
            plan_digest: plan_digest(plan)?,
            requested_spec: spec,
        };
        self.state_created(&container).await?;
        match self.save_ownership(&container, directory) {
            Ok(()) => {}
            Err("podman_journal_exists") => {
                let record = read_ownership(directory)?;
                if record.version != 1
                    || record.id != container.id
                    || record.socket != intent.socket
                    || record.plan_digest != intent.plan_digest
                    || record.spec_digest != intent.spec_digest
                    || record.operation.as_deref() != Some(intent.operation.as_str())
                {
                    return Err("podman_journal_mismatch");
                }
            }
            Err(error) => return Err(error),
        }
        clear_intent(directory, &intent)?;
        Ok(container)
    }

    /// Save a creation capability in a private, administrator-selected journal
    /// directory. A previous record is never overwritten. The journal owner has
    /// the authority of the configured Podman API and must be trusted.
    pub fn save_ownership(
        &self,
        container: &CreatedContainer,
        directory: &Path,
    ) -> Result<(), &'static str> {
        self.check_container(container)?;
        let socket = self.socket.to_str().ok_or("invalid_podman_journal")?;
        let record = OwnershipRecord {
            version: 1,
            id: container.id.clone(),
            socket: socket.into(),
            plan_digest: hex::encode(container.plan_digest),
            spec_digest: spec_digest(&container.requested_spec)?,
            operation: container
                .requested_spec
                .pointer("/labels/io.strix-manager.operation")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        };
        write_private_record(directory, JOURNAL_NAME, &record)
    }

    /// Recover only a protected record that matches the current approved plan,
    /// administrator settings and Podman inspection. Labels alone never grant
    /// control. Caller must serialize operations and verify GPU and endpoint
    /// behavior separately before managing a recovered workload.
    pub async fn recover_ownership(
        &self,
        directory: &Path,
        policy: &crate::orchestration::ApprovalPolicy,
        plan: &crate::orchestration::ApprovedPlan,
        config: &PodmanLaunchConfig,
    ) -> Result<CreatedContainer, &'static str> {
        let container = self.recorded_container(directory, policy, plan, config)?;
        verify_artifacts(policy, plan, config).await?;
        self.state_created(&container).await?;
        Ok(container)
    }

    fn recorded_container(
        &self,
        directory: &Path,
        policy: &crate::orchestration::ApprovalPolicy,
        plan: &crate::orchestration::ApprovedPlan,
        config: &PodmanLaunchConfig,
    ) -> Result<CreatedContainer, &'static str> {
        let mut spec = request_spec(policy, plan, config)?;
        let record = read_ownership(directory)?;
        if let Some(operation) = &record.operation {
            if !crate::domain::hex_len(operation, 64) {
                return Err("podman_journal_mismatch");
            }
            spec["labels"]["io.strix-manager.operation"] = serde_json::json!(operation);
        }
        let digest = plan_digest(plan)?;
        if record.version != 1
            || !crate::domain::hex_len(&record.id, 64)
            || self.socket.to_str() != Some(record.socket.as_str())
            || record.plan_digest != hex::encode(digest)
            || record.spec_digest != spec_digest(&spec)?
        {
            return Err("podman_journal_mismatch");
        }
        Ok(CreatedContainer {
            id: record.id,
            socket: self.socket.clone(),
            installation_id: config.installation_id.clone(),
            gateway_port: config.gateway_port,
            private_network: config.private_network.clone().map(Box::new),
            plan_digest: digest,
            requested_spec: spec,
        })
    }

    /// Retire a matching ownership record only after Podman reports the exact
    /// container ID absent. Caller must serialize this with lifecycle changes.
    /// This never stops or removes a container or its model data.
    pub async fn retire_ownership(
        &self,
        container: &CreatedContainer,
        directory: &Path,
    ) -> Result<(), &'static str> {
        self.check_container(container)?;
        let expected = read_ownership(directory)?;
        if expected.version != 1
            || expected.id != container.id
            || self.socket.to_str() != Some(expected.socket.as_str())
            || expected.plan_digest != hex::encode(container.plan_digest)
            || expected.spec_digest != spec_digest(&container.requested_spec)?
        {
            return Err("podman_journal_mismatch");
        }
        let dir = journal_dir(directory)?;
        match rustix::fs::statat(&dir, INTENT_NAME, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err("podman_pending_unresolved"),
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err("podman_journal_failed"),
        }
        if self
            .inventory()
            .await?
            .iter()
            .any(|item| item.id == container.id)
        {
            return Err("podman_container_still_exists");
        }
        let dir = journal_dir(directory)?;
        match rustix::fs::statat(&dir, INTENT_NAME, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err("podman_pending_unresolved"),
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err("podman_journal_failed"),
        }
        if read_ownership(directory)? != expected {
            return Err("podman_journal_mismatch");
        }
        rustix::fs::unlinkat(&dir, JOURNAL_NAME, rustix::fs::AtFlags::empty())
            .map_err(|_| "podman_journal_failed")?;
        dir.sync_all().map_err(|_| "podman_journal_failed")?;
        Ok(())
    }

    /// Inspect only a container created by this client. Its ID and installation
    /// label are checked, but its process and mounts still require qualification.
    pub async fn state_created(
        &self,
        container: &CreatedContainer,
    ) -> Result<CreatedState, &'static str> {
        self.check_container(container)?;
        if let Some(network) = &container.private_network {
            self.verify_private_network(network).await?;
        }
        let path = format!("/v4.0.0/libpod/containers/{}/json", container.id);
        let body = self
            .request(Method::GET, &path, None, &[StatusCode::OK], INVENTORY_LIMIT)
            .await?;
        let value: serde_json::Value =
            serde_json::from_slice(&body).map_err(|_| "podman_protocol_error")?;
        check_inspection(&value, container)?;
        match value
            .pointer("/State/Status")
            .and_then(serde_json::Value::as_str)
        {
            Some("created") => Ok(CreatedState::Created),
            Some("running")
                if value
                    .pointer("/State/Running")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true) =>
            {
                Ok(CreatedState::Running)
            }
            Some("exited" | "stopped")
                if value
                    .pointer("/State/Running")
                    .and_then(serde_json::Value::as_bool)
                    == Some(false) =>
            {
                Ok(CreatedState::Stopped)
            }
            _ => Err("podman_container_unavailable"),
        }
    }

    /// Check process state and the configured loopback provider before and after
    /// the health and alias probes. Callers must verify workload ownership and
    /// artifact immutability and ensure the socket shares the host network.
    pub async fn verify_running_identity(
        &self,
        container: &CreatedContainer,
        policy: &crate::orchestration::ApprovalPolicy,
        plan: &crate::orchestration::ApprovedPlan,
        probe: &crate::provider::ProviderProbe,
    ) -> Result<(), &'static str> {
        policy.authorize(plan)?;
        if container.plan_digest != plan_digest(plan)? {
            return Err("podman_plan_changed");
        }
        let address_matches = container.private_network.as_ref().map_or_else(
            || probe.address().ip().is_loopback(),
            |network| probe.address().ip() == std::net::IpAddr::V4(network.provider_ip),
        );
        if !address_matches || probe.address().port() != container.gateway_port {
            return Err("invalid_provider_configuration");
        }
        if self.state_created(container).await? != CreatedState::Running {
            return Err("podman_not_running");
        }
        probe.verify_health(policy, plan).await?;
        probe.verify_identity(policy, plan).await?;
        if self.state_created(container).await? != CreatedState::Running {
            return Err("podman_not_running");
        }
        Ok(())
    }

    /// Start only a container returned by `create_approved` in this process.
    /// Success means Podman accepted start, not that inference is ready.
    pub async fn start_created(&self, container: &CreatedContainer) -> Result<(), &'static str> {
        self.check_container(container)?;
        let path = format!("/v4.0.0/libpod/containers/{}/start", container.id);
        self.request(
            Method::POST,
            &path,
            None,
            &[StatusCode::NO_CONTENT],
            RESPONSE_LIMIT,
        )
        .await?;
        Ok(())
    }

    /// Stop a container created through this client; already-stopped is success.
    /// The fixed grace period avoids an indefinite Podman request.
    pub async fn stop_created(&self, container: &CreatedContainer) -> Result<(), &'static str> {
        self.check_container(container)?;
        let path = format!("/v4.0.0/libpod/containers/{}/stop?t=10", container.id);
        self.request_with_deadline(
            Method::POST,
            &path,
            None,
            &[StatusCode::NO_CONTENT, StatusCode::NOT_MODIFIED],
            RESPONSE_LIMIT,
            Duration::from_secs(20),
        )
        .await?;
        Ok(())
    }

    /// Remove only a stopped container created through this client. Podman must
    /// reject removal of running containers; no force or volume deletion is used.
    pub async fn remove_created(&self, container: &CreatedContainer) -> Result<(), &'static str> {
        self.check_container(container)?;
        let path = format!("/v4.0.0/libpod/containers/{}", container.id);
        let body = self
            .request(
                Method::DELETE,
                &path,
                None,
                &[StatusCode::OK],
                RESPONSE_LIMIT,
            )
            .await?;
        #[derive(Deserialize)]
        struct Removed {
            #[serde(rename = "Id")]
            id: String,
            #[serde(rename = "Err")]
            error: Option<String>,
        }
        let reports: Vec<Removed> =
            serde_json::from_slice(&body).map_err(|_| "podman_protocol_error")?;
        if reports.len() != 1
            || reports[0].id != container.id
            || reports[0].error.as_deref().is_some_and(|e| !e.is_empty())
        {
            return Err("podman_remove_failed");
        }
        Ok(())
    }

    fn check_container(&self, container: &CreatedContainer) -> Result<(), &'static str> {
        if container.socket != self.socket || !crate::domain::hex_len(&container.id, 64) {
            return Err("podman_invalid_container_capability");
        }
        Ok(())
    }

    async fn get(
        &self,
        path: &'static str,
        limit: usize,
    ) -> Result<axum::body::Bytes, &'static str> {
        self.request(Method::GET, path, None, &[StatusCode::OK], limit)
            .await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        expected: &[StatusCode],
        limit: usize,
    ) -> Result<axum::body::Bytes, &'static str> {
        self.request_with_deadline(method, path, body, expected, limit, DEADLINE)
            .await
    }

    async fn request_with_deadline(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        expected: &[StatusCode],
        limit: usize,
        deadline: Duration,
    ) -> Result<axum::body::Bytes, &'static str> {
        tokio::time::timeout(deadline, async {
            let stream = UnixStream::connect(&self.socket)
                .await
                .map_err(|_| "podman_unavailable")?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|_| "podman_protocol_error")?;
            let _connection = ConnectionGuard(tokio::spawn(connection));
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "localhost")
                .header("connection", "close");
            if body.is_some() {
                request = request.header("content-type", "application/json");
            }
            let request = request
                .body(Body::from(body.unwrap_or_default()))
                .map_err(|_| "podman_protocol_error")?;
            async {
                let response = sender
                    .send_request(request)
                    .await
                    .map_err(|_| "podman_protocol_error")?;
                if !expected.contains(&response.status()) {
                    return Err("podman_unavailable");
                }
                to_bytes(Body::new(response.into_body()), limit)
                    .await
                    .map_err(|_| "podman_protocol_error")
            }
            .await
        })
        .await
        .map_err(|_| "podman_deadline")?
    }
}

/// Compare the immutable serving configuration with the exact approved request.
/// Device access, SELinux confinement, runtime image contents and network
/// namespace ownership still require independent validation.
fn check_inspection(
    value: &serde_json::Value,
    container: &CreatedContainer,
) -> Result<(), &'static str> {
    let spec = &container.requested_spec;
    let expected_digest = spec["image"]
        .as_str()
        .and_then(|image| image.split_once('@'))
        .map(|(_, digest)| digest)
        .ok_or("podman_container_changed")?;
    if value["Id"].as_str() != Some(container.id.as_str())
        || value["ImageDigest"].as_str() != Some(expected_digest)
        || value
            .pointer("/Config/Labels/io.strix-manager.installation")
            .and_then(serde_json::Value::as_str)
            != Some(container.installation_id.as_str())
        || !entrypoint_matches(value.pointer("/Config/Entrypoint"), spec.get("entrypoint"))
        || value.pointer("/Config/Cmd") != spec.get("command")
        || value
            .pointer("/HostConfig/Privileged")
            .and_then(serde_json::Value::as_bool)
            != Some(false)
        || value
            .pointer("/HostConfig/ReadonlyRootfs")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        || value
            .pointer("/HostConfig/NetworkMode")
            .and_then(serde_json::Value::as_str)
            != spec
                .pointer("/netns/nsmode")
                .and_then(serde_json::Value::as_str)
    {
        return Err("podman_container_changed");
    }
    if let Some(operation) = spec.pointer("/labels/io.strix-manager.operation")
        && value.pointer("/Config/Labels/io.strix-manager.operation") != Some(operation)
    {
        return Err("podman_container_changed");
    }
    let security = value
        .pointer("/HostConfig/SecurityOpt")
        .and_then(serde_json::Value::as_array)
        .ok_or("podman_container_changed")?;
    if !security
        .iter()
        .any(|item| item.as_str() == Some("no-new-privileges"))
    {
        return Err("podman_container_changed");
    }
    if value
        .pointer("/HostConfig/CapAdd")
        .and_then(serde_json::Value::as_array)
        .is_none_or(|caps| !caps.is_empty())
    {
        return Err("podman_container_changed");
    }
    let mounts = value
        .get("Mounts")
        .and_then(serde_json::Value::as_array)
        .filter(|items| items.len() == 2)
        .ok_or("podman_container_changed")?;
    for expected in spec["mounts"]
        .as_array()
        .filter(|items| items.len() == 2)
        .ok_or("podman_container_changed")?
    {
        let count = mounts
            .iter()
            .filter(|mount| {
                mount["Type"] == "bind"
                    && mount["Source"] == expected["source"]
                    && mount["Destination"] == expected["destination"]
                    && mount["RW"] == false
            })
            .count();
        if count != 1 {
            return Err("podman_container_changed");
        }
    }
    if let Some(network) = &container.private_network {
        if value
            .pointer("/Config/Labels/io.strix-manager.network-id")
            .and_then(serde_json::Value::as_str)
            != Some(network.id.as_str())
        {
            return Err("podman_container_changed");
        }
        if value
            .pointer("/State/Running")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            return if network.matches_running_container(value) {
                Ok(())
            } else {
                Err("podman_container_changed")
            };
        }
        let Some(networks) = value
            .pointer("/NetworkSettings/Networks")
            .and_then(serde_json::Value::as_object)
            .filter(|networks| networks.len() == 1)
        else {
            return Err("podman_container_changed");
        };
        if networks
            .get(&network.name)
            .and_then(|endpoint| endpoint.get("NetworkID"))
            .and_then(serde_json::Value::as_str)
            != Some(network.id.as_str())
            || value
                .pointer("/HostConfig/PortBindings")
                .and_then(serde_json::Value::as_object)
                .is_none_or(|bindings| !bindings.is_empty())
        {
            return Err("podman_container_changed");
        }
        return Ok(());
    }
    let bindings = value
        .pointer("/HostConfig/PortBindings")
        .and_then(serde_json::Value::as_object)
        .filter(|bindings| bindings.len() == 1)
        .ok_or("podman_container_changed")?;
    let ports = bindings
        .get("8080/tcp")
        .and_then(serde_json::Value::as_array)
        .filter(|ports| ports.len() == 1)
        .ok_or("podman_container_changed")?;
    if ports[0]["HostIp"] != "127.0.0.1"
        || ports[0]["HostPort"]
            .as_str()
            .and_then(|port| port.parse::<u16>().ok())
            != Some(container.gateway_port)
    {
        return Err("podman_container_changed");
    }
    Ok(())
}

fn entrypoint_matches(
    observed: Option<&serde_json::Value>,
    requested: Option<&serde_json::Value>,
) -> bool {
    let Some(requested) = requested else {
        return false;
    };
    let Some([entry]) = requested.as_array().map(Vec::as_slice) else {
        return false;
    };
    entry.is_string() && (observed == Some(entry) || observed == Some(requested))
}

#[cfg(test)]
mod tests {
    use super::{
        ContainerSummary, CreatedContainer, PodmanApiMode, PodmanClient, PodmanGpu,
        PodmanLaunchConfig, PodmanNetwork, PrivateNetwork, check_inspection, direct_device,
        direct_gpu_spec, gpu_spec, managed_candidate, valid_amd_cdi,
    };

    #[test]
    fn private_network_requires_exact_internal_bridge_identity() {
        use serde_json::json;
        let network = PrivateNetwork {
            name: "strix-internal".into(),
            id: "a".repeat(64),
            provider_ip: "10.89.1.42".parse().unwrap(),
        };
        let valid = json!({"name": "strix-internal", "id": "a".repeat(64), "driver": "bridge", "internal": true, "subnets":[{"subnet":"10.89.1.0/24","gateway":"10.89.1.1"}]});
        assert!(network.matches_inspection(&valid));
        for (key, changed) in [
            ("name", json!("other")),
            ("id", json!("b".repeat(64))),
            ("driver", json!("macvlan")),
            ("internal", json!(false)),
        ] {
            let mut value = valid.clone();
            value[key] = changed;
            assert!(!network.matches_inspection(&value));
        }
        let mut public = network.clone();
        public.provider_ip = "8.8.8.8".parse().unwrap();
        assert!(!public.matches_inspection(&valid));
        for invalid in ["10.89.1.0", "10.89.1.1", "10.89.1.255", "10.89.2.42"] {
            let mut changed = network.clone();
            changed.provider_ip = invalid.parse().unwrap();
            assert!(!changed.matches_inspection(&valid));
        }
        for invalid in [
            json!([]),
            json!([{"subnet":"10.89.1.1/24","gateway":"10.89.1.1"}]),
            json!([{"subnet":"10.89.1.0/31","gateway":"10.89.1.1"}]),
            json!([{"subnet":"10.89.1.0/24","gateway":"10.89.2.1"}]),
            json!([{"subnet":"10.89.1.0/24","gateway":"10.89.1.1"},{"subnet":"10.89.1.0/24","gateway":"10.89.1.2"}]),
        ] {
            let mut changed = valid.clone();
            changed["subnets"] = invalid;
            assert!(!network.matches_inspection(&changed));
        }
        let mut unsafe_id = network;
        unsafe_id.id = "../anything".into();
        assert!(!unsafe_id.matches_inspection(&valid));
    }

    #[test]
    fn private_network_endpoint_rejects_changed_addresses_and_exposure() {
        use serde_json::json;
        let network = PrivateNetwork {
            name: "strix-internal".into(),
            id: "a".repeat(64),
            provider_ip: "10.89.1.42".parse().unwrap(),
        };
        let valid = json!({"State":{"Running":true}, "HostConfig":{"NetworkMode":"bridge", "PortBindings":{}}, "NetworkSettings":{"Networks":{"strix-internal":{"NetworkID":"a".repeat(64), "IPAddress":"10.89.1.42", "MacAddress":"02:53:0a:59:01:2a"}}}});
        assert!(network.matches_running_container(&valid));
        for (pointer, changed) in [
            ("/State/Running", json!(false)),
            ("/HostConfig/NetworkMode", json!("host")),
            (
                "/HostConfig/PortBindings",
                json!({"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":"8080"}]}),
            ),
            (
                "/NetworkSettings/Networks/strix-internal/IPAddress",
                json!("10.89.1.43"),
            ),
            (
                "/NetworkSettings/Networks/strix-internal/NetworkID",
                json!("b".repeat(64)),
            ),
            (
                "/NetworkSettings/Networks/strix-internal/MacAddress",
                json!("02:53:0a:59:01:2b"),
            ),
        ] {
            let mut value = valid.clone();
            *value.pointer_mut(pointer).unwrap() = changed;
            assert!(!network.matches_running_container(&value), "{pointer}");
        }
        let mut extra = valid.clone();
        extra["NetworkSettings"]["Networks"]["other"] = json!({});
        assert!(!network.matches_running_container(&extra));
    }

    #[tokio::test]
    async fn private_network_is_checked_over_the_configured_socket() {
        let root = std::env::temp_dir().join(format!("strix-network-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let socket = root.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            assert!(String::from_utf8(request).unwrap().starts_with(&format!(
                "GET /v4.0.0/libpod/networks/{}/json HTTP/1.1\r\n",
                "a".repeat(64)
            )));
            let body = serde_json::json!({"name":"strix-internal", "id":"a".repeat(64), "driver":"bridge", "internal":true, "subnets":[{"subnet":"10.89.1.0/24","gateway":"10.89.1.1"}]}).to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let client = PodmanClient::new(socket).unwrap();
        let network = PrivateNetwork {
            name: "strix-internal".into(),
            id: "a".repeat(64),
            provider_ip: "10.89.1.42".parse().unwrap(),
        };
        assert_eq!(client.verify_private_network(&network).await, Ok(()));
        server.await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspection_rejects_changed_image_mount_and_port() {
        use serde_json::json;
        let digest = format!("sha256:{}", "a".repeat(64));
        let container = CreatedContainer {
            id: "b".repeat(64),
            socket: "/tmp/api.sock".into(),
            installation_id: "fixture".into(),
            gateway_port: 8080,
            private_network: None,
            plan_digest: [0; 32],
            requested_spec: json!({"image":format!("example.invalid/image@{digest}"),"entrypoint":["/server"],"command":["--model","/models/model"],"netns":{"nsmode":"pasta"},"mounts":[{"source":"/model","destination":"/models"},{"source":"/key","destination":"/run/secrets/ai-box-api-key"}]}),
        };
        let mut value = json!({"Id":"b".repeat(64),"ImageDigest":digest,"Config":{"Entrypoint":["/server"],"Cmd":["--model","/models/model"],"Labels":{"io.strix-manager.installation":"fixture"}},"Mounts":[{"Type":"bind","Source":"/model","Destination":"/models","RW":false},{"Type":"bind","Source":"/key","Destination":"/run/secrets/ai-box-api-key","RW":false}],"HostConfig":{"Privileged":false,"ReadonlyRootfs":true,"NetworkMode":"pasta","SecurityOpt":["no-new-privileges"],"CapAdd":[],"PortBindings":{"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":"8080"}]}}});
        assert_eq!(check_inspection(&value, &container), Ok(()));
        value["Config"]["Entrypoint"] = json!("/server");
        assert_eq!(check_inspection(&value, &container), Ok(()));
        value["Config"]["Entrypoint"] = json!("/other");
        assert_eq!(
            check_inspection(&value, &container),
            Err("podman_container_changed")
        );
        value["Config"]["Entrypoint"] = json!("/server");
        value["ImageDigest"] = json!(format!("sha256:{}", "c".repeat(64)));
        assert_eq!(
            check_inspection(&value, &container),
            Err("podman_container_changed")
        );
        value["ImageDigest"] = json!(digest);
        value["Mounts"][0]["RW"] = json!(true);
        assert_eq!(
            check_inspection(&value, &container),
            Err("podman_container_changed")
        );
        value["Mounts"][0]["RW"] = json!(false);
        value["HostConfig"]["PortBindings"]["8080/tcp"][0]["HostIp"] = json!("0.0.0.0");
        assert_eq!(
            check_inspection(&value, &container),
            Err("podman_container_changed")
        );
    }
    use std::path::PathBuf;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };

    #[test]
    fn rejects_relative_socket_paths() {
        assert!(PodmanClient::new(PathBuf::from("relative.sock")).is_err());
        assert!(valid_amd_cdi("amd.com/gpu=0"));
        for invalid in [
            "amd.com/gpu=",
            "amd.com/gpu=all/../x",
            "other/gpu=0",
            "amd.com/gpu=0,all",
        ] {
            assert!(!valid_amd_cdi(invalid));
        }
        for invalid in [
            "/dev/null",
            "/dev/dri/renderD../x",
            "/dev/dri/renderD",
            "/dev/dri/renderD12extra",
        ] {
            assert_eq!(
                gpu_spec(
                    &PodmanGpu::Direct {
                        render_node: invalid.into()
                    },
                    PodmanApiMode::Rootless
                ),
                Err("invalid_podman_configuration")
            );
        }
        let (device, rule) = direct_device(std::path::Path::new("/dev/null")).unwrap();
        assert_eq!(device["type"], "c");
        assert_eq!(device["major"], rule["major"]);
        assert_eq!(device["minor"], rule["minor"]);
        assert_eq!(rule["access"], "rw");
        let rootless = direct_gpu_spec(
            PodmanApiMode::Rootless,
            [device.clone(), device.clone()],
            [rule.clone(), rule.clone()],
        );
        assert!(rootless.get("device_cgroup_rule").is_none());
        let rootful = direct_gpu_spec(
            PodmanApiMode::Rootful,
            [device.clone(), device],
            [rule.clone(), rule],
        );
        assert_eq!(rootful["device_cgroup_rule"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn discovery_rejects_ambiguous_ownership() {
        let record = |id: char, installation: &str| ContainerSummary {
            id: id.to_string().repeat(64),
            names: vec![],
            image: "example.invalid/image".into(),
            state: "running".into(),
            labels: Some([("io.strix-manager.installation".into(), installation.into())].into()),
        };
        let records = vec![record('a', "other"), record('b', "node-1")];
        assert_eq!(
            managed_candidate(&records, "node-1").unwrap().unwrap().id,
            "b".repeat(64)
        );
        assert!(managed_candidate(&records, "node-2").unwrap().is_none());
        assert!(managed_candidate(&records, "../bad").is_err());
        let records = vec![record('a', "node-1"), record('b', "node-1")];
        assert!(matches!(
            managed_candidate(&records, "node-1"),
            Err("multiple_managed_workloads")
        ));
    }

    #[tokio::test]
    #[ignore = "requires a separately configured disposable Podman API socket"]
    async fn probes_configured_real_service_when_provided() {
        let socket = std::env::var_os("STRIX_TEST_PODMAN_SOCKET")
            .expect("set STRIX_TEST_PODMAN_SOCKET to a disposable Podman API socket");
        let client = PodmanClient::new(socket.into()).unwrap();
        assert_eq!(client.ping().await, Ok(()));
        client.inventory().await.expect("read-only inventory");
    }

    #[tokio::test]
    async fn probes_only_the_expected_endpoint_and_rejects_bad_responses() {
        let root = std::env::temp_dir().join(format!(
            "strix-podman-{}-{}",
            std::process::id(),
            crate::random().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let socket = root.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            for (path, body) in [
                ("/_ping", "OK"),
                ("/_ping", "BAD"),
                ("/v4.0.0/libpod/containers/json?all=true", "[]"),
                (
                    "/v4.0.0/libpod/containers/json?all=true",
                    r#"[{"Id":"bad","Names":[],"Image":"x","State":"running"}]"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    assert!(request.len() < 1024);
                    request.push(stream.read_u8().await.unwrap());
                }
                assert!(request.starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let client = PodmanClient::new(socket.clone()).unwrap();
        assert_eq!(client.ping().await, Ok(()));
        assert_eq!(client.ping().await, Err("podman_protocol_error"));
        assert!(client.inventory().await.unwrap().is_empty());
        assert!(matches!(
            client.inventory().await,
            Err("podman_protocol_error")
        ));
        server.await.unwrap();
        std::fs::remove_file(socket).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn creates_only_an_approved_verified_spec_and_starts_returned_id() {
        use crate::{
            domain::{Adapter, Format, Profile},
            engine::Catalog,
            orchestration::{ApprovalPolicy, ApprovedPlan},
        };
        let root =
            std::env::temp_dir().join(format!("strix-podman-create-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let model_dir = root.join("models");
        std::fs::create_dir(&model_dir).unwrap();
        std::fs::write(
            model_dir.join("model.gguf"),
            include_bytes!("../fixtures/model.bin"),
        )
        .unwrap();
        let key = root.join("key");
        std::fs::write(&key, "x".repeat(32)).unwrap();
        let provider_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_address = provider_listener.local_addr().unwrap();
        let provider_server = tokio::spawn(async move {
            for (path, body) in [
                ("/health", r#"{"status":"ok"}"#),
                ("/v1/models", r#"{"data":[{"id":"fixture"}]}"#),
            ] {
                let (mut stream, _) = provider_listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 4096);
                    header.push(stream.read_u8().await.unwrap());
                }
                assert!(
                    String::from_utf8(header)
                        .unwrap()
                        .starts_with(&format!("GET {path} HTTP/1.1\r\n"))
                );
                stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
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
                .map(|(name, p)| (name.clone(), p.default))
                .collect(),
        };
        let plan = ApprovedPlan {
            model,
            runtime,
            profile,
        };
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut config = PodmanLaunchConfig {
            installation_id: "fixture".into(),
            model_directory: model_dir,
            credential_file: key.clone(),
            artifact_owner_uid: nix::unistd::geteuid().as_raw(),
            selinux_shared_relabel: false,
            gpu: PodmanGpu::Cdi {
                name: "amd.com/gpu=0".into(),
            },
            api_mode: PodmanApiMode::Rootless,
            network: PodmanNetwork::Pasta,
            private_network: None,
            gateway_port: provider_address.port(),
        };
        let default_spec = super::request_spec(&policy, &plan, &config).unwrap();
        assert!(
            !default_spec["mounts"][0]["options"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("z"))
        );
        config.selinux_shared_relabel = true;
        let relabeled_spec = super::request_spec(&policy, &plan, &config).unwrap();
        for mount in relabeled_spec["mounts"].as_array().unwrap() {
            assert!(
                mount["options"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("z"))
            );
        }
        config.selinux_shared_relabel = false;
        let mut strata = plan.clone();
        strata.model.format = Format::StrataPack;
        strata.runtime.adapter = Adapter::StrataHipV1;
        strata.runtime.formats = vec![Format::StrataPack];
        strata.runtime.parameters.insert(
            "parallel".into(),
            crate::domain::Parameter {
                label: "parallel".into(),
                min: 1,
                max: 1,
                default: 1,
            },
        );
        strata.profile.settings.insert("parallel".into(), 1);
        let strata_policy = ApprovalPolicy::new(vec![strata.clone()]).unwrap();
        let strata_spec = super::request_spec(&strata_policy, &strata, &config).unwrap();
        let args = strata_spec["command"].as_array().unwrap();
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "-c");
        assert_eq!(args[1], super::STRATA_LAUNCHER);
        let config_json: serde_json::Value =
            serde_json::from_str(args[2].as_str().unwrap()).unwrap();
        assert_eq!(config_json["model_name"], "fixture");
        assert_eq!(config_json["args"][1], "/models/pack");
        assert_eq!(strata_spec["mounts"].as_array().unwrap().len(), 2);
        let mut changed = strata.clone();
        changed.profile.alias = "unapproved".into();
        assert!(super::request_spec(&strata_policy, &changed, &config).is_err());
        config.network = PodmanNetwork::Bridge;
        config.gateway_port = 8080;
        config.private_network = Some(PrivateNetwork {
            name: "strix-internal".into(),
            id: "a".repeat(64),
            provider_ip: "10.89.1.42".parse().unwrap(),
        });
        let spec = super::request_spec(&policy, &plan, &config).unwrap();
        assert_eq!(
            spec["networks"]["strix-internal"]["static_ips"][0],
            "10.89.1.42"
        );
        assert_eq!(
            spec["networks"]["strix-internal"]["static_mac"],
            "02:53:0a:59:01:2a"
        );
        assert!(spec.get("portmappings").is_none());
        let container = CreatedContainer {
            id: "b".repeat(64),
            socket: "/tmp/api.sock".into(),
            installation_id: "fixture".into(),
            gateway_port: 8080,
            private_network: config.private_network.clone().map(Box::new),
            plan_digest: [0; 32],
            requested_spec: spec.clone(),
        };
        let digest = plan.runtime.image.split_once('@').unwrap().1;
        let mounts: Vec<_> = spec["mounts"].as_array().unwrap().iter().map(|item| serde_json::json!({"Type":"bind","Source":item["source"],"Destination":item["destination"],"RW":false})).collect();
        let mut inspected = serde_json::json!({"Id":"b".repeat(64),"ImageDigest":digest,"State":{"Running":true,"Status":"running"},"Config":{"Entrypoint":spec["entrypoint"],"Cmd":spec["command"],"Labels":spec["labels"]},"Mounts":mounts,"HostConfig":{"Privileged":false,"ReadonlyRootfs":true,"NetworkMode":"bridge","SecurityOpt":["no-new-privileges"],"CapAdd":[],"PortBindings":{}},"NetworkSettings":{"Networks":{"strix-internal":{"NetworkID":"a".repeat(64),"IPAddress":"10.89.1.42","MacAddress":"02:53:0a:59:01:2a"}}}});
        assert_eq!(check_inspection(&inspected, &container), Ok(()));
        inspected["NetworkSettings"]["Networks"]["strix-internal"]["IPAddress"] =
            serde_json::json!("10.89.1.43");
        assert_eq!(
            check_inspection(&inspected, &container),
            Err("podman_container_changed")
        );
        config.network = PodmanNetwork::Pasta;
        assert!(super::request_spec(&policy, &plan, &config).is_err());
        config.private_network = None;
        config.gateway_port = provider_address.port();
        let socket = root.join("podman.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let mut requested: Option<serde_json::Value> = None;
            for request_number in 0..10 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                if request_number == 0 {
                    assert!(
                        header.starts_with("POST /v4.0.0/libpod/containers/create HTTP/1.1\r\n")
                    );
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let spec: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(spec["name"], "strix-fixture");
                    assert_eq!(spec["no_new_privileges"], true);
                    assert_eq!(spec["cap_drop"][0], "ALL");
                    assert_eq!(spec["mounts"][0]["destination"], "/models");
                    assert_eq!(spec["gpus"][0], "amd.com/gpu=0");
                    assert_eq!(spec["netns"]["nsmode"], "pasta");
                    assert_eq!(spec["portmappings"][0]["host_ip"], "127.0.0.1");
                    assert_eq!(
                        spec["portmappings"][0]["host_port"],
                        provider_address.port()
                    );
                    requested = Some(spec);
                    let body = format!("{{\"Id\":\"{}\"}}", "a".repeat(64));
                    stream
                        .write_all(
                            format!(
                                "HTTP/1.1 201 Created\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if request_number == 1 {
                    assert!(header.starts_with(&format!(
                        "POST /v4.0.0/libpod/containers/{}/start HTTP/1.1\r\n",
                        "a".repeat(64)
                    )));
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                        .await
                        .unwrap();
                } else if (2..=4).contains(&request_number) {
                    assert!(header.starts_with(&format!(
                        "GET /v4.0.0/libpod/containers/{}/json HTTP/1.1\r\n",
                        "a".repeat(64)
                    )));
                    let spec = requested.as_ref().unwrap();
                    let mounts: Vec<_> = spec["mounts"].as_array().unwrap().iter().map(|entry| serde_json::json!({"Type":"bind","Source":entry["source"],"Destination":entry["destination"],"RW":false})).collect();
                    let digest = spec["image"].as_str().unwrap().split_once('@').unwrap().1;
                    let body = serde_json::json!({"Id":"a".repeat(64),"ImageDigest":digest,"State":{"Status":"running","Running":true},"Config":{"Entrypoint":spec["entrypoint"],"Cmd":spec["command"],"Labels":{"io.strix-manager.installation":"fixture"}},"Mounts":mounts,"HostConfig":{"Privileged":false,"ReadonlyRootfs":true,"NetworkMode":"pasta","SecurityOpt":["no-new-privileges"],"CapAdd":[],"PortBindings":{"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":provider_address.port().to_string()}]}}}).to_string();
                    stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if request_number == 5 || request_number == 9 {
                    assert!(
                        header.starts_with(
                            "GET /v4.0.0/libpod/containers/json?all=true HTTP/1.1\r\n"
                        )
                    );
                    let body = if request_number == 5 {
                        serde_json::json!([{"Id":"a".repeat(64),"Names":["strix-fixture"],"Image":"fixture","State":"running"}]).to_string()
                    } else {
                        "[]".into()
                    };
                    stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if request_number == 6 {
                    assert!(header.starts_with(&format!(
                        "POST /v4.0.0/libpod/containers/{}/stop?t=10 HTTP/1.1\r\n",
                        "a".repeat(64)
                    )));
                    stream
                        .write_all(b"HTTP/1.1 304 Not Modified\r\n\r\n")
                        .await
                        .unwrap();
                } else {
                    assert!(header.starts_with(&format!(
                        "DELETE /v4.0.0/libpod/containers/{} HTTP/1.1\r\n",
                        "a".repeat(64)
                    )));
                    let body = if request_number == 7 {
                        format!(
                            "[{{\"Id\":\"{}\",\"Err\":\"still running\"}}]",
                            "a".repeat(64)
                        )
                    } else {
                        format!("[{{\"Id\":\"{}\"}}]", "a".repeat(64))
                    };
                    stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                }
            }
        });
        let client = PodmanClient::new(socket.clone()).unwrap();
        let mut unauthorized = plan.clone();
        unauthorized.profile.alias = "changed".into();
        assert!(matches!(
            client
                .create_approved(&policy, &unauthorized, &config)
                .await,
            Err("unapproved_plan")
        ));
        let container = client
            .create_approved(&policy, &plan, &config)
            .await
            .unwrap();
        let other_client = PodmanClient::new(root.join("other.sock")).unwrap();
        assert_eq!(
            other_client.stop_created(&container).await,
            Err("podman_invalid_container_capability")
        );
        client.start_created(&container).await.unwrap();
        let probe = crate::provider::ProviderProbe::new(
            provider_address,
            key,
            crate::provider::ProviderNetwork::HostLoopback,
        )
        .unwrap();
        assert_eq!(
            client
                .verify_running_identity(&container, &policy, &plan, &probe)
                .await,
            Ok(())
        );
        provider_server.await.unwrap();
        use std::os::unix::fs::PermissionsExt;
        let journal = root.join("journal");
        std::fs::create_dir(&journal).unwrap();
        std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(client.save_ownership(&container, &journal), Ok(()));
        assert_eq!(
            client.save_ownership(&container, &journal),
            Err("podman_journal_exists")
        );
        let restarted = PodmanClient::new(socket).unwrap();
        config.gateway_port = if config.gateway_port == 8080 {
            8081
        } else {
            8080
        };
        assert!(matches!(
            restarted
                .recover_ownership(&journal, &policy, &plan, &config)
                .await,
            Err("podman_journal_mismatch")
        ));
        config.gateway_port = provider_address.port();
        let recovered = restarted
            .recover_ownership(&journal, &policy, &plan, &config)
            .await
            .unwrap();
        assert_eq!(
            restarted.retire_ownership(&recovered, &journal).await,
            Err("podman_container_still_exists")
        );
        restarted.stop_created(&recovered).await.unwrap();
        assert_eq!(
            client.remove_created(&container).await,
            Err("podman_remove_failed")
        );
        client.remove_created(&container).await.unwrap();
        std::fs::write(journal.join(super::INTENT_NAME), b"pending").unwrap();
        assert_eq!(
            restarted.retire_ownership(&recovered, &journal).await,
            Err("podman_pending_unresolved")
        );
        std::fs::remove_file(journal.join(super::INTENT_NAME)).unwrap();
        assert_eq!(
            restarted.retire_ownership(&recovered, &journal).await,
            Ok(())
        );
        assert!(!journal.join("podman-ownership.json").exists());
        server.await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn reconciliation_never_adopts_unrecorded_containers() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("strix-reconcile-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = root.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            for count in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let item = serde_json::json!({"Id":"a".repeat(64),"Names":["strix-fixture"],"Image":"fixture","State":"running","Labels":{"io.strix-manager.installation":"fixture"}});
                let body = serde_json::Value::Array(vec![item; count]).to_string();
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let client = PodmanClient::new(socket).unwrap();
        let policy = crate::orchestration::ApprovalPolicy::new(vec![]).unwrap();
        let config =
            |_: &crate::orchestration::ApprovedPlan| -> Result<PodmanLaunchConfig, &'static str> {
                panic!("no plan should be selected")
            };
        assert!(matches!(
            client.reconcile(&root, &policy, "fixture", config).await,
            Ok(super::ReconciledContainer::Inactive)
        ));
        assert!(matches!(
            client.reconcile(&root, &policy, "fixture", config).await,
            Err("podman_unrecorded_workload")
        ));
        assert!(matches!(
            client.reconcile(&root, &policy, "fixture", config).await,
            Err("multiple_managed_workloads")
        ));
        server.await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lost_create_response_recovers_only_the_matching_recorded_container() {
        use crate::{
            domain::{Adapter, Format, Profile},
            engine::Catalog,
            orchestration::{ApprovalPolicy, ApprovedPlan},
        };
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("strix-podman-pending-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let model_dir = root.join("models");
        let journal = root.join("journal");
        std::fs::create_dir(&model_dir).unwrap();
        std::fs::create_dir(&journal).unwrap();
        std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            model_dir.join("model.gguf"),
            include_bytes!("../fixtures/model.bin"),
        )
        .unwrap();
        let key = root.join("key");
        std::fs::write(&key, "x".repeat(32)).unwrap();
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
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
            model,
            runtime,
            profile,
        };
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let config = PodmanLaunchConfig {
            installation_id: "fixture".into(),
            model_directory: model_dir,
            credential_file: key,
            artifact_owner_uid: nix::unistd::geteuid().as_raw(),
            selinux_shared_relabel: false,
            gpu: PodmanGpu::Cdi {
                name: "amd.com/gpu=0".into(),
            },
            api_mode: PodmanApiMode::Rootless,
            network: PodmanNetwork::Pasta,
            private_network: None,
            gateway_port: 8080,
        };
        let socket = root.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let mut request_spec: Option<serde_json::Value> = None;
            for request_number in 0..8 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 8192);
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                if request_number == 0 {
                    assert!(
                        header.starts_with("POST /v4.0.0/libpod/containers/create HTTP/1.1\r\n")
                    );
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    request_spec = Some(serde_json::from_slice(&body).unwrap());
                    continue; // Podman may have accepted the create before the connection was lost.
                }
                let spec = request_spec.as_ref().unwrap();
                let operation = spec["labels"]["io.strix-manager.operation"]
                    .as_str()
                    .unwrap();
                let body = if matches!(request_number, 1 | 2 | 5 | 6) {
                    assert!(
                        header.starts_with(
                            "GET /v4.0.0/libpod/containers/json?all=true HTTP/1.1\r\n"
                        )
                    );
                    if request_number == 1 {
                        "[]".into()
                    } else {
                        serde_json::json!([{"Id":"a".repeat(64),"Names":["strix-fixture"],"Image":"fixture","State":"created","Labels":{"io.strix-manager.installation":"fixture","io.strix-manager.operation":operation}}]).to_string()
                    }
                } else {
                    assert!(header.starts_with(&format!(
                        "GET /v4.0.0/libpod/containers/{}/json HTTP/1.1\r\n",
                        "a".repeat(64)
                    )));
                    let mounts:Vec<_> = spec["mounts"].as_array().unwrap().iter().map(|entry| serde_json::json!({"Type":"bind","Source":entry["source"],"Destination":entry["destination"],"RW":false})).collect();
                    let digest = spec["image"].as_str().unwrap().split_once('@').unwrap().1;
                    serde_json::json!({"Id":"a".repeat(64),"ImageDigest":digest,"State":{"Status":"created","Running":false},"Config":{"Entrypoint":spec["entrypoint"],"Cmd":spec["command"],"Labels":spec["labels"]},"Mounts":mounts,"HostConfig":{"Privileged":false,"ReadonlyRootfs":true,"NetworkMode":"pasta","SecurityOpt":["no-new-privileges"],"CapAdd":[],"PortBindings":{"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":"8080"}]}}}).to_string()
                };
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let client = PodmanClient::new(socket.clone()).unwrap();
        assert!(matches!(
            client
                .create_recorded(&journal, &policy, &plan, &config)
                .await,
            Err("podman_protocol_error")
        ));
        assert!(journal.join("podman-intent.json").is_file());
        assert!(matches!(
            client
                .recover_pending(&journal, &policy, &plan, &config)
                .await,
            Err("podman_pending_unresolved")
        ));
        let recovered = client
            .recover_pending(&journal, &policy, &plan, &config)
            .await
            .unwrap();
        assert_eq!(recovered.id, "a".repeat(64));
        assert!(!journal.join("podman-intent.json").exists());
        let restarted = PodmanClient::new(socket).unwrap();
        assert_eq!(
            restarted
                .recover_ownership(&journal, &policy, &plan, &config)
                .await
                .unwrap()
                .id,
            recovered.id
        );
        match restarted
            .reconcile(&journal, &policy, "fixture", |_| Ok(config.clone()))
            .await
            .unwrap()
        {
            super::ReconciledContainer::Owned {
                plan: found,
                container,
                state,
            } => {
                assert_eq!(*found, plan);
                assert_eq!(container.id, recovered.id);
                assert_eq!(state, super::CreatedState::Created);
            }
            super::ReconciledContainer::Inactive => panic!("recorded container was lost"),
        }
        server.await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
