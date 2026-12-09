//! Experimental direct Podman implementation of the job-engine boundary.
//! All paths, devices, images and plans come from administrator configuration.
use crate::{
    artifacts,
    domain::{Model, Source},
    engine::{BackendFuture, Orchestrator, SwitchProfiles, SwitchRecovery, SwitchWorkload},
    gateway::ControlClient,
    host::Command,
    now,
    orchestration::{ApprovalPolicy, ApprovedPlan},
    podman::{
        self, CreatedContainer, CreatedState, PodmanApiMode, PodmanClient, PodmanGpu,
        PodmanLaunchConfig, PodmanNetwork, PrivateNetwork, ReconciledContainer,
    },
    provider::{ProviderNetwork, ProviderProbe},
    telemetry::{BenchmarkReading, Sample},
};
use serde::Deserialize;
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex;

/// This file is trusted operator configuration, not a browser API payload.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub socket: PathBuf,
    pub installation_id: String,
    pub artifact_store: PathBuf,
    pub offline_source: PathBuf,
    /// Administrator-provided PEM trust bundle for public Hub downloads.
    #[serde(default)]
    pub hub_ca_bundle: Option<PathBuf>,
    /// Permit an authenticated operator to add public GGUF models.
    #[serde(default)]
    pub operator_hub_gguf: bool,
    pub journal: PathBuf,
    pub serving_credential: PathBuf,
    pub gateway_credential: PathBuf,
    pub gateway_control: SocketAddr,
    pub provider: SocketAddr,
    pub artifact_owner_uid: u32,
    #[serde(default)]
    pub selinux_shared_relabel: bool,
    pub memory_reserve_bytes: u64,
    pub runtime_overhead_bytes: u64,
    pub gpu: PodmanGpu,
    pub api_mode: PodmanApiMode,
    pub network: PodmanNetwork,
    #[serde(default)]
    pub private_network: Option<PrivateNetwork>,
    pub plans: Vec<ApprovedPlan>,
}

struct Owned {
    plan: ApprovedPlan,
    container: CreatedContainer,
}

fn memory_available(contents: &str) -> Option<u64> {
    meminfo_bytes(contents, "MemAvailable:")
}

fn meminfo_bytes(contents: &str, field: &str) -> Option<u64> {
    let mut values = contents.lines().filter_map(|line| line.strip_prefix(field));
    let mut fields = values.next()?.split_whitespace();
    if values.next().is_some() {
        return None;
    }
    let kib = fields.next()?.parse::<u64>().ok()?;
    if fields.next() != Some("kB") || fields.next().is_some() {
        return None;
    }
    kib.checked_mul(1024)
}

fn memory_pressure(contents: &str) -> Option<f64> {
    let mut lines = contents
        .lines()
        .filter_map(|line| line.strip_prefix("some "));
    let mut fields = lines
        .next()?
        .split_whitespace()
        .filter_map(|field| field.strip_prefix("avg10="));
    let value = fields.next()?.parse::<f64>().ok()?;
    if lines.next().is_some() || fields.next().is_some() || !(0.0..=100.0).contains(&value) {
        return None;
    }
    Some(value)
}

fn operator_plan(
    model: Model,
    runtime: &crate::domain::Runtime,
) -> Result<ApprovedPlan, &'static str> {
    use crate::domain::{Adapter, FileRole, Format, Profile};
    use sha2::{Digest, Sha256};
    if !model.valid()
        || model.format != Format::Gguf
        || !matches!(model.source, Source::HuggingFace { .. })
        || model
            .files
            .iter()
            .any(|file| file.role != FileRole::Weights)
        || !crate::hub::complete_gguf_paths(
            &model
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
        )
        || !matches!(&model.source, Source::HuggingFace { first, .. } if first == &model.files[0].path)
        || !matches!(
            runtime.adapter,
            Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1
        )
    {
        return Err("invalid_hub_model");
    }
    let mut digest = Sha256::new();
    digest.update(model.reference.key().as_bytes());
    let id = format!("hf-{}", &hex::encode(digest.finalize())[..24]);
    let profile = Profile {
        schema: 1,
        id: id.clone(),
        alias: id,
        model: model.reference.clone(),
        runtime: runtime.reference.clone(),
        settings: runtime
            .parameters
            .iter()
            .map(|(key, value)| (key.clone(), value.default))
            .collect(),
    };
    crate::domain::preview(&model, runtime, &profile, true)?;
    Ok(ApprovedPlan {
        model,
        runtime: runtime.clone(),
        profile,
    })
}

fn read_operator_plans(path: &std::path::Path) -> Result<Vec<ApprovedPlan>, &'static str> {
    use std::{
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("invalid_operator_plans"),
    };
    let metadata = file.metadata().map_err(|_| "invalid_operator_plans")?;
    if !metadata.is_file()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
        || metadata.len() > 4 * 1024 * 1024
    {
        return Err("invalid_operator_plans");
    }
    let mut data = Vec::new();
    file.take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|_| "invalid_operator_plans")?;
    serde_json::from_slice(&data).map_err(|_| "invalid_operator_plans")
}

fn write_operator_plans(
    directory: &std::path::Path,
    plans: &[ApprovedPlan],
) -> Result<(), &'static str> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let data = serde_json::to_vec(plans).map_err(|_| "operator_plans_write_failed")?;
    if data.len() > 4 * 1024 * 1024 {
        return Err("operator_plans_write_failed");
    }
    let temporary = directory.join(format!(
        ".operator-plans-{}",
        crate::random().map_err(|_| "operator_plans_write_failed")?
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|_| "operator_plans_write_failed")?;
        file.write_all(&data)
            .and_then(|_| file.sync_all())
            .map_err(|_| "operator_plans_write_failed")?;
        std::fs::rename(&temporary, directory.join("operator-plans.json"))
            .map_err(|_| "operator_plans_write_failed")?;
        std::fs::File::open(directory)
            .and_then(|file| file.sync_all())
            .map_err(|_| "operator_plans_write_failed")
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

pub struct PodmanBackend {
    config: Config,
    policy: RwLock<ApprovalPolicy>,
    client: PodmanClient,
    gateway: ControlClient,
    probe: ProviderProbe,
    operation: Arc<Mutex<()>>,
    current: Mutex<Option<Owned>>,
    #[cfg(test)]
    meminfo_fixture: Option<PathBuf>,
    _journal_lock: nix::fcntl::Flock<std::fs::File>,
}

// An approved memory_gib is an operator-provided total workload estimate, not
// a measured limit. Keep the on-disk artifact total as a conservative floor.
fn estimated_workload_memory(
    preview: &crate::domain::Preview,
    plan: &ApprovedPlan,
) -> Result<u64, &'static str> {
    let budget = plan
        .profile
        .settings
        .get("memory_gib")
        .map(|value| {
            u64::try_from(*value)
                .ok()
                .filter(|value| *value > 0)
                .and_then(|value| value.checked_mul(1024 * 1024 * 1024))
                .ok_or("memory_estimate_unavailable")
        })
        .transpose()?;
    let calculated = preview
        .kv_bytes
        .map(|kv| {
            preview
                .artifact_bytes
                .checked_add(kv)
                .ok_or("memory_estimate_unavailable")
        })
        .transpose()?;
    match (calculated, budget) {
        (Some(calculated), Some(budget)) => Ok(calculated.max(budget)),
        (Some(calculated), None) => Ok(calculated),
        (None, Some(budget)) => Ok(preview.artifact_bytes.max(budget)),
        (None, None) => Err("memory_estimate_unavailable"),
    }
}

impl PodmanBackend {
    fn policy_snapshot(&self) -> Result<ApprovalPolicy, &'static str> {
        self.policy
            .read()
            .map(|policy| policy.clone())
            .map_err(|_| "operator_plans_unavailable")
    }

    async fn hub_client(&self) -> Result<crate::hub::HubClient, &'static str> {
        use tokio::io::AsyncReadExt;
        if !self.config.operator_hub_gguf {
            return Err("hub_discovery_unavailable");
        }
        let path = self
            .config
            .hub_ca_bundle
            .as_ref()
            .ok_or("hub_ca_not_configured")?;
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|_| "invalid_hub_ca")?;
        let mut pem = Vec::new();
        file.take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut pem)
            .await
            .map_err(|_| "invalid_hub_ca")?;
        crate::hub::HubClient::new(&pem)
    }
    pub fn new(config: Config) -> Result<Self, &'static str> {
        if !crate::domain::id(&config.installation_id)
            || !config.artifact_store.is_absolute()
            || !config.offline_source.is_absolute()
            || !config.journal.is_absolute()
            || !config.serving_credential.is_absolute()
            || config
                .hub_ca_bundle
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
            || config.plans.is_empty()
            || config.memory_reserve_bytes < 2 * 1024 * 1024 * 1024
        {
            return Err("invalid_podman_configuration");
        }
        let mut plans = config.plans.clone();
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let journal =
            std::fs::symlink_metadata(&config.journal).map_err(|_| "invalid_podman_journal")?;
        if !journal.is_dir()
            || journal.uid() != nix::unistd::geteuid().as_raw()
            || journal.mode() & 0o777 != 0o700
            || config.journal.canonicalize().ok().as_deref() != Some(config.journal.as_path())
        {
            return Err("invalid_podman_journal");
        }
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(config.journal.join("backend.lock"))
            .map_err(|_| "invalid_podman_journal")?;
        let lock_metadata = lock.metadata().map_err(|_| "invalid_podman_journal")?;
        if !lock_metadata.is_file()
            || lock_metadata.uid() != nix::unistd::geteuid().as_raw()
            || lock_metadata.mode() & 0o777 != 0o600
            || lock_metadata.nlink() != 1
        {
            return Err("invalid_podman_journal");
        }
        let lock = nix::fcntl::Flock::lock(lock, nix::fcntl::FlockArg::LockExclusiveNonblock)
            .map_err(|_| "podman_backend_already_running")?;
        if config.operator_hub_gguf {
            let runtime = config
                .plans
                .iter()
                .map(|plan| &plan.runtime)
                .find(|runtime| {
                    matches!(
                        runtime.adapter,
                        crate::domain::Adapter::AiBoxGgufV1
                            | crate::domain::Adapter::LlamaCppLocalV1
                    )
                })
                .ok_or("invalid_podman_configuration")?;
            for plan in read_operator_plans(&config.journal.join("operator-plans.json"))? {
                if plan != operator_plan(plan.model.clone(), runtime)? {
                    return Err("invalid_operator_plans");
                }
                plans.push(plan);
            }
        }
        let policy = ApprovalPolicy::new(plans)?;
        let client = PodmanClient::new(config.socket.clone())?;
        let gateway =
            ControlClient::new(config.gateway_control, config.gateway_credential.clone())?;
        if config.private_network.as_ref().is_some_and(|network| {
            config.provider.ip() != std::net::IpAddr::V4(network.provider_ip)
                || config.provider.port() != 8080
                || !matches!(config.network, PodmanNetwork::Bridge)
        }) {
            return Err("invalid_podman_configuration");
        }
        let probe = ProviderProbe::new(
            config.provider,
            config.serving_credential.clone(),
            if config.private_network.is_some() {
                ProviderNetwork::TrustedClusterNetwork
            } else {
                ProviderNetwork::HostLoopback
            },
        )?;
        Ok(Self {
            config,
            policy: RwLock::new(policy),
            client,
            gateway,
            probe,
            operation: Arc::new(Mutex::new(())),
            current: Mutex::new(None),
            #[cfg(test)]
            meminfo_fixture: None,
            _journal_lock: lock,
        })
    }

    fn launch(&self, plan: &ApprovedPlan) -> PodmanLaunchConfig {
        PodmanLaunchConfig {
            installation_id: self.config.installation_id.clone(),
            model_directory: self.model_directory(&plan.model),
            credential_file: self.config.serving_credential.clone(),
            artifact_owner_uid: self.config.artifact_owner_uid,
            selinux_shared_relabel: self.config.selinux_shared_relabel,
            gpu: self.config.gpu.clone(),
            api_mode: self.config.api_mode,
            network: self.config.network,
            private_network: self.config.private_network.clone(),
            gateway_port: self.config.provider.port(),
        }
    }

    fn model_directory(&self, model: &Model) -> PathBuf {
        self.config
            .artifact_store
            .join("models")
            .join(&model.reference.id)
            .join(&model.reference.revision)
    }

    async fn discover(&self, current: &mut Option<Owned>) -> Result<(), &'static str> {
        if current.is_none() {
            match self
                .client
                .reconcile(
                    &self.config.journal,
                    &self.policy_snapshot()?,
                    &self.config.installation_id,
                    |plan| Ok(self.launch(plan)),
                )
                .await?
            {
                ReconciledContainer::Inactive => {}
                ReconciledContainer::Owned {
                    plan, container, ..
                } => {
                    *current = Some(Owned {
                        plan: *plan,
                        container,
                    })
                }
            }
        }
        let inventory = self.client.inventory().await?;
        let candidate = podman::managed_candidate(&inventory, &self.config.installation_id)?;
        match (current.as_ref(), candidate) {
            (None, None) => Ok(()),
            (Some(owned), Some(candidate)) if candidate.id == owned.container.id() => Ok(()),
            (Some(owned), None) => {
                self.client
                    .retire_ownership(&owned.container, &self.config.journal)
                    .await?;
                *current = None;
                Ok(())
            }
            _ => Err("podman_external_change"),
        }
    }

    fn required_memory(&self, plan: &ApprovedPlan) -> Result<u64, &'static str> {
        let preview = crate::domain::preview(&plan.model, &plan.runtime, &plan.profile, true)?;
        estimated_workload_memory(&preview, plan)?
            .checked_add(self.config.runtime_overhead_bytes)
            .and_then(|bytes| bytes.checked_add(self.config.memory_reserve_bytes))
            .ok_or("memory_estimate_unavailable")
    }

    fn read_meminfo(&self) -> Result<String, &'static str> {
        #[cfg(test)]
        if let Some(path) = &self.meminfo_fixture {
            return std::fs::read_to_string(path).map_err(|_| "memory_info_unavailable");
        }
        std::fs::read_to_string("/proc/meminfo").map_err(|_| "memory_info_unavailable")
    }

    fn check_memory_capacity(&self, plan: &ApprovedPlan) -> Result<(), &'static str> {
        let required = self.required_memory(plan)?;
        // Halo's CPU and GPU draw from one pool. MemTotal is the kernel's
        // usable RAM ceiling and does not change as the active model allocates it.
        let total = meminfo_bytes(&self.read_meminfo()?, "MemTotal:")
            .filter(|total| *total > 0)
            .ok_or("memory_info_unavailable")?;
        if total < required {
            return Err("insufficient_memory_capacity");
        }
        Ok(())
    }

    fn check_memory_headroom(&self, plan: &ApprovedPlan) -> Result<(), &'static str> {
        let required = self.required_memory(plan)?;
        let contents = self.read_meminfo()?;
        let available = memory_available(&contents).ok_or("memory_info_unavailable")?;
        if available < required {
            return Err("insufficient_memory_headroom");
        }
        Ok(())
    }

    async fn sample(&self) -> Result<Sample, &'static str> {
        let mut current = self.current.lock().await;
        self.discover(&mut current).await?;
        let Some(owned) = current.as_ref() else {
            self.gateway.suspend().await?;
            return Ok(Sample {
                timestamp: now(),
                observed: true,
                backend_status: "inactive".into(),
                ..Sample::default()
            });
        };
        let state = self.client.state_created(&owned.container).await?;
        if state != CreatedState::Running {
            self.gateway.suspend().await?;
            return Ok(Sample {
                timestamp: now(),
                observed: true,
                active_profile: Some(owned.plan.profile.id.clone()),
                backend_status: if state == CreatedState::Created {
                    "loading"
                } else {
                    "failed"
                }
                .into(),
                ..Sample::default()
            });
        }
        if self
            .client
            .verify_running_identity(
                &owned.container,
                &self.policy_snapshot()?,
                &owned.plan,
                &self.probe,
            )
            .await
            .is_err()
        {
            self.gateway.suspend().await?;
            return Ok(Sample {
                timestamp: now(),
                observed: true,
                active_profile: Some(owned.plan.profile.id.clone()),
                backend_status: "loading".into(),
                ..Sample::default()
            });
        }
        self.gateway.resume().await?;
        let metrics = self
            .probe
            .metrics(&self.policy_snapshot()?, &owned.plan)
            .await
            .ok();
        Ok(Sample {
            timestamp: now(),
            observed: true,
            active_profile: Some(owned.plan.profile.id.clone()),
            backend_status: "ready".into(),
            gateway_available: Some(true),
            active_requests: metrics.as_ref().and_then(|m| m.active_requests),
            queued_requests: metrics.as_ref().and_then(|m| m.queued_requests),
            prompt_counter: metrics.as_ref().and_then(|m| m.prompt_counter),
            decode_counter: metrics.as_ref().and_then(|m| m.decode_counter),
            ..Sample::default()
        })
    }

    #[cfg(test)]
    async fn execute(&self, command: Command) -> Result<(), &'static str> {
        self.execute_command(command, true).await
    }

    async fn execute_command(
        &self,
        command: Command,
        admit_on_load: bool,
    ) -> Result<(), &'static str> {
        let _operation = self.operation.lock().await;
        let mut current = self.current.lock().await;
        self.discover(&mut current).await?;
        match command {
            Command::Preflight {
                profile,
                model,
                runtime,
            } => {
                let plan = ApprovedPlan {
                    profile,
                    model: *model,
                    runtime: *runtime,
                };
                let policy = self.policy_snapshot()?;
                policy.authorize(&plan)?;
                self.check_memory_capacity(&plan)?;
                self.client
                    .preflight(&policy, &plan, &self.launch(&plan))
                    .await
            }
            Command::Load {
                profile,
                model,
                runtime,
            } => {
                let plan = ApprovedPlan {
                    profile,
                    model: *model,
                    runtime: *runtime,
                };
                self.policy_snapshot()?.authorize(&plan)?;
                if current.is_some() {
                    return Err("podman_workload_exists");
                }
                self.gateway.drain().await?;
                self.check_memory_headroom(&plan)?;
                let container = self
                    .client
                    .create_recorded(
                        &self.config.journal,
                        &self.policy_snapshot()?,
                        &plan,
                        &self.launch(&plan),
                    )
                    .await?;
                *current = Some(Owned { plan, container });
                let owned = current.as_ref().ok_or("podman_workload_missing")?;
                if let Err(error) = self.client.start_created(&owned.container).await {
                    // A failed or lost response can still mean Podman started
                    // the container. Report success only if its identity is
                    // already verified; otherwise preserve the original error.
                    if self
                        .client
                        .verify_running_identity(
                            &owned.container,
                            &self.policy_snapshot()?,
                            &owned.plan,
                            &self.probe,
                        )
                        .await
                        .is_ok()
                    {
                        return if admit_on_load {
                            self.gateway.resume().await
                        } else {
                            Ok(())
                        };
                    }
                    return Err(error);
                }
                for _ in 0..90 {
                    let readiness = self
                        .client
                        .verify_running_identity(
                            &owned.container,
                            &self.policy_snapshot()?,
                            &owned.plan,
                            &self.probe,
                        )
                        .await;
                    #[cfg(test)]
                    if std::env::var_os("STRIX_REAL_MODEL").is_some()
                        && let Err(error) = &readiness
                    {
                        eprintln!("hardware fixture readiness: {error}");
                    }
                    if readiness.is_ok() {
                        return if admit_on_load {
                            self.gateway.resume().await
                        } else {
                            Ok(())
                        };
                    }
                    if matches!(readiness, Err("podman_not_running"))
                        && self.client.state_created(&owned.container).await?
                            == CreatedState::Stopped
                    {
                        return Err("podman_workload_failed");
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err("readiness_identity_failed")
            }
            Command::Unload { profile } => {
                let owned = current.as_ref().ok_or("podman_workload_missing")?;
                if owned.plan.profile.id != profile {
                    return Err("podman_external_change");
                }
                self.gateway.drain().await?;
                if self.client.state_created(&owned.container).await? == CreatedState::Running {
                    self.client.stop_created(&owned.container).await?;
                    if self.client.state_created(&owned.container).await? != CreatedState::Stopped {
                        return Err("podman_workload_not_stopped");
                    }
                }
                self.client.remove_created(&owned.container).await?;
                self.client
                    .retire_ownership(&owned.container, &self.config.journal)
                    .await?;
                *current = None;
                Ok(())
            }
            _ => Err("unsupported_podman_operation"),
        }
    }
}

impl SwitchRecovery for PodmanBackend {
    fn switch_identity(&self) -> String {
        format!(
            "podman:{:?}:{:?}:{}",
            self.config.socket, self.config.journal, self.config.installation_id
        )
    }

    fn suspend_admission(&self) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(self.gateway.suspend())
    }

    fn inspect_switch<'a>(
        &'a self,
        profiles: Option<SwitchProfiles<'a>>,
        admit: Option<&'a str>,
    ) -> BackendFuture<'a, Result<SwitchWorkload, &'static str>> {
        Box::pin(async move {
            let mut current = self.current.lock().await;
            self.discover(&mut current).await?;
            let Some(owned) = current.as_ref() else {
                return if admit.is_none() {
                    Ok(SwitchWorkload::Inactive)
                } else {
                    Err("switch_identity_not_verified")
                };
            };
            let profile = &owned.plan.profile.id;
            if profiles.is_some_and(|allowed| !allowed.includes(profile)) {
                return Err("switch_unexpected_owned_profile");
            }
            let state = self.client.state_created(&owned.container).await?;
            let workload = if state != CreatedState::Running {
                SwitchWorkload::Unready(profile.clone())
            } else {
                match self
                    .client
                    .verify_running_identity(
                        &owned.container,
                        &self.policy_snapshot()?,
                        &owned.plan,
                        &self.probe,
                    )
                    .await
                {
                    Ok(()) => SwitchWorkload::Ready(profile.clone()),
                    Err("provider_identity_mismatch") => SwitchWorkload::Unready(profile.clone()),
                    Err(_) => SwitchWorkload::Starting(profile.clone()),
                }
            };
            if let Some(expected) = admit {
                if !matches!(&workload, SwitchWorkload::Ready(active) if active == expected) {
                    return Err("switch_identity_not_verified");
                }
                self.gateway.resume().await?;
            }
            Ok(workload)
        })
    }

    fn load_for_switch(
        &self,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            tokio::time::timeout(timeout, self.execute_command(command, false))
                .await
                .map_err(|_| "podman_operation_deadline")?
        })
    }
}

impl Orchestrator for PodmanBackend {
    fn simulated(&self) -> bool {
        false
    }

    fn switch_recovery(&self) -> Option<&dyn SwitchRecovery> {
        Some(self)
    }

    fn hub_discovery_enabled(&self) -> bool {
        self.config.operator_hub_gguf && self.config.hub_ca_bundle.is_some()
    }

    fn hub_search(
        &self,
        repo: String,
    ) -> BackendFuture<'_, Result<crate::hub::GgufRepository, &'static str>> {
        Box::pin(async move { self.hub_client().await?.gguf_repository(&repo, None).await })
    }

    fn hub_add(
        &self,
        repo: String,
        commit: String,
        path: String,
    ) -> BackendFuture<'_, Result<ApprovedPlan, &'static str>> {
        Box::pin(async move {
            use crate::domain::{ArtifactFile, FileRole, Format, Revision};
            use sha2::{Digest, Sha256};
            let repository = self
                .hub_client()
                .await?
                .gguf_repository(&repo, Some(&commit))
                .await?;
            let file = repository
                .files
                .into_iter()
                .find(|file| file.path == path)
                .ok_or("hub_file_unavailable")?;
            let mut digest = Sha256::new();
            digest.update(repo.as_bytes());
            digest.update(b"\0");
            digest.update(path.as_bytes());
            let id = format!("hub-{}", &hex::encode(digest.finalize())[..24]);
            let name = path.rsplit('/').next().unwrap_or("GGUF");
            let name: String = name.chars().take(128).collect();
            let revision = if file.shards.len() == 1 {
                file.digest.clone()
            } else {
                let mut hash = Sha256::new();
                for shard in &file.shards {
                    hash.update(shard.path.as_bytes());
                    hash.update(b"\0");
                    hash.update(shard.digest.as_bytes());
                    hash.update(b"\0");
                    hash.update(shard.bytes.to_be_bytes());
                }
                hex::encode(hash.finalize())
            };
            let model = Model {
                schema: 1,
                reference: Revision { id, revision },
                name,
                architecture: "GGUF".into(),
                format: Format::Gguf,
                quantization: "GGUF".into(),
                tokenizer: "gguf".into(),
                source: Source::HuggingFace {
                    repo,
                    commit,
                    first: path.clone(),
                },
                files: file
                    .shards
                    .into_iter()
                    .map(|shard| ArtifactFile {
                        path: shard.path,
                        digest: shard.digest,
                        bytes: shard.bytes,
                        role: FileRole::Weights,
                    })
                    .collect(),
                // Conservative planning allowance; this is not model metadata
                // and cannot guarantee that inference fits in memory.
                estimated_kv_bytes_per_token: Some(4_194_304),
                compatibility: Vec::new(),
            };
            let runtime = self
                .config
                .plans
                .iter()
                .map(|plan| &plan.runtime)
                .find(|runtime| {
                    matches!(
                        runtime.adapter,
                        crate::domain::Adapter::AiBoxGgufV1
                            | crate::domain::Adapter::LlamaCppLocalV1
                    )
                })
                .ok_or("hub_discovery_unavailable")?;
            let plan = operator_plan(model, runtime)?;
            let _operation = self.operation.lock().await;
            let mut dynamic =
                read_operator_plans(&self.config.journal.join("operator-plans.json"))?;
            let already_present = dynamic.contains(&plan);
            if !already_present {
                dynamic.push(plan.clone());
            }
            let mut all = self.config.plans.clone();
            all.extend(dynamic.iter().cloned());
            let policy = ApprovalPolicy::new(all)?;
            if !already_present {
                write_operator_plans(&self.config.journal, &dynamic)?;
            }
            *self
                .policy
                .write()
                .map_err(|_| "operator_plans_unavailable")? = policy;
            Ok(plan)
        })
    }

    fn profile_approved(
        &self,
        model: &Model,
        runtime: &crate::domain::Runtime,
        profile: &crate::domain::Profile,
    ) -> Option<bool> {
        Some(
            self.policy_snapshot()
                .ok()?
                .authorize(&ApprovedPlan {
                    model: model.clone(),
                    runtime: runtime.clone(),
                    profile: profile.clone(),
                })
                .is_ok(),
        )
    }

    fn observe(&self) -> BackendFuture<'_, Sample> {
        Box::pin(async move {
            let mut sample = match self.sample().await {
                Ok(sample) => sample,
                Err(_) => {
                    let _ = self.gateway.suspend().await;
                    Sample {
                        timestamp: now(),
                        backend_status: "unavailable".into(),
                        ..Sample::default()
                    }
                }
            };
            sample.host_available_bytes = self
                .read_meminfo()
                .ok()
                .and_then(|text| memory_available(&text));
            sample.host_memory_pressure_percent = std::fs::read_to_string("/proc/pressure/memory")
                .ok()
                .and_then(|text| memory_pressure(&text));
            sample
        })
    }

    fn import<'a>(
        &'a self,
        model: Model,
        cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>> {
        Box::pin(async move {
            self.policy_snapshot()?.authorize_model(&model)?;
            let mut cancelled = cancelled;
            let _operation = tokio::select! {
                biased;
                () = &mut cancelled => return Err("host_import_cancelled"),
                guard = self.operation.clone().lock_owned() => guard,
            };
            if matches!(model.source, Source::HuggingFace { .. }) {
                use tokio::io::AsyncReadExt;
                let path = self
                    .config
                    .hub_ca_bundle
                    .as_ref()
                    .ok_or("hub_ca_not_configured")?;
                let file = tokio::fs::File::open(path)
                    .await
                    .map_err(|_| "invalid_hub_ca")?;
                let mut pem = Vec::new();
                file.take(4 * 1024 * 1024 + 1)
                    .read_to_end(&mut pem)
                    .await
                    .map_err(|_| "invalid_hub_ca")?;
                let client = crate::hub::HubClient::new(&pem)?;
                return client
                    .import_with_guard(
                        &self.policy_snapshot()?,
                        &model,
                        &self.config.artifact_store,
                        self.config.artifact_owner_uid,
                        cancelled,
                        Some(_operation),
                    )
                    .await;
            }
            let source = self
                .config
                .offline_source
                .join(&model.reference.id)
                .join(&model.reference.revision);
            let store = self.config.artifact_store.clone();
            let owner = self.config.artifact_owner_uid;
            let policy = self.policy_snapshot()?;
            let stop = Arc::new(AtomicBool::new(false));
            let _stop_on_drop = artifacts::CancelOnDrop(stop.clone());
            let worker_stop = stop.clone();
            let mut worker = tokio::task::spawn_blocking(move || {
                // The blocking copy can outlive its caller if the future is
                // dropped. Keep mutations serialized until the worker exits.
                let _operation = _operation;
                artifacts::import_offline(&policy, &model, &source, &store, owner, &worker_stop)
            });
            tokio::select! {
                biased;
                () = cancelled => {
                    stop.store(true, Ordering::Release);
                    let _ = worker.await;
                    Err("host_import_cancelled")
                }
                result = &mut worker => result.map_err(|_| "artifact_import_failed")?.map(|_| ()),
            }
        })
    }

    fn call(
        &self,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            tokio::time::timeout(timeout, self.execute_command(command, true))
                .await
                .map_err(|_| "podman_operation_deadline")?
        })
    }

    fn benchmark(
        &self,
        profile: String,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
        Box::pin(async move {
            let _operation = self.operation.lock().await;
            let mut current = self.current.lock().await;
            self.discover(&mut current).await?;
            let owned = current.as_ref().ok_or("serving_profile_required")?;
            if owned.plan.profile.id != profile {
                return Err("podman_external_change");
            }
            self.client
                .verify_running_identity(
                    &owned.container,
                    &self.policy_snapshot()?,
                    &owned.plan,
                    &self.probe,
                )
                .await?;
            let reading = self
                .gateway
                .benchmark(owned.plan.runtime.adapter, &owned.plan.profile.alias)
                .await?;
            self.client
                .verify_running_identity(
                    &owned.container,
                    &self.policy_snapshot()?,
                    &owned.plan,
                    &self.probe,
                )
                .await?;
            Ok(reading)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{Adapter, Format, Profile},
        engine::Catalog,
    };
    use axum::{
        Json, Router,
        body::{Body, to_bytes},
        extract::State,
        http::{Request, Response, StatusCode},
        routing::any,
    };
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn operator_gguf_plan_uses_fixed_runtime_and_survives_restart() {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let mut model = catalog.models.remove(0);
        let mut runtime = catalog.runtimes.remove(0);
        model.format = Format::Gguf;
        model.files[0].path = "model.gguf".into();
        model.source = Source::HuggingFace {
            repo: "org/repo".into(),
            commit: "a".repeat(40),
            first: "model.gguf".into(),
        };
        runtime.adapter = Adapter::AiBoxGgufV1;
        runtime.formats = vec![Format::Gguf];
        let plan = operator_plan(model.clone(), &runtime).unwrap();
        assert_eq!(plan.runtime, runtime);
        assert_eq!(plan.model, model);
        let mut split = model.clone();
        split.files[0].path = "model-00001-of-00002.gguf".into();
        let mut second = split.files[0].clone();
        second.path = "model-00002-of-00002.gguf".into();
        split.files.push(second);
        if let Source::HuggingFace { first, .. } = &mut split.source {
            *first = split.files[0].path.clone();
        }
        let split_plan = operator_plan(split.clone(), &runtime).unwrap();
        let policy = crate::orchestration::ApprovalPolicy::new(vec![split_plan.clone()]).unwrap();
        let command = crate::orchestration::runtime_command(&policy, &split_plan).unwrap();
        assert_eq!(command.args[1], "/models/model-00001-of-00002.gguf");
        split.files.pop();
        assert!(operator_plan(split, &runtime).is_err());
        let root =
            std::env::temp_dir().join(format!("strix-operator-plans-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        write_operator_plans(&root, std::slice::from_ref(&plan)).unwrap();
        assert_eq!(
            read_operator_plans(&root.join("operator-plans.json")).unwrap(),
            vec![plan]
        );
        std::fs::set_permissions(
            root.join("operator-plans.json"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(read_operator_plans(&root.join("operator-plans.json")).is_err());
        std::fs::remove_dir_all(root).unwrap();
        model.source = Source::Offline;
        assert!(operator_plan(model, &runtime).is_err());
    }

    #[test]
    fn host_memory_telemetry_rejects_invalid_or_ambiguous_readings() {
        assert_eq!(memory_available("MemAvailable: 123 kB\n"), Some(125952));
        assert_eq!(memory_available("MemAvailable: 1 MB\n"), None);
        assert_eq!(
            memory_available("MemAvailable: 1 kB\nMemAvailable: 2 kB\n"),
            None
        );
        assert_eq!(
            meminfo_bytes("MemTotal: 16 kB\nMemAvailable: 1 kB\n", "MemTotal:"),
            Some(16 * 1024)
        );
        for invalid in [
            "MemAvailable: 16 kB\n",
            "MemTotal: 16 kB\nMemTotal: 17 kB\n",
            "MemTotal: 18446744073709551615 kB\n",
        ] {
            assert_eq!(meminfo_bytes(invalid, "MemTotal:"), None);
        }
        assert_eq!(
            memory_pressure("some avg10=1.25 avg60=0.00 avg300=0.00 total=1\n"),
            Some(1.25)
        );
        assert_eq!(memory_pressure("some avg10=NaN avg60=0.00\n"), None);
        assert_eq!(memory_pressure("some avg10=101.0\n"), None);
    }
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };

    #[test]
    fn memory_estimate_uses_approved_budget_when_kv_is_unknown() {
        let catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let mut model = catalog.models[0].clone();
        let mut runtime = catalog.runtimes[0].clone();
        model.estimated_kv_bytes_per_token = None;
        runtime.parameters.insert(
            "memory_gib".into(),
            crate::domain::Parameter {
                label: "Memory estimate".into(),
                min: 1,
                max: 128,
                default: 8,
            },
        );
        let profile = Profile {
            schema: 1,
            id: "fixture".into(),
            model: model.reference.clone(),
            runtime: runtime.reference.clone(),
            alias: "fixture".into(),
            settings: runtime
                .parameters
                .iter()
                .map(|(name, parameter)| (name.clone(), parameter.default))
                .collect(),
        };
        let mut plan = ApprovedPlan {
            model,
            runtime,
            profile,
        };
        let mut preview =
            crate::domain::preview(&plan.model, &plan.runtime, &plan.profile, true).unwrap();
        assert_eq!(
            estimated_workload_memory(&preview, &plan),
            Ok(8 * 1024 * 1024 * 1024)
        );
        preview.artifact_bytes = 10 * 1024 * 1024 * 1024;
        assert_eq!(
            estimated_workload_memory(&preview, &plan),
            Ok(preview.artifact_bytes)
        );
        preview.kv_bytes = Some(2 * 1024 * 1024 * 1024);
        assert_eq!(
            estimated_workload_memory(&preview, &plan),
            Ok(12 * 1024 * 1024 * 1024)
        );
        plan.profile.settings.remove("memory_gib");
        preview.kv_bytes = None;
        assert_eq!(
            estimated_workload_memory(&preview, &plan),
            Err("memory_estimate_unavailable")
        );
        preview.kv_bytes = Some(u64::MAX);
        assert_eq!(
            estimated_workload_memory(&preview, &plan),
            Err("memory_estimate_unavailable")
        );
    }

    /// Run only with the disposable service and fixture image created by
    /// scripts/check-podman-backend.sh; never point this at a live service.
    #[tokio::test]
    #[ignore = "requires an isolated disposable Podman service and synthetic image"]
    async fn real_podman_backend_lifecycle() {
        let root = PathBuf::from(std::env::var_os("STRIX_REAL_WORKDIR").unwrap()).join("runtime");
        std::fs::create_dir(&root).unwrap();
        let journal = root.join("journal");
        let store = root.join("store");
        let source = root.join("source");
        for path in [&journal, &store, &source] {
            std::fs::create_dir(path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let mut model = catalog.models.remove(0);
        let mut runtime = catalog.runtimes.remove(0);
        model.format = Format::Gguf;
        model.files[0].path = "model.gguf".into();
        let hardware_model = std::env::var_os("STRIX_REAL_MODEL").map(PathBuf::from);
        if let Some(path) = &hardware_model {
            model.files[0].bytes = 105_454_432;
            model.files[0].digest =
                "2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d".into();
            assert!(path.is_file());
        }
        runtime.adapter = Adapter::AiBoxGgufV1;
        if matches!(std::env::var("STRIX_GPU_ADAPTER").as_deref(), Ok("local")) {
            runtime.adapter = Adapter::LlamaCppLocalV1;
        }
        runtime.formats = vec![Format::Gguf];
        runtime.image = std::env::var("STRIX_REAL_IMAGE").unwrap();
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
        let input = source
            .join(&model.reference.id)
            .join(&model.reference.revision);
        std::fs::create_dir_all(&input).unwrap();
        if let Some(path) = &hardware_model {
            std::fs::copy(path, input.join("model.gguf")).unwrap();
        } else {
            std::fs::write(
                input.join("model.gguf"),
                include_bytes!("../fixtures/model.bin"),
            )
            .unwrap();
        }
        let serving_key = root.join("serving");
        let gateway_key = root.join("gateway");
        std::fs::write(&serving_key, "x".repeat(32)).unwrap();
        std::fs::write(&gateway_key, "a".repeat(64)).unwrap();
        let control_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control = control_listener.local_addr().unwrap();
        let gate = Arc::new(crate::gateway::AdmissionGate::initially_closed());
        let private_network = std::env::var("STRIX_REAL_PRIVATE_NETWORK_NAME")
            .ok()
            .map(|name| PrivateNetwork {
                name,
                id: std::env::var("STRIX_REAL_PRIVATE_NETWORK_ID").unwrap(),
                provider_ip: std::env::var("STRIX_REAL_PRIVATE_PROVIDER_IP")
                    .unwrap()
                    .parse()
                    .unwrap(),
            });
        let provider = if let Some(network) = &private_network {
            SocketAddr::new(network.provider_ip.into(), 8080)
        } else {
            let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            reservation.local_addr().unwrap()
        };
        let provider_network = if private_network.is_some() {
            ProviderNetwork::TrustedClusterNetwork
        } else {
            ProviderNetwork::HostLoopback
        };
        let control_app = crate::gateway::control_router_with_benchmark_network(
            gate.clone(),
            "a".repeat(64),
            provider,
            serving_key.clone(),
            provider_network,
        )
        .unwrap();
        let control_task =
            tokio::spawn(async move { axum::serve(control_listener, control_app).await.unwrap() });
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = proxy_listener.local_addr().unwrap();
        let proxy_app =
            crate::gateway::router_with_network(gate, provider, provider_network).unwrap();
        let proxy_task =
            tokio::spawn(async move { axum::serve(proxy_listener, proxy_app).await.unwrap() });
        async fn proxy_request(address: SocketAddr) -> String {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream.write_all(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            String::from_utf8(reply).unwrap()
        }
        assert!(
            proxy_request(proxy)
                .await
                .contains("503 Service Unavailable")
        );
        let config = Config {
            socket: PathBuf::from(std::env::var_os("STRIX_REAL_PODMAN_SOCKET").unwrap()),
            installation_id: std::env::var("STRIX_REAL_INSTALLATION_ID")
                .unwrap_or_else(|_| "real-fixture".into()),
            artifact_store: store,
            offline_source: source,
            hub_ca_bundle: None,
            operator_hub_gguf: false,
            journal: journal.clone(),
            serving_credential: serving_key,
            gateway_credential: gateway_key,
            gateway_control: control,
            provider,
            artifact_owner_uid: nix::unistd::geteuid().as_raw(),
            selinux_shared_relabel: true,
            memory_reserve_bytes: 2 * 1024 * 1024 * 1024,
            runtime_overhead_bytes: 0,
            gpu: PodmanGpu::Direct {
                render_node: "/dev/dri/renderD128".into(),
            },
            api_mode: PodmanApiMode::Rootless,
            network: if private_network.is_some() {
                PodmanNetwork::Bridge
            } else {
                PodmanNetwork::Pasta
            },
            private_network,
            plans: vec![ApprovedPlan {
                profile: profile.clone(),
                model: model.clone(),
                runtime: runtime.clone(),
            }],
        };
        let command = |load: bool| {
            if load {
                Command::Load {
                    profile: profile.clone(),
                    model: Box::new(model.clone()),
                    runtime: Box::new(runtime.clone()),
                }
            } else {
                Command::Preflight {
                    profile: profile.clone(),
                    model: Box::new(model.clone()),
                    runtime: Box::new(runtime.clone()),
                }
            }
        };
        let backend = PodmanBackend::new(config.clone()).unwrap();
        backend
            .import(model.clone(), Box::pin(std::future::pending()))
            .await
            .unwrap();
        backend.execute(command(false)).await.unwrap();
        let load = tokio::time::timeout(Duration::from_secs(30), backend.execute(command(true)))
            .await
            .expect("load deadline");
        if matches!(
            std::env::var("STRIX_EXPECT_RUNTIME_FAILURE").as_deref(),
            Ok("1")
        ) {
            assert_eq!(load, Err("podman_workload_failed"));
            backend
                .execute(Command::Unload {
                    profile: "fixture".into(),
                })
                .await
                .unwrap();
            assert_eq!(backend.sample().await.unwrap().backend_status, "inactive");
            assert!(!journal.join("podman-ownership.json").exists());
            assert!(
                proxy_request(proxy)
                    .await
                    .contains("503 Service Unavailable")
            );
            drop(backend);
            control_task.abort();
            proxy_task.abort();
            println!("PASS: failed runtime was detected and removed; no inference succeeded");
            return;
        }
        load.expect("load failed");
        let sample = backend.sample().await.unwrap();
        assert_eq!(sample.backend_status, "ready");
        assert_eq!(sample.active_profile.as_deref(), Some("fixture"));
        let response = proxy_request(proxy).await;
        assert!(response.contains("200 OK") && response.contains("\"id\":\"fixture\""));
        let benchmark_result = backend.benchmark("fixture".into()).await;
        if benchmark_result.is_err()
            && let Some(seconds) = std::env::var("STRIX_GPU_DEBUG_HOLD_SECS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value <= 60)
        {
            eprintln!("hardware fixture holding failed benchmark for {seconds} seconds");
            tokio::time::sleep(Duration::from_secs(seconds)).await;
        }
        let benchmark = benchmark_result.unwrap();
        if hardware_model.is_some() {
            assert!(benchmark.output_tokens.is_some_and(|count| count > 0));
        } else {
            assert_eq!(
                (benchmark.prompt_tokens, benchmark.output_tokens),
                (Some(12), Some(7))
            );
        }
        drop(backend);
        let restarted = PodmanBackend::new(config).unwrap();
        assert_eq!(restarted.sample().await.unwrap().backend_status, "ready");
        restarted
            .execute(Command::Unload {
                profile: "fixture".into(),
            })
            .await
            .unwrap();
        assert!(
            proxy_request(proxy)
                .await
                .contains("503 Service Unavailable")
        );
        assert_eq!(restarted.sample().await.unwrap().backend_status, "inactive");
        assert!(!journal.join("podman-ownership.json").exists());
        drop(restarted);
        control_task.abort();
        proxy_task.abort();
        if hardware_model.is_some() {
            println!(
                "PASS: rootless Podman backend served and benchmarked a real model; inspect runtime logs to verify GPU offload"
            );
        } else {
            println!(
                "PASS: real rootless Podman backend lifecycle with synthetic provider; no GPU inference"
            );
        }
    }

    #[derive(Default)]
    struct PodmanFixture {
        spec: Option<serde_json::Value>,
        running: bool,
        stopped: bool,
        fail_starts: usize,
        lose_start_response: bool,
        hold_start_reply: Option<tokio::sync::oneshot::Sender<()>>,
        hold_remove_reply: Option<tokio::sync::oneshot::Sender<()>>,
        exit_after_start: bool,
        creates: usize,
        starts: usize,
        stops: usize,
        meminfo_on_remove: Option<(PathBuf, u64)>,
        network_changed: bool,
        endpoint_changed: bool,
    }

    async fn podman_api(
        State(state): State<Arc<Mutex<PodmanFixture>>>,
        request: Request<Body>,
    ) -> Response<Body> {
        let method = request.method().clone();
        let path = request.uri().to_string();
        let body = to_bytes(request.into_body(), 1_048_576).await.unwrap();
        let mut state = state.lock().await;
        let id = "a".repeat(64);
        let mut held_reply = None;
        let (status, body) = if method == "GET" && path == "/_ping" {
            (StatusCode::OK, "OK".to_string())
        } else if method == "GET"
            && path == format!("/v4.0.0/libpod/networks/{}/json", "c".repeat(64))
        {
            (StatusCode::OK, serde_json::json!({"name":"strix-internal", "id":"c".repeat(64), "driver":"bridge", "internal":!state.network_changed, "subnets":[{"subnet":"10.89.1.0/24","gateway":"10.89.1.1"}]}).to_string())
        } else if method == "GET" && path == "/v4.0.0/libpod/containers/json?all=true" {
            let entries = state.spec.as_ref().map(|spec| vec![serde_json::json!({"Id": id, "Names":["strix-fixture"], "Image":spec["image"], "State":if state.running {"running"} else {"exited"}, "Labels":spec["labels"]})]).unwrap_or_default();
            (StatusCode::OK, serde_json::json!(entries).to_string())
        } else if method == "POST" && path == "/v4.0.0/libpod/containers/create" {
            assert!(state.spec.is_none());
            state.spec = Some(serde_json::from_slice(&body).unwrap());
            state.creates += 1;
            state.running = false;
            state.stopped = false;
            (
                StatusCode::CREATED,
                serde_json::json!({"Id":id}).to_string(),
            )
        } else if method == "GET" && path == format!("/v4.0.0/libpod/containers/{id}/json") {
            let spec = state.spec.as_ref().unwrap();
            let mounts: Vec<_> = spec["mounts"].as_array().unwrap().iter().map(|mount| serde_json::json!({"Type":"bind", "Source":mount["source"], "Destination":mount["destination"], "RW":false})).collect();
            let digest = spec["image"].as_str().unwrap().split_once('@').unwrap().1;
            let private = spec.get("networks").is_some();
            let bindings = if private {
                serde_json::json!({})
            } else {
                serde_json::json!({"8080/tcp":[{"HostIp":"127.0.0.1", "HostPort":spec["portmappings"][0]["host_port"].as_u64().unwrap().to_string()}]})
            };
            let networks = if private {
                serde_json::json!({"strix-internal":{"NetworkID":"c".repeat(64),"IPAddress":if state.endpoint_changed {"10.89.1.43"} else if state.running {"10.89.1.42"} else {""},"MacAddress":if state.running {"02:53:0a:59:01:2a"} else {""}}})
            } else {
                serde_json::json!({})
            };
            (StatusCode::OK, serde_json::json!({"Id":id, "ImageDigest":digest, "State":{"Status":if state.running {"running"} else if state.stopped {"exited"} else {"created"}, "Running":state.running}, "Config":{"Entrypoint":spec["entrypoint"], "Cmd":spec["command"], "Labels":spec["labels"]}, "Mounts":mounts, "HostConfig":{"Privileged":false, "ReadonlyRootfs":true, "NetworkMode":if private {"bridge"} else {"pasta"}, "SecurityOpt":["no-new-privileges"], "CapAdd":[], "PortBindings":bindings},"NetworkSettings":{"Networks":networks}}).to_string())
        } else if method == "POST" && path == format!("/v4.0.0/libpod/containers/{id}/start") {
            if state.fail_starts > 0 {
                state.fail_starts -= 1;
                (StatusCode::INTERNAL_SERVER_ERROR, String::new())
            } else {
                state.running = !state.exit_after_start;
                state.stopped = state.exit_after_start;
                state.exit_after_start = false;
                state.starts += 1;
                held_reply = state.hold_start_reply.take();
                if state.lose_start_response {
                    state.lose_start_response = false;
                    (StatusCode::INTERNAL_SERVER_ERROR, String::new())
                } else {
                    (StatusCode::NO_CONTENT, String::new())
                }
            }
        } else if method == "POST" && path == format!("/v4.0.0/libpod/containers/{id}/stop?t=10") {
            assert!(state.running);
            state.running = false;
            state.stopped = true;
            state.stops += 1;
            (StatusCode::NO_CONTENT, String::new())
        } else if method == "DELETE" && path == format!("/v4.0.0/libpod/containers/{id}") {
            assert!(!state.running);
            state.spec = None;
            if let Some((path, available_gib)) = state.meminfo_on_remove.take() {
                write_fixture_meminfo(&path, available_gib);
            }
            held_reply = state.hold_remove_reply.take();
            (StatusCode::OK, serde_json::json!([{"Id":id}]).to_string())
        } else {
            panic!("unexpected fixture request: {method} {path}")
        };
        drop(state);
        if let Some(held_reply) = held_reply {
            held_reply.send(()).unwrap();
            // The API accepted the operation. The controller never saw its reply.
            std::future::pending::<()>().await;
        }
        Response::builder()
            .status(status)
            .body(Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn offline_lifecycle_recovers_after_restart_and_failed_start() {
        lifecycle_fixture(FixtureCase::Loopback).await;
    }

    #[tokio::test]
    async fn private_network_lifecycle_recovers_and_fails_closed() {
        lifecycle_fixture(FixtureCase::PrivateNetwork).await;
    }

    #[tokio::test]
    async fn memory_switch_checks_capacity_before_drain_and_headroom_after_unload() {
        lifecycle_fixture(FixtureCase::Memory).await;
    }

    #[derive(PartialEq, Eq)]
    enum FixtureCase {
        Loopback,
        PrivateNetwork,
        Memory,
    }

    async fn proxy_status(address: SocketAddr) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8(response).unwrap()
    }

    async fn finished(engine: &crate::engine::Engine, id: i64) -> crate::store::Job {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let job = engine.store().unwrap().job_log(id).unwrap().unwrap().0;
                if ["succeeded", "failed", "cancelled"].contains(&job.phase.as_str()) {
                    return job;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("job timed out")
    }

    fn write_fixture_meminfo(path: &std::path::Path, available_gib: u64) {
        const KIB_PER_GIB: u64 = 1024 * 1024;
        std::fs::write(
            path,
            format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\n",
                16 * KIB_PER_GIB,
                available_gib * KIB_PER_GIB,
            ),
        )
        .unwrap();
    }

    async fn assert_memory_switch_contract(
        engine: &crate::engine::Engine,
        api: &Mutex<PodmanFixture>,
        drains: &std::sync::atomic::AtomicUsize,
        proxy: SocketAddr,
        meminfo: &std::path::Path,
    ) {
        let activate = |key: &str, id: &str| {
            let action = crate::domain::Action::Activate { profile: id.into() };
            let crate::store::Enqueue::Accepted(job) =
                engine.store().unwrap().enqueue(key, &action).unwrap()
            else {
                panic!("activation was not accepted");
            };
            engine.notice.notify_one();
            job
        };
        let mutating_calls = |state: &PodmanFixture| (state.creates, state.starts, state.stops);
        // With overhead and reserve, A needs 8 GiB, B needs 13 GiB,
        // and the oversized profile needs 17 GiB on this 16 GiB host.
        let a = activate("memory-start-a", "fixture");
        assert_eq!(finished(engine, a).await.phase, "succeeded");
        write_fixture_meminfo(meminfo, 6);

        let before = mutating_calls(&*api.lock().await);
        let drains_before = drains.load(Ordering::Relaxed);
        let impossible = activate("memory-impossible", "too-large");
        let rejected = finished(engine, impossible).await;
        assert_eq!(rejected.phase, "failed");
        assert_eq!(
            rejected.error.as_deref(),
            Some("insufficient_memory_capacity")
        );
        assert_eq!(drains.load(Ordering::Relaxed), drains_before);
        assert_eq!(mutating_calls(&*api.lock().await), before);
        {
            let store = engine.store().unwrap();
            assert!(store.pending_switch().unwrap().is_none());
            let deployment = store.deployment().unwrap();
            assert_eq!(deployment.active.as_deref(), Some("fixture"));
            assert_eq!(deployment.desired.as_deref(), Some("fixture"));
        }
        let serving_a = proxy_status(proxy).await;
        assert!(serving_a.starts_with("HTTP/1.1 200") && serving_a.contains(r#""id":"fixture""#));

        // The gateway starts with only 6 GiB available. The backend publishes
        // 14 GiB to the same meminfo file when the old container is removed.
        api.lock().await.meminfo_on_remove = Some((meminfo.into(), 14));
        let fits = activate("memory-fits-after-unload", "replacement");
        assert_eq!(finished(engine, fits).await.phase, "succeeded");
        assert!(drains.load(Ordering::Relaxed) > drains_before);
        assert_eq!(
            mutating_calls(&*api.lock().await),
            (before.0 + 1, before.1 + 1, before.2 + 1)
        );
        let serving_b = proxy_status(proxy).await;
        assert!(
            serving_b.starts_with("HTTP/1.1 200") && serving_b.contains(r#""id":"switch-target""#)
        );

        let a = activate("memory-reset-a", "fixture");
        assert_eq!(finished(engine, a).await.phase, "succeeded");
        write_fixture_meminfo(meminfo, 6);
        api.lock().await.meminfo_on_remove = Some((meminfo.into(), 9));
        let before = mutating_calls(&*api.lock().await);
        let pressured = activate("memory-competing-use", "replacement");
        let failed = finished(engine, pressured).await;
        assert_eq!(failed.phase, "failed");
        assert_eq!(
            failed.error.as_deref(),
            Some("insufficient_memory_headroom")
        );
        // The only create is the rollback. B was refused before creation.
        assert_eq!(
            mutating_calls(&*api.lock().await),
            (before.0 + 1, before.1 + 1, before.2 + 1)
        );
        {
            let store = engine.store().unwrap();
            let deployment = store.deployment().unwrap();
            assert_eq!(deployment.active.as_deref(), Some("fixture"));
            assert_eq!(deployment.last_failure.as_deref(), failed.error.as_deref());
            let (_, events) = store.job_log(pressured).unwrap().unwrap();
            assert!(
                events
                    .iter()
                    .any(|event| event.event == "insufficient_memory_headroom")
            );
            assert!(
                events
                    .iter()
                    .any(|event| event.event == "previous_profile_restored")
            );
        }
        let restored_a = proxy_status(proxy).await;
        assert!(restored_a.starts_with("HTTP/1.1 200") && restored_a.contains(r#""id":"fixture""#));
    }

    async fn lifecycle_fixture(case: FixtureCase) {
        let private = case == FixtureCase::PrivateNetwork;
        let root =
            std::env::temp_dir().join(format!("strix-lifecycle-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let journal = root.join("journal");
        let store = root.join("store");
        let source = root.join("source");
        for path in [&journal, &store, &source] {
            std::fs::create_dir(path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let mut model = catalog.models.remove(0);
        let mut runtime = catalog.runtimes.remove(0);
        model.format = Format::Gguf;
        model.files[0].path = "model.gguf".into();
        runtime.adapter = Adapter::AiBoxGgufV1;
        runtime.formats = vec![Format::Gguf];
        if case == FixtureCase::Memory {
            runtime.parameters.insert(
                "memory_gib".into(),
                crate::domain::Parameter {
                    label: "Memory estimate".into(),
                    min: 1,
                    max: 16,
                    default: 5,
                },
            );
        }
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
        let input = source
            .join(&model.reference.id)
            .join(&model.reference.revision);
        std::fs::create_dir_all(&input).unwrap();
        std::fs::write(
            input.join("model.gguf"),
            include_bytes!("../fixtures/model.bin"),
        )
        .unwrap();
        let serving_key = root.join("serving");
        let gateway_key = root.join("gateway");
        std::fs::write(&serving_key, "x".repeat(32)).unwrap();
        std::fs::write(&gateway_key, "a".repeat(64)).unwrap();
        let provider_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = provider_listener.local_addr().unwrap();
        let valid_identity = Arc::new(AtomicBool::new(true));
        let identity = valid_identity.clone();
        let api_state = Arc::new(Mutex::new(PodmanFixture::default()));
        let serving = api_state.clone();
        let provider_app = Router::new().route("/health", axum::routing::get(|| async { Json(serde_json::json!({"status":"ok"})) }))
            .route("/v1/models", axum::routing::get(move || {
                let (identity, serving) = (identity.clone(), serving.clone());
                async move {
                    let state = serving.lock().await;
                    let alias = if identity.load(Ordering::Acquire) {
                        state.spec.as_ref()
                            .and_then(|spec| spec["command"].as_array())
                            .and_then(|args| args.windows(2).find(|pair| pair[0] == "--alias"))
                            .and_then(|pair| pair[1].as_str())
                            .unwrap_or("fixture")
                    } else {
                        "wrong"
                    };
                    Json(serde_json::json!({"data":[{"id":alias}]}))
                }
            }))
            .route("/metrics", axum::routing::get(|| async { "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n" }))
            .route("/v1/chat/completions", axum::routing::post(|| async { ([("content-type", "text/event-stream")], "data: {\"model\":\"fixture\",\"choices\":[{\"delta\":{\"content\":\"discarded\"}}]}\n\ndata: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n") }));
        let provider_task =
            tokio::spawn(
                async move { axum::serve(provider_listener, provider_app).await.unwrap() },
            );
        let control_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control = control_listener.local_addr().unwrap();
        let gate = Arc::new(crate::gateway::AdmissionGate::initially_closed());
        let drains = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_drains = drains.clone();
        let control_app = crate::gateway::control_router_with_benchmark(
            gate.clone(),
            "a".repeat(64),
            provider,
            serving_key.clone(),
        )
        .unwrap()
        .layer(axum::middleware::from_fn(
            move |request: Request<Body>, next: axum::middleware::Next| {
                let observed_drains = observed_drains.clone();
                async move {
                    if request.uri().path() == "/v1/drain" {
                        observed_drains.fetch_add(1, Ordering::Relaxed);
                    }
                    next.run(request).await
                }
            },
        ));
        let control_task =
            tokio::spawn(async move { axum::serve(control_listener, control_app).await.unwrap() });
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_address = proxy_listener.local_addr().unwrap();
        let proxy = crate::gateway::router(gate, provider).unwrap();
        let proxy_task =
            tokio::spawn(async move { axum::serve(proxy_listener, proxy).await.unwrap() });
        let socket = root.join("api.sock");
        let api_listener = UnixListener::bind(&socket).unwrap();
        let api_app = Router::new()
            .fallback(any(podman_api))
            .with_state(api_state.clone());
        let api_task =
            tokio::spawn(async move { axum::serve(api_listener, api_app).await.unwrap() });
        let mut broken = profile.clone();
        broken.id = "broken".into();
        broken.alias = "switch-target".into();
        if case == FixtureCase::Memory {
            broken.id = "replacement".into();
            broken.settings.insert("memory_gib".into(), 10);
        }
        let mut config = Config {
            socket,
            installation_id: "fixture".into(),
            artifact_store: store,
            offline_source: source,
            hub_ca_bundle: None,
            operator_hub_gguf: false,
            journal: journal.clone(),
            serving_credential: serving_key,
            gateway_credential: gateway_key,
            gateway_control: control,
            provider: if private {
                "10.89.1.42:8080".parse().unwrap()
            } else {
                provider
            },
            artifact_owner_uid: nix::unistd::geteuid().as_raw(),
            selinux_shared_relabel: false,
            memory_reserve_bytes: 2 * 1024 * 1024 * 1024,
            runtime_overhead_bytes: 0,
            gpu: PodmanGpu::Cdi {
                name: "amd.com/gpu=0".into(),
            },
            api_mode: PodmanApiMode::Rootless,
            network: if private {
                PodmanNetwork::Bridge
            } else {
                PodmanNetwork::Pasta
            },
            private_network: if private {
                Some(PrivateNetwork {
                    name: "strix-internal".into(),
                    id: "c".repeat(64),
                    provider_ip: "10.89.1.42".parse().unwrap(),
                })
            } else {
                None
            },
            plans: vec![
                ApprovedPlan {
                    profile: profile.clone(),
                    model: model.clone(),
                    runtime: runtime.clone(),
                },
                ApprovedPlan {
                    profile: broken.clone(),
                    model: model.clone(),
                    runtime: runtime.clone(),
                },
            ],
        };
        let cleanup = || {
            api_task.abort();
            provider_task.abort();
            control_task.abort();
            proxy_task.abort();
            std::fs::remove_dir_all(&root).unwrap();
        };
        if case == FixtureCase::Memory {
            let mut oversized = config.plans[1].clone();
            oversized.profile.id = "too-large".into();
            oversized.profile.alias = "too-large".into();
            oversized.profile.settings.insert("memory_gib".into(), 14);
            config.plans.push(oversized);
            config.runtime_overhead_bytes = 1024 * 1024 * 1024;
            let path = root.join("meminfo");
            write_fixture_meminfo(&path, 14);
            let mut backend = PodmanBackend::new(config.clone()).unwrap();
            backend.meminfo_fixture = Some(path.clone());
            backend
                .import(model.clone(), Box::pin(std::future::pending()))
                .await
                .unwrap();
            let engine = crate::engine::Engine::with_backend(
                crate::store::Store::open(&root.join("state.sqlite"), true).unwrap(),
                Arc::new(backend),
                Catalog {
                    models: vec![model.clone()],
                    runtimes: vec![runtime.clone()],
                },
            )
            .unwrap();
            {
                let mut db = engine.store().unwrap();
                for plan in &config.plans {
                    assert!(db.save_profile(&plan.profile).unwrap());
                }
                db.mark_imported(&model.reference).unwrap();
            }
            let worker = tokio::spawn(engine.clone().work());
            assert_memory_switch_contract(&engine, &api_state, &drains, proxy_address, &path).await;
            worker.abort();
            let _ = worker.await;
            drop(engine);
            cleanup();
            return;
        }
        let command = |load: bool| {
            if load {
                Command::Load {
                    profile: profile.clone(),
                    model: Box::new(model.clone()),
                    runtime: Box::new(runtime.clone()),
                }
            } else {
                Command::Preflight {
                    profile: profile.clone(),
                    model: Box::new(model.clone()),
                    runtime: Box::new(runtime.clone()),
                }
            }
        };
        let mut backend = PodmanBackend::new(config.clone()).unwrap();
        assert_eq!(
            backend.profile_approved(&model, &runtime, &profile),
            Some(true)
        );
        let mut unapproved_profile = profile.clone();
        unapproved_profile.alias = "different".into();
        assert_eq!(
            backend.profile_approved(&model, &runtime, &unapproved_profile),
            Some(false)
        );
        if private {
            backend.probe.route_fixture(provider);
        }
        backend
            .import(model.clone(), Box::pin(std::future::pending()))
            .await
            .unwrap();
        backend.execute(command(false)).await.unwrap();
        backend.execute(command(true)).await.unwrap();
        let observed = backend.sample().await.unwrap();
        assert_eq!(observed.backend_status, "ready");
        assert_eq!(observed.active_profile.as_deref(), Some("fixture"));
        assert!(journal.join("podman-ownership.json").is_file());
        drop(backend);
        let mut restarted = PodmanBackend::new(config.clone()).unwrap();
        if private {
            restarted.probe.route_fixture(provider);
        }
        assert_eq!(restarted.sample().await.unwrap().backend_status, "ready");
        if private {
            api_state.lock().await.network_changed = true;
            assert_eq!(restarted.observe().await.backend_status, "unavailable");
            assert!(
                proxy_status(proxy_address)
                    .await
                    .starts_with("HTTP/1.1 503")
            );
            api_state.lock().await.network_changed = false;
            assert_eq!(restarted.sample().await.unwrap().backend_status, "ready");
            api_state.lock().await.endpoint_changed = true;
            assert_eq!(restarted.observe().await.backend_status, "unavailable");
            assert!(
                proxy_status(proxy_address)
                    .await
                    .starts_with("HTTP/1.1 503")
            );
            api_state.lock().await.endpoint_changed = false;
            assert_eq!(restarted.sample().await.unwrap().backend_status, "ready");
        }
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 200")
        );
        valid_identity.store(false, Ordering::Release);
        assert_eq!(restarted.sample().await.unwrap().backend_status, "loading");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        valid_identity.store(true, Ordering::Release);
        assert_eq!(restarted.sample().await.unwrap().backend_status, "ready");
        let original = {
            let mut state = api_state.lock().await;
            let labels = &mut state.spec.as_mut().unwrap()["labels"];
            let original = labels["io.strix-manager.operation"].clone();
            labels["io.strix-manager.operation"] = serde_json::json!("f".repeat(32));
            original
        };
        assert_eq!(restarted.observe().await.backend_status, "unavailable");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        let stops_before = api_state.lock().await.stops;
        assert!(
            restarted
                .execute(Command::Unload {
                    profile: "fixture".into(),
                })
                .await
                .is_err()
        );
        {
            let state = api_state.lock().await;
            assert!(state.running);
            assert_eq!(state.stops, stops_before);
            assert!(state.spec.is_some());
        }
        api_state.lock().await.spec.as_mut().unwrap()["labels"]["io.strix-manager.operation"] =
            original;
        assert_eq!(restarted.sample().await.unwrap().backend_status, "ready");
        restarted
            .execute(Command::Unload {
                profile: "fixture".into(),
            })
            .await
            .unwrap();
        assert_eq!(restarted.sample().await.unwrap().backend_status, "inactive");
        assert!(!journal.join("podman-ownership.json").exists());
        api_state.lock().await.fail_starts = 1;
        assert!(restarted.execute(command(true)).await.is_err());
        assert_eq!(restarted.sample().await.unwrap().backend_status, "loading");
        restarted
            .execute(Command::Unload {
                profile: "fixture".into(),
            })
            .await
            .unwrap();
        assert_eq!(restarted.sample().await.unwrap().backend_status, "inactive");
        let engine = crate::engine::Engine::with_backend(
            crate::store::Store::open(&root.join("state.sqlite"), true).unwrap(),
            Arc::new(restarted),
            Catalog {
                models: vec![model.clone()],
                runtimes: vec![runtime.clone()],
            },
        )
        .unwrap();
        {
            let mut db = engine.store().unwrap();
            assert!(db.save_profile(&profile).unwrap());
            assert!(db.save_profile(&broken).unwrap());
            db.mark_imported(&model.reference).unwrap();
        }
        let worker = tokio::spawn(engine.clone().work());
        let enqueue = |key: &str, action: crate::domain::Action| {
            let result = engine.store().unwrap().enqueue(key, &action).unwrap();
            engine.notice.notify_one();
            match result {
                crate::store::Enqueue::Accepted(id) => id,
                _ => panic!("job rejected"),
            }
        };
        let first = enqueue(
            "fixture-first",
            crate::domain::Action::Activate {
                profile: "fixture".into(),
            },
        );
        assert_eq!(finished(&engine, first).await.phase, "succeeded");
        let benchmark = enqueue("fixture-benchmark", crate::domain::Action::Benchmark);
        assert_eq!(finished(&engine, benchmark).await.phase, "succeeded");
        let benchmarks = engine.store().unwrap().benchmarks().unwrap();
        assert_eq!(benchmarks.len(), 1);
        assert_eq!(benchmarks[0].output_tokens, Some(7));
        assert!(benchmarks[0].energy.is_none());
        api_state.lock().await.fail_starts = 1;
        crate::engine::lifecycle_contract::failed_switch_restores(
            &engine,
            "fixture",
            "broken",
            "podman_unavailable",
        )
        .await;
        let switched = enqueue(
            "fixture-switch",
            crate::domain::Action::Activate {
                profile: "broken".into(),
            },
        );
        assert_eq!(finished(&engine, switched).await.phase, "succeeded");
        assert_eq!(
            engine.snapshot().await.active_profile.as_deref(),
            Some("broken")
        );
        crate::engine::lifecycle_contract::rollback_to(&engine, "fixture").await;
        let stop = enqueue("fixture-stop", crate::domain::Action::Stop);
        let restart = enqueue(
            "fixture-restart",
            crate::domain::Action::Activate {
                profile: "fixture".into(),
            },
        );
        assert_eq!(finished(&engine, stop).await.phase, "succeeded");
        assert_eq!(finished(&engine, restart).await.phase, "succeeded");
        assert_eq!(engine.snapshot().await.backend_status, "ready");
        let final_stop = enqueue("fixture-final-stop", crate::domain::Action::Stop);
        assert_eq!(finished(&engine, final_stop).await.phase, "succeeded");
        let counts = api_state.lock().await;
        assert_eq!((counts.starts, counts.stops), (6, 6));
        drop(counts);
        api_state.lock().await.lose_start_response = true;
        let uncertain_start = enqueue(
            "fixture-uncertain-start",
            crate::domain::Action::Activate {
                profile: "fixture".into(),
            },
        );
        assert_eq!(finished(&engine, uncertain_start).await.phase, "succeeded");
        assert_eq!(engine.snapshot().await.backend_status, "ready");
        let final_stop = enqueue(
            "fixture-stop-after-uncertain-start",
            crate::domain::Action::Stop,
        );
        assert_eq!(finished(&engine, final_stop).await.phase, "succeeded");
        valid_identity.store(false, Ordering::Release);
        api_state.lock().await.lose_start_response = true;
        let wrong_identity = enqueue(
            "fixture-uncertain-wrong-identity",
            crate::domain::Action::Activate {
                profile: "fixture".into(),
            },
        );
        let failed = finished(&engine, wrong_identity).await;
        assert_eq!(failed.phase, "failed");
        assert_eq!(failed.error.as_deref(), Some("podman_unavailable"));
        assert_eq!(engine.snapshot().await.backend_status, "inactive");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        assert!(api_state.lock().await.spec.is_none());
        valid_identity.store(true, Ordering::Release);
        api_state.lock().await.exit_after_start = true;
        let exited_start = enqueue(
            "fixture-exited-start",
            crate::domain::Action::Activate {
                profile: "fixture".into(),
            },
        );
        let failed = finished(&engine, exited_start).await;
        assert_eq!(failed.phase, "failed");
        assert_eq!(failed.error.as_deref(), Some("podman_workload_failed"));
        assert!(api_state.lock().await.spec.is_none());
        crate::engine::lifecycle_contract::exercise(&engine, "fixture", &model.reference).await;
        worker.abort();
        let _ = worker.await;
        drop(engine);

        let restart_controller = || {
            let mut backend = PodmanBackend::new(config.clone()).unwrap();
            if private {
                backend.probe.route_fixture(provider);
            }
            let engine = crate::engine::Engine::with_backend(
                crate::store::Store::open(&root.join("state.sqlite"), true).unwrap(),
                Arc::new(backend),
                Catalog {
                    models: vec![model.clone()],
                    runtimes: vec![runtime.clone()],
                },
            )
            .unwrap();
            let worker = tokio::spawn(engine.clone().work());
            (engine, worker)
        };
        let activate = |engine: &crate::engine::Engine, key: &str, profile: &str| {
            let action = crate::domain::Action::Activate {
                profile: profile.into(),
            };
            let crate::store::Enqueue::Accepted(id) =
                engine.store().unwrap().enqueue(key, &action).unwrap()
            else {
                panic!("activation was not accepted")
            };
            engine.notice.notify_one();
            id
        };

        let (engine, worker) = restart_controller();
        let job = activate(&engine, "recovery-initial", "fixture");
        assert_eq!(finished(&engine, job).await.phase, "succeeded");
        let (held, removed) = tokio::sync::oneshot::channel();
        api_state.lock().await.hold_remove_reply = Some(held);
        let job = activate(&engine, "removed-before-reply", "broken");
        tokio::time::timeout(Duration::from_secs(10), removed)
            .await
            .unwrap()
            .unwrap();
        {
            let intent = engine.store().unwrap().pending_switch().unwrap().unwrap();
            assert_eq!(intent.job, job);
            assert_eq!(intent.target, "broken");
            assert_eq!(intent.previous.as_deref(), Some("fixture"));
        }
        assert!(journal.join("podman-ownership.json").exists());
        assert!(api_state.lock().await.spec.is_none());
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        drop(engine);

        // On the private-network run, make B fail so recovery verifies A instead.
        api_state.lock().await.fail_starts = usize::from(private);
        let starts = api_state.lock().await.starts;
        let (engine, worker) = restart_controller();
        assert_eq!(activate(&engine, "removed-before-reply", "broken"), job);
        let recovered = finished(&engine, job).await;
        let (active, alias) = if private {
            assert_eq!(recovered.phase, "failed");
            assert_eq!(recovered.error.as_deref(), Some("podman_unavailable"));
            ("fixture", "fixture")
        } else {
            assert_eq!(recovered.phase, "succeeded");
            ("broken", "switch-target")
        };
        assert_eq!(api_state.lock().await.starts, starts + 1);
        let deployment = engine.store().unwrap().deployment().unwrap();
        assert_eq!(deployment.active.as_deref(), Some(active));
        let response = proxy_status(proxy_address).await;
        assert!(response.starts_with("HTTP/1.1 200") && response.contains(alias));
        let (held, started) = tokio::sync::oneshot::channel();
        api_state.lock().await.hold_start_reply = Some(held);
        let target = if active == "fixture" {
            "broken"
        } else {
            "fixture"
        };
        let job = activate(&engine, "started-before-reply", target);
        tokio::time::timeout(Duration::from_secs(10), started)
            .await
            .unwrap()
            .unwrap();
        assert!(api_state.lock().await.running);
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        drop(engine);

        let (starts, stops) = {
            let state = api_state.lock().await;
            (state.starts, state.stops)
        };
        let (engine, worker) = restart_controller();
        assert_eq!(activate(&engine, "started-before-reply", target), job);
        assert_eq!(finished(&engine, job).await.phase, "succeeded");
        assert_eq!(
            engine
                .store()
                .unwrap()
                .deployment()
                .unwrap()
                .active
                .as_deref(),
            Some(target)
        );
        {
            let state = api_state.lock().await;
            assert_eq!((state.starts, state.stops), (starts, stops));
        }
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 200")
        );

        let (held, started) = tokio::sync::oneshot::channel();
        api_state.lock().await.hold_start_reply = Some(held);
        let job = activate(&engine, "uncertain-ownership", active);
        tokio::time::timeout(Duration::from_secs(10), started)
            .await
            .unwrap()
            .unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        drop(engine);

        let original_label = {
            let mut state = api_state.lock().await;
            let label = &mut state.spec.as_mut().unwrap()["labels"]["io.strix-manager.operation"];
            std::mem::replace(label, serde_json::json!("f".repeat(32)))
        };
        let (engine, worker) = restart_controller();
        assert_eq!(activate(&engine, "uncertain-ownership", active), job);
        let failed = finished(&engine, job).await;
        assert_eq!(failed.phase, "failed");
        assert_eq!(
            failed.error.as_deref(),
            Some("switch_recovery_inspect_backend")
        );
        assert!(
            engine
                .store()
                .unwrap()
                .deployment()
                .unwrap()
                .active
                .is_none()
        );
        assert!(api_state.lock().await.running);
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        worker.abort();
        let _ = worker.await;
        drop(engine);

        api_state.lock().await.spec.as_mut().unwrap()["labels"]["io.strix-manager.operation"] =
            original_label;
        let (engine, worker) = restart_controller();
        assert_eq!(engine.snapshot().await.backend_status, "unavailable");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        // A fresh explicit activation can clear the fence after ownership is repaired.
        let repaired = activate(&engine, "explicit-repair", active);
        assert_ne!(job, repaired);
        assert_eq!(finished(&engine, repaired).await.phase, "succeeded");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 200")
        );
        api_state.lock().await.fail_starts = 2;
        let job = activate(&engine, "both-starts-failed", target);
        let failed = finished(&engine, job).await;
        assert_eq!(failed.phase, "failed");
        assert_eq!(
            failed.error.as_deref(),
            Some("switch_recovery_inspect_backend")
        );
        {
            let state = api_state.lock().await;
            assert_eq!(state.fail_starts, 0);
            assert!(!state.running);
        }
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        worker.abort();
        let _ = worker.await;
        drop(engine);
        cleanup();
    }

    #[tokio::test]
    async fn backend_serializes_owners_and_denies_unapproved_plans() {
        let root = std::env::temp_dir().join(format!("strix-backend-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let journal = root.join("journal");
        std::fs::create_dir(&journal).unwrap();
        std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(root.join("gateway"), "a".repeat(64)).unwrap();
        let control_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control = control_listener.local_addr().unwrap();
        let control_app = crate::gateway::control_router(
            Arc::new(crate::gateway::AdmissionGate::initially_closed()),
            "a".repeat(64),
        )
        .unwrap();
        let control_task =
            tokio::spawn(async move { axum::serve(control_listener, control_app).await.unwrap() });
        let socket = root.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                assert!(
                    std::str::from_utf8(&header)
                        .unwrap()
                        .starts_with("GET /v4.0.0/libpod/containers/json?all=true ")
                );
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]")
                    .await
                    .unwrap();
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
                .map(|(k, v)| (k.clone(), v.default))
                .collect(),
        };
        let config = Config {
            socket,
            installation_id: "fixture".into(),
            artifact_store: root.clone(),
            offline_source: root.clone(),
            hub_ca_bundle: None,
            operator_hub_gguf: false,
            journal,
            serving_credential: root.join("serving"),
            gateway_credential: root.join("gateway"),
            gateway_control: control,
            provider: "127.0.0.1:38080".parse().unwrap(),
            artifact_owner_uid: nix::unistd::geteuid().as_raw(),
            selinux_shared_relabel: false,
            memory_reserve_bytes: 2 * 1024 * 1024 * 1024,
            runtime_overhead_bytes: 0,
            gpu: PodmanGpu::Cdi {
                name: "amd.com/gpu=0".into(),
            },
            api_mode: PodmanApiMode::Rootless,
            network: PodmanNetwork::Pasta,
            private_network: None,
            plans: vec![ApprovedPlan {
                profile: profile.clone(),
                model: model.clone(),
                runtime: runtime.clone(),
            }],
        };
        let backend = PodmanBackend::new(config.clone()).unwrap();
        assert!(matches!(
            PodmanBackend::new(config),
            Err("podman_backend_already_running")
        ));
        let observed = backend.sample().await.unwrap();
        assert!(observed.observed && observed.backend_status == "inactive");
        {
            let operation = backend.operation.lock().await;
            assert_eq!(
                backend.import(model.clone(), Box::pin(async {})).await,
                Err("host_import_cancelled")
            );
            assert!(
                tokio::time::timeout(Duration::from_secs(1), backend.sample())
                    .await
                    .unwrap()
                    .unwrap()
                    .observed
            );
            assert!(
                tokio::time::timeout(
                    Duration::from_millis(10),
                    backend.execute(Command::Preflight {
                        profile: profile.clone(),
                        model: Box::new(model.clone()),
                        runtime: Box::new(runtime.clone()),
                    }),
                )
                .await
                .is_err()
            );
            drop(operation);
        }
        let mut changed = profile;
        changed.alias = "unapproved".into();
        assert_eq!(
            backend
                .execute(Command::Preflight {
                    profile: changed,
                    model: Box::new(model),
                    runtime: Box::new(runtime)
                })
                .await,
            Err("unapproved_plan")
        );
        drop(backend);
        server.abort();
        control_task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}
