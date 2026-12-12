//! Experimental Kubernetes implementation of the console lifecycle boundary.
//! The administrator must independently install and protect admission policy,
//! storage, credentials, the gateway path and a private journal volume.
use crate::{
    domain::Model,
    engine::{BackendFuture, Orchestrator, SwitchProfiles, SwitchRecovery, SwitchWorkload},
    gateway::ControlClient,
    host::Command,
    kube_import::{ImportJobConfig, WorkerAction},
    kubernetes::{
        ClusterClient, CreatedService, ImportState, ReconciledDeployment, ReconciledImport,
        ReconciledResource, RecordedKind, StorageState, WorkloadConfig, workload,
    },
    now,
    orchestration::{ApprovalPolicy, ApprovedPlan, KubernetesStorage},
    provider::{ProviderNetwork, ProviderProbe},
    telemetry::{BenchmarkReading, Sample},
};
use serde::Deserialize;
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    time::Duration,
};
use tokio::sync::Mutex;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub api_host: IpAddr,
    pub api_port: u16,
    pub ca_path: PathBuf,
    pub token_path: PathBuf,
    pub journal: PathBuf,
    pub workload: WorkloadConfig,
    pub import: ImportJobConfig,
    pub existing_claim_uid: Option<String>,
    pub service_uid: String,
    pub gateway_control: SocketAddr,
    pub gateway_credential: PathBuf,
    pub provider_credential: PathBuf,
    pub plans: Vec<ApprovedPlan>,
}

pub struct KubernetesBackend {
    config: Config,
    policy: ApprovalPolicy,
    client: ClusterClient,
    gateway: ControlClient,
    probe: ProviderProbe,
    serial: Mutex<()>,
    _journal_lock: nix::fcntl::Flock<std::fs::File>,
}

impl KubernetesBackend {
    pub fn new(config: Config) -> Result<Self, &'static str> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        if config.plans.is_empty()
            || !config.ca_path.is_absolute()
            || !config.token_path.is_absolute()
            || !config.journal.is_absolute()
            || !config.provider_credential.is_absolute()
            || config.service_uid.is_empty()
            || config.service_uid.len() > 128
            || !config
                .service_uid
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err("invalid_kubernetes_configuration");
        }
        match (&config.workload.storage, &config.existing_claim_uid) {
            (KubernetesStorage::Existing { .. }, Some(uid))
                if !uid.is_empty()
                    && uid.len() <= 128
                    && uid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') => {}
            (KubernetesStorage::Provision { .. }, None) => {}
            _ => return Err("invalid_kubernetes_configuration"),
        }
        let policy = ApprovalPolicy::new(config.plans.clone())?;
        for plan in policy.plans() {
            workload(&policy, plan, &config.workload)?;
            for action in [WorkerAction::Import, WorkerAction::Verify] {
                let mut selected = config.import.clone();
                selected.action = action;
                crate::kube_import::import_job(&policy, plan, &config.workload, &selected)?;
            }
        }
        let ip = config
            .workload
            .service_cluster_ip
            .ok_or("invalid_kubernetes_configuration")?;
        let provider = SocketAddr::new(ip, config.workload.service_port);
        let probe = ProviderProbe::new(
            provider,
            config.provider_credential.clone(),
            ProviderNetwork::TrustedClusterNetwork,
        )?;
        let gateway =
            ControlClient::new(config.gateway_control, config.gateway_credential.clone())?;
        use std::io::Read;
        let mut ca = Vec::new();
        std::fs::File::open(&config.ca_path)
            .map_err(|_| "invalid_kubernetes_ca")?
            .take(1024 * 1024 + 1)
            .read_to_end(&mut ca)
            .map_err(|_| "invalid_kubernetes_ca")?;
        let client = ClusterClient::new(
            config.api_host,
            config.api_port,
            config.workload.namespace.clone(),
            &ca,
            config.token_path.clone(),
        )?;
        let meta =
            std::fs::symlink_metadata(&config.journal).map_err(|_| "invalid_kubernetes_journal")?;
        if !meta.is_dir()
            || meta.uid() != nix::unistd::geteuid().as_raw()
            || meta.mode() & 0o777 != 0o700
            || config.journal.canonicalize().ok().as_deref() != Some(config.journal.as_path())
        {
            return Err("invalid_kubernetes_journal");
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(config.journal.join("backend.lock"))
            .map_err(|_| "invalid_kubernetes_journal")?;
        let meta = file.metadata().map_err(|_| "invalid_kubernetes_journal")?;
        if !meta.is_file()
            || meta.uid() != nix::unistd::geteuid().as_raw()
            || meta.mode() & 0o777 != 0o600
            || meta.nlink() != 1
        {
            return Err("invalid_kubernetes_journal");
        }
        let lock = nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
            .map_err(|_| "kubernetes_backend_already_running")?;
        Ok(Self {
            config,
            policy,
            client,
            gateway,
            probe,
            serial: Mutex::new(()),
            _journal_lock: lock,
        })
    }

    fn plan(&self, model: &Model) -> Result<ApprovedPlan, &'static str> {
        self.policy
            .plans()
            .iter()
            .find(|plan| &plan.model == model)
            .cloned()
            .ok_or("unapproved_model")
    }

    async fn storage(&self, plan: &ApprovedPlan, require_bound: bool) -> Result<(), &'static str> {
        let uid = match &self.config.workload.storage {
            KubernetesStorage::Existing { .. } => self.config.existing_claim_uid.clone(),
            KubernetesStorage::Provision { .. } => {
                let resource = match self
                    .client
                    .reconcile_resource(
                        &self.config.journal,
                        &self.policy,
                        &self.config.workload,
                        RecordedKind::ProvisionedClaim,
                    )
                    .await?
                {
                    ReconciledResource::Owned { resource, .. } => resource,
                    ReconciledResource::Absent => {
                        self.client
                            .create_recorded_resource(
                                &self.config.journal,
                                &self.policy,
                                plan,
                                &self.config.workload,
                                RecordedKind::ProvisionedClaim,
                            )
                            .await?
                    }
                };
                Some(resource.uid().to_owned())
            }
        };
        match self
            .client
            .storage_state(&self.policy, plan, &self.config.workload, uid.as_deref())
            .await?
        {
            StorageState::Bound => Ok(()),
            StorageState::Pending if !require_bound => Ok(()),
            _ => Err("kubernetes_storage_unavailable"),
        }
    }

    async fn service(&self, plan: &ApprovedPlan) -> Result<CreatedService, &'static str> {
        self.client
            .admin_service(
                &self.policy,
                plan,
                &self.config.workload,
                &self.config.service_uid,
            )
            .await
    }

    async fn worker(
        &self,
        plan: &ApprovedPlan,
        action: WorkerAction,
        mut cancelled: BackendFuture<'_, ()>,
    ) -> Result<(), &'static str> {
        self.policy.authorize(plan)?;
        self.storage(plan, false).await?;
        let mut selected = self.config.import.clone();
        selected.action = action;
        let job = loop {
            match self
                .client
                .reconcile_import(
                    &self.config.journal,
                    &self.policy,
                    &self.config.workload,
                    &self.config.import,
                )
                .await?
            {
                ReconciledImport::Inactive => {
                    tokio::select! {
                        biased;
                        () = &mut cancelled => return Err("host_import_cancelled"),
                        () = std::future::ready(()) => {}
                    }
                    break self
                        .client
                        .create_recorded_import(
                            &self.config.journal,
                            &self.policy,
                            plan,
                            &self.config.workload,
                            &selected,
                        )
                        .await?;
                }
                ReconciledImport::Owned {
                    plan: owner,
                    action: existing,
                    job,
                } if *owner == *plan && existing == action => break job,
                ReconciledImport::Owned { .. } => return Err("kubernetes_worker_busy"),
                ReconciledImport::Deleting { .. } => {
                    tokio::time::sleep(Duration::from_secs(2)).await
                }
            }
        };
        let result = loop {
            tokio::select! {
                biased;
                () = &mut cancelled => break Err("host_import_cancelled"),
                observed = self.client.import_state(&job, &self.policy, plan, &self.config.workload, &selected) => match observed? {
                    ImportState::Complete => break Ok(()),
                    ImportState::Failed => break Err("kubernetes_worker_failed"),
                    ImportState::Running => {
                        tokio::select! {
                            biased;
                            () = &mut cancelled => break Err("host_import_cancelled"),
                            () = tokio::time::sleep(Duration::from_secs(2)) => {}
                        }
                    },
                },
            }
        };
        self.client
            .prepare_import_deletion(
                &self.config.journal,
                &self.policy,
                plan,
                &self.config.workload,
                &selected,
                &job,
            )
            .await?;
        while !self
            .client
            .resume_import_deletion(
                &self.config.journal,
                &self.policy,
                plan,
                &self.config.workload,
                &selected,
            )
            .await?
        {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        result?;
        self.storage(plan, true).await
    }

    async fn deployment(&self) -> Result<ReconciledDeployment, &'static str> {
        self.client
            .reconcile_deployment(&self.config.journal, &self.policy, &self.config.workload)
            .await
    }

    async fn inference_dependents_absent(&self) -> Result<bool, &'static str> {
        let import_uid = loop {
            match self
                .client
                .reconcile_import(
                    &self.config.journal,
                    &self.policy,
                    &self.config.workload,
                    &self.config.import,
                )
                .await?
            {
                ReconciledImport::Inactive => break None,
                ReconciledImport::Owned { job, .. } => break Some(job.uid().to_owned()),
                ReconciledImport::Deleting { .. } => {
                    tokio::time::sleep(Duration::from_secs(2)).await
                }
            }
        };
        self.client
            .inference_dependents_absent(&self.config.workload, import_uid.as_deref())
            .await
    }

    async fn sample(&self) -> Result<Sample, &'static str> {
        let _guard = self.serial.lock().await;
        let deployment = match self.deployment().await {
            Err("kubernetes_deletion_pending") => {
                self.gateway.suspend().await?;
                self.client
                    .reconcile_runtime_config_deletion(
                        &self.config.journal,
                        &self.policy,
                        &self.config.workload,
                    )
                    .await?;
                return Ok(Sample {
                    timestamp: now(),
                    observed: true,
                    backend_status: "loading".into(),
                    ..Sample::default()
                });
            }
            other => other?,
        };
        match deployment {
            ReconciledDeployment::Inactive => {
                self.gateway.suspend().await?;
                Ok(Sample {
                    timestamp: now(),
                    observed: true,
                    backend_status: "inactive".into(),
                    ..Sample::default()
                })
            }
            ReconciledDeployment::Deleting { plan } => {
                self.gateway.suspend().await?;
                Ok(Sample {
                    timestamp: now(),
                    observed: true,
                    active_profile: Some(plan.profile.id.clone()),
                    backend_status: "loading".into(),
                    ..Sample::default()
                })
            }
            ReconciledDeployment::Owned { plan, deployment } => {
                let service = self.service(&plan).await?;
                let ready = self
                    .client
                    .verify_available_identity(
                        &deployment,
                        &service,
                        &self.policy,
                        &plan,
                        &self.probe,
                    )
                    .await
                    .is_ok();
                if ready {
                    self.gateway.resume().await?;
                } else {
                    self.gateway.suspend().await?;
                }
                let metrics = if ready {
                    self.client
                        .provider_metrics(&deployment, &service, &self.policy, &plan, &self.probe)
                        .await
                        .ok()
                } else {
                    None
                };
                Ok(Sample {
                    timestamp: now(),
                    observed: true,
                    active_profile: Some(plan.profile.id.clone()),
                    backend_status: if ready { "ready" } else { "loading" }.into(),
                    gateway_available: ready.then_some(true),
                    active_requests: metrics.as_ref().and_then(|m| m.active_requests),
                    queued_requests: metrics.as_ref().and_then(|m| m.queued_requests),
                    prompt_counter: metrics.as_ref().and_then(|m| m.prompt_counter),
                    decode_counter: metrics.as_ref().and_then(|m| m.decode_counter),
                    ..Sample::default()
                })
            }
        }
    }

    async fn ensure_runtime_config(&self, plan: &ApprovedPlan) -> Result<(), &'static str> {
        let expected = workload(&self.policy, plan, &self.config.workload)?.config_map;
        loop {
            match self
                .client
                .reconcile_resource(
                    &self.config.journal,
                    &self.policy,
                    &self.config.workload,
                    RecordedKind::RuntimeConfig,
                )
                .await
            {
                Err("kubernetes_deletion_pending") => {
                    if !self
                        .client
                        .reconcile_runtime_config_deletion(
                            &self.config.journal,
                            &self.policy,
                            &self.config.workload,
                        )
                        .await?
                    {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
                Ok(ReconciledResource::Absent) => {
                    if expected.is_some() {
                        self.client
                            .create_recorded_resource(
                                &self.config.journal,
                                &self.policy,
                                plan,
                                &self.config.workload,
                                RecordedKind::RuntimeConfig,
                            )
                            .await?;
                    }
                    return Ok(());
                }
                Ok(ReconciledResource::Owned { plan: owner, .. }) => {
                    if workload(&self.policy, &owner, &self.config.workload)?.config_map == expected
                    {
                        return Ok(());
                    }
                    self.retire_runtime_config(&owner).await?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn retire_runtime_config(&self, plan: &ApprovedPlan) -> Result<(), &'static str> {
        if workload(&self.policy, plan, &self.config.workload)?
            .config_map
            .is_none()
        {
            return Ok(());
        }
        let owner = match self
            .client
            .reconcile_resource(
                &self.config.journal,
                &self.policy,
                &self.config.workload,
                RecordedKind::RuntimeConfig,
            )
            .await?
        {
            ReconciledResource::Owned { plan, .. } => plan,
            ReconciledResource::Absent => return Err("kubernetes_runtime_config_changed"),
        };
        if workload(&self.policy, &owner, &self.config.workload)?.config_map
            != workload(&self.policy, plan, &self.config.workload)?.config_map
        {
            return Err("kubernetes_runtime_config_changed");
        }
        self.client
            .prepare_runtime_config_deletion(
                &self.config.journal,
                &self.policy,
                &owner,
                &self.config.workload,
            )
            .await?;
        while !self
            .client
            .resume_runtime_config_deletion(
                &self.config.journal,
                &self.policy,
                &owner,
                &self.config.workload,
            )
            .await?
        {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(())
    }

    async fn execute(&self, command: Command, admit_on_load: bool) -> Result<(), &'static str> {
        let _guard = self.serial.lock().await;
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
                self.policy.authorize(&plan)?;
                workload(&self.policy, &plan, &self.config.workload)?;
                self.storage(&plan, false).await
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
                self.policy.authorize(&plan)?;
                if !matches!(self.deployment().await?, ReconciledDeployment::Inactive) {
                    return Err("kubernetes_workload_exists");
                }
                self.gateway.drain().await?;
                if !self.inference_dependents_absent().await? {
                    return Err("kubernetes_workload_exists");
                }
                self.worker(
                    &plan,
                    WorkerAction::Verify,
                    Box::pin(std::future::pending()),
                )
                .await?;
                if !self.inference_dependents_absent().await? {
                    return Err("kubernetes_workload_exists");
                }
                let service = self.service(&plan).await?;
                self.ensure_runtime_config(&plan).await?;
                let deployment = self
                    .client
                    .create_recorded_deployment(
                        &self.config.journal,
                        &self.policy,
                        &plan,
                        &self.config.workload,
                    )
                    .await?;
                for _ in 0..90 {
                    if self
                        .client
                        .verify_available_identity(
                            &deployment,
                            &service,
                            &self.policy,
                            &plan,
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
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err("readiness_identity_failed")
            }
            Command::Unload { profile } => {
                let ReconciledDeployment::Owned { plan, deployment } = self.deployment().await?
                else {
                    return Err("kubernetes_workload_missing");
                };
                if plan.profile.id != profile {
                    return Err("kubernetes_external_change");
                }
                self.gateway.drain().await?;
                self.client
                    .prepare_recorded_deletion(
                        &self.config.journal,
                        &self.policy,
                        &plan,
                        &self.config.workload,
                        &deployment,
                    )
                    .await?;
                while !self
                    .client
                    .resume_recorded_deletion(
                        &self.config.journal,
                        &self.policy,
                        &plan,
                        &self.config.workload,
                    )
                    .await?
                {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                self.retire_runtime_config(&plan).await
            }
            _ => Err("unsupported_kubernetes_operation"),
        }
    }
}

impl SwitchRecovery for KubernetesBackend {
    fn switch_identity(&self) -> String {
        format!(
            "kubernetes:{}:{:?}:{}:{}",
            SocketAddr::new(self.config.api_host, self.config.api_port),
            self.config.journal,
            self.config.workload.namespace,
            self.config.workload.installation,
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
            let _guard = self.serial.lock().await;
            let deployment = self
                .client
                .reconcile_deployment_matching(
                    &self.config.journal,
                    &self.policy,
                    &self.config.workload,
                    |profile| profiles.is_none_or(|allowed| allowed.includes(profile)),
                )
                .await;
            let workload = match deployment {
                Err("kubernetes_deletion_pending") => {
                    self.client
                        .reconcile_runtime_config_deletion(
                            &self.config.journal,
                            &self.policy,
                            &self.config.workload,
                        )
                        .await?;
                    SwitchWorkload::Deleting
                }
                Err(error) => return Err(error),
                Ok(ReconciledDeployment::Inactive) => {
                    if !self.inference_dependents_absent().await? {
                        return Err("kubernetes_workload_exists");
                    }
                    SwitchWorkload::Inactive
                }
                Ok(ReconciledDeployment::Deleting { .. }) => SwitchWorkload::Deleting,
                Ok(ReconciledDeployment::Owned { plan, deployment }) => {
                    let service = self.service(&plan).await?;
                    match self
                        .client
                        .verify_available_identity(
                            &deployment,
                            &service,
                            &self.policy,
                            &plan,
                            &self.probe,
                        )
                        .await
                    {
                        Ok(()) => SwitchWorkload::Ready(plan.profile.id.clone()),
                        Err("provider_identity_mismatch") => {
                            SwitchWorkload::Unready(plan.profile.id.clone())
                        }
                        Err(_) => SwitchWorkload::Starting(plan.profile.id.clone()),
                    }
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
            tokio::time::timeout(timeout, self.execute(command, false))
                .await
                .map_err(|_| "kubernetes_operation_deadline")?
        })
    }
}

impl Orchestrator for KubernetesBackend {
    fn simulated(&self) -> bool {
        false
    }

    fn switch_recovery(&self) -> Option<&dyn SwitchRecovery> {
        Some(self)
    }

    fn profile_approved(
        &self,
        model: &Model,
        runtime: &crate::domain::Runtime,
        profile: &crate::domain::Profile,
    ) -> Option<bool> {
        Some(
            self.policy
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
            match self.sample().await {
                Ok(sample) => sample,
                Err(_) => {
                    let _ = self.gateway.suspend().await;
                    Sample {
                        timestamp: now(),
                        backend_status: "unavailable".into(),
                        ..Sample::default()
                    }
                }
            }
        })
    }

    fn import<'a>(
        &'a self,
        model: Model,
        cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>> {
        Box::pin(async move {
            let mut cancelled = cancelled;
            let _guard = tokio::select! {
                biased;
                () = &mut cancelled => return Err("host_import_cancelled"),
                guard = self.serial.lock() => guard,
            };
            let plan = self.plan(&model)?;
            if !matches!(self.deployment().await?, ReconciledDeployment::Inactive) {
                return Err("kubernetes_workload_exists");
            }
            self.gateway.suspend().await?;
            if !self.inference_dependents_absent().await? {
                return Err("kubernetes_workload_exists");
            }
            self.worker(&plan, WorkerAction::Import, cancelled).await
        })
    }

    fn call(
        &self,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            tokio::time::timeout(timeout, self.execute(command, true))
                .await
                .map_err(|_| "kubernetes_operation_deadline")?
        })
    }

    fn benchmark(
        &self,
        profile: String,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
        Box::pin(async move {
            let _guard = self.serial.lock().await;
            let ReconciledDeployment::Owned { plan, deployment } = self.deployment().await? else {
                return Err("serving_profile_required");
            };
            if plan.profile.id != profile {
                return Err("kubernetes_external_change");
            }
            let service = self.service(&plan).await?;
            self.client
                .verify_available_identity(&deployment, &service, &self.policy, &plan, &self.probe)
                .await?;
            let reading = self
                .gateway
                .benchmark(plan.runtime.adapter, &plan.profile.alias)
                .await?;
            self.client
                .verify_available_identity(&deployment, &service, &self.policy, &plan, &self.probe)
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
    use std::os::unix::fs::PermissionsExt;

    fn configuration() -> (PathBuf, Config) {
        let root =
            std::env::temp_dir().join(format!("strix-kube-backend-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ca_path = root.join("ca.pem");
        let token_path = root.join("token");
        std::fs::write(
            &ca_path,
            include_bytes!("../fixtures/kubernetes-tls/ca.pem"),
        )
        .unwrap();
        std::fs::write(&token_path, "fixture.token").unwrap();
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
            api_host: "127.0.0.1".parse().unwrap(),
            api_port: 443,
            ca_path,
            token_path,
            journal: root.clone(),
            workload: WorkloadConfig {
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
                node_placement: None,
                service_cluster_ip: Some("10.0.0.20".parse().unwrap()),
            },
            import: ImportJobConfig {
                image: format!("example.org/strix@sha256:{}", "a".repeat(64)),
                approval_config_map: "import-approval".into(),
                offline_source_claim: Some("offline-source".into()),
                action: WorkerAction::Import,
            },
            existing_claim_uid: Some("claim-1".into()),
            service_uid: "service-1".into(),
            gateway_control: "127.0.0.1:19001".parse().unwrap(),
            gateway_credential: root.join("gateway"),
            provider_credential: root.join("provider"),
            plans: vec![ApprovedPlan {
                profile,
                model: model.clone(),
                runtime,
            }],
        };
        (root, config)
    }

    #[tokio::test]
    async fn backend_exclusively_owns_journal_and_denies_unapproved_models() {
        let (root, config) = configuration();
        let mut model = config.plans[0].model.clone();
        let backend = KubernetesBackend::new(config.clone()).unwrap();
        assert!(matches!(
            KubernetesBackend::new(config.clone()),
            Err("kubernetes_backend_already_running")
        ));
        model.files[0].digest = "f".repeat(64);
        assert!(matches!(
            backend
                .import(model, Box::pin(std::future::pending()))
                .await,
            Err("unapproved_model")
        ));
        drop(backend);
        assert!(KubernetesBackend::new(config).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[derive(Default)]
    struct FakeApi {
        job: Option<serde_json::Value>,
        deployment: Option<serde_json::Value>,
        deployment_creates: usize,
        hold_deployment_delete: Option<tokio::sync::oneshot::Sender<()>>,
        hold_deployment_create: Option<tokio::sync::oneshot::Sender<()>>,
        service: Option<serde_json::Value>,
        actions: Vec<String>,
        fail_next: bool,
        hold_next: bool,
        replace_claim: bool,
        orphan_pod: bool,
        spoof_import_owner: bool,
    }

    impl FakeApi {
        fn replica(&self) -> Option<serde_json::Value> {
            let uid = self.deployment.as_ref()?["metadata"]["uid"].as_str()?;
            Some(
                serde_json::json!({"metadata":{"name":"fixture-rs","namespace":"strix","uid":"rs-1","ownerReferences":[{"apiVersion":"apps/v1","kind":"Deployment","name":"strix-node-1","uid":uid,"controller":true}]}}),
            )
        }
        fn pod(&self) -> Option<serde_json::Value> {
            if self.orphan_pod {
                return Some(
                    serde_json::json!({"metadata":{"name":"orphan","namespace":"strix","uid":"orphan-1"},"spec":{"volumes":[{"name":"models","persistentVolumeClaim":{"claimName":"models"}}]}}),
                );
            }
            self.deployment.as_ref()?;
            Some(
                serde_json::json!({"metadata":{"name":"fixture-pod","namespace":"strix","uid":"pod-1","labels":{"app.kubernetes.io/instance":"node-1"},"ownerReferences":[{"apiVersion":"apps/v1","kind":"ReplicaSet","name":"fixture-rs","uid":"rs-1","controller":true}]},"status":{"phase":"Running","podIP":"10.2.0.1"}}),
            )
        }

        fn import_pod(&self) -> Option<serde_json::Value> {
            let recorded = self.job.as_ref()?["metadata"]["uid"].as_str()?;
            let uid = if self.spoof_import_owner {
                "other-job"
            } else {
                recorded
            };
            Some(
                serde_json::json!({"metadata":{"name":"fixture-import-pod","namespace":"strix","uid":"import-pod-1","labels":{"app.kubernetes.io/name":"strix-import","app.kubernetes.io/instance":"node-1"},"ownerReferences":[{"apiVersion":"batch/v1","kind":"Job","name":"strix-node-1-import","uid":uid,"controller":true}]},"spec":{"volumes":[{"name":"models","persistentVolumeClaim":{"claimName":"models"}}]}}),
            )
        }
    }

    #[tokio::test]
    async fn worker_lifecycle_runs_through_engine_boundary_and_retires_jobs() {
        use axum::body::{Body, to_bytes};
        use hyper::{Request, Response, StatusCode, service::service_fn};
        use hyper_util::rt::TokioIo;
        use std::{convert::Infallible, sync::Arc};
        use tokio::net::TcpListener;
        let certs = rustls_pemfile::certs(
            &mut &include_bytes!("../fixtures/kubernetes-tls/server.pem")[..],
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../fixtures/kubernetes-tls/server-key.der").to_vec(),
        )
        .into();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap(),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(FakeApi::default()));
        let shared = state.clone();
        let server = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                let state = shared.clone();
                tokio::spawn(async move {
                    let stream = acceptor.accept(socket).await.unwrap();
                    let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                        let state = state.clone();
                        async move {
                            assert_eq!(
                                request.headers().get("authorization").unwrap(),
                                "Bearer fixture.token"
                            );
                            let method = request.method().clone();
                            let path = request.uri().to_string();
                            let body = to_bytes(Body::new(request.into_body()), 1024 * 1024)
                                .await
                                .unwrap();
                            let mut state = state.lock().await;
                            let mut held_reply = None;
                            let (status, value) = if method == "GET"
                                && path == "/apis/apps/v1/namespaces/strix/deployments/strix-node-1"
                            {
                                state.deployment.clone().map_or(
                                    (StatusCode::NOT_FOUND, serde_json::json!({})),
                                    |object| (StatusCode::OK, object),
                                )
                            } else if method == "GET"
                                && path == "/api/v1/namespaces/strix/persistentvolumeclaims/models"
                            {
                                (
                                    StatusCode::OK,
                                    serde_json::json!({"metadata":{"name":"models","namespace":"strix","uid":if state.replace_claim {"replacement"} else {"claim-1"}},"status":{"phase":"Bound"}}),
                                )
                            } else if method == "GET"
                                && path == "/apis/apps/v1/namespaces/strix/replicasets?limit=500"
                            {
                                (
                                    StatusCode::OK,
                                    serde_json::json!({"metadata":{},"items":state.replica().into_iter().collect::<Vec<_>>() }),
                                )
                            } else if method == "GET"
                                && path == "/api/v1/namespaces/strix/pods?limit=500"
                            {
                                (
                                    StatusCode::OK,
                                    serde_json::json!({"metadata":{},"items":state.pod().into_iter().chain(state.import_pod()).collect::<Vec<_>>() }),
                                )
                            } else if method == "GET"
                                && path == "/api/v1/namespaces/strix/pods/fixture-pod"
                            {
                                state.pod().map_or(
                                    (StatusCode::NOT_FOUND, serde_json::json!({})),
                                    |object| (StatusCode::OK, object),
                                )
                            } else if method == "GET"
                                && path == "/apis/apps/v1/namespaces/strix/replicasets/fixture-rs"
                            {
                                state.replica().map_or(
                                    (StatusCode::NOT_FOUND, serde_json::json!({})),
                                    |object| (StatusCode::OK, object),
                                )
                            } else if method == "GET"
                                && path.starts_with(
                                    "/apis/discovery.k8s.io/v1/namespaces/strix/endpointslices?",
                                )
                            {
                                (
                                    StatusCode::OK,
                                    serde_json::json!({"metadata":{},"items":[{"addressType":"IPv4","metadata":{"namespace":"strix","labels":{"kubernetes.io/service-name":"strix-node-1"},"ownerReferences":[{"apiVersion":"v1","kind":"Service","name":"strix-node-1","uid":"service-1","controller":true}]},"ports":[{"name":"inference","protocol":"TCP","port":8080}],"endpoints":[{"addresses":["10.2.0.1"],"conditions":{"ready":true},"targetRef":{"kind":"Pod","namespace":"strix","name":"fixture-pod","uid":"pod-1"}}]}]}),
                                )
                            } else if method == "GET"
                                && path == "/api/v1/namespaces/strix/services/strix-node-1"
                            {
                                state.service.clone().map_or(
                                    (StatusCode::NOT_FOUND, serde_json::json!({})),
                                    |object| (StatusCode::OK, object),
                                )
                            } else if method == "POST"
                                && path == "/api/v1/namespaces/strix/services"
                            {
                                assert!(state.service.is_none());
                                let mut object: serde_json::Value =
                                    serde_json::from_slice(&body).unwrap();
                                object["metadata"]["uid"] = serde_json::json!("service-1");
                                state.service = Some(object.clone());
                                (StatusCode::CREATED, object)
                            } else if method == "POST"
                                && path == "/apis/apps/v1/namespaces/strix/deployments"
                            {
                                assert!(state.deployment.is_none());
                                let mut object: serde_json::Value =
                                    serde_json::from_slice(&body).unwrap();
                                state.deployment_creates += 1;
                                object["metadata"]["uid"] = serde_json::json!(format!(
                                    "deployment-{}",
                                    state.deployment_creates
                                ));
                                object["metadata"]["generation"] = serde_json::json!(1);
                                object["status"] = serde_json::json!({"observedGeneration":1,"replicas":1,"updatedReplicas":1,"readyReplicas":1,"availableReplicas":1});
                                state.deployment = Some(object.clone());
                                held_reply = state.hold_deployment_create.take();
                                (StatusCode::CREATED, object)
                            } else if method == "DELETE"
                                && path == "/apis/apps/v1/namespaces/strix/deployments/strix-node-1"
                            {
                                let options: serde_json::Value =
                                    serde_json::from_slice(&body).unwrap();
                                assert_eq!(
                                    options["preconditions"]["uid"],
                                    state.deployment.as_ref().unwrap()["metadata"]["uid"]
                                );
                                assert_eq!(options["propagationPolicy"], "Foreground");
                                state.deployment = None;
                                held_reply = state.hold_deployment_delete.take();
                                (StatusCode::OK, serde_json::json!({}))
                            } else if method == "GET"
                                && path
                                    == "/apis/batch/v1/namespaces/strix/jobs/strix-node-1-import"
                            {
                                state
                                    .job
                                    .clone()
                                    .map_or((StatusCode::NOT_FOUND, serde_json::json!({})), |job| {
                                        (StatusCode::OK, job)
                                    })
                            } else if method == "POST"
                                && path == "/apis/batch/v1/namespaces/strix/jobs"
                            {
                                assert!(state.job.is_none());
                                let mut job: serde_json::Value =
                                    serde_json::from_slice(&body).unwrap();
                                let action =
                                    job["spec"]["template"]["spec"]["containers"][0]["args"][0]
                                        .as_str()
                                        .unwrap()
                                        .to_owned();
                                state.actions.push(action);
                                job["metadata"]["uid"] =
                                    serde_json::json!(format!("job-{}", state.actions.len()));
                                job["metadata"]["generation"] = serde_json::json!(1);
                                job["status"] = if state.hold_next {
                                    state.hold_next = false;
                                    serde_json::json!({"active":1})
                                } else if state.fail_next {
                                    state.fail_next = false;
                                    serde_json::json!({"failed":1,"conditions":[{"type":"Failed","status":"True"}]})
                                } else {
                                    serde_json::json!({"succeeded":1,"conditions":[{"type":"Complete","status":"True"}]})
                                };
                                state.job = Some(job.clone());
                                (StatusCode::CREATED, job)
                            } else if method == "DELETE"
                                && path
                                    == "/apis/batch/v1/namespaces/strix/jobs/strix-node-1-import"
                            {
                                let options: serde_json::Value =
                                    serde_json::from_slice(&body).unwrap();
                                assert_eq!(
                                    options["preconditions"]["uid"],
                                    state.job.as_ref().unwrap()["metadata"]["uid"]
                                );
                                assert_eq!(options["propagationPolicy"], "Foreground");
                                state.job = None;
                                (StatusCode::OK, serde_json::json!({}))
                            } else {
                                panic!("unexpected Kubernetes fixture request: {method} {path}")
                            };
                            drop(state);
                            if let Some(held_reply) = held_reply {
                                held_reply.send(()).unwrap();
                                std::future::pending::<()>().await;
                            }
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header("content-type", "application/json")
                                    .body(Body::from(value.to_string()))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        let (root, mut config) = configuration();
        config.api_port = port;
        let mut second_plan = config.plans[0].clone();
        second_plan.profile.id = "switch-target".into();
        second_plan.profile.alias = "switch-target".into();
        config.plans.push(second_plan.clone());
        std::fs::write(&config.gateway_credential, "a".repeat(64)).unwrap();
        std::fs::write(&config.provider_credential, "b".repeat(64)).unwrap();
        let provider_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_address = provider_listener.local_addr().unwrap();
        let identity = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let provider_identity = identity.clone();
        let serving = state.clone();
        let provider = axum::Router::new()
            .route("/health", axum::routing::get(|| async { axum::Json(serde_json::json!({"status":"ok"})) }))
            .route("/v1/models", axum::routing::get(move || {
                let (identity, serving) = (provider_identity.clone(), serving.clone());
                async move {
                    let state = serving.lock().await;
                    let alias = if identity.load(std::sync::atomic::Ordering::Acquire) {
                        state.deployment.as_ref()
                            .and_then(|object| object.pointer("/spec/template/spec/containers/0/args"))
                            .and_then(serde_json::Value::as_array)
                            .and_then(|args| args.windows(2).find(|pair| pair[0] == "--alias"))
                            .and_then(|pair| pair[1].as_str())
                            .unwrap_or("fixture")
                    } else {
                        "wrong"
                    };
                    axum::Json(serde_json::json!({"data":[{"id":alias}]}))
                }
            }))
            .route("/metrics", axum::routing::get(|| async { "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n" }))
            .route("/v1/chat/completions", axum::routing::post(|| async { ([ ("content-type", "text/event-stream") ], "data: {\"model\":\"fixture\",\"choices\":[{\"delta\":{\"content\":\"discarded\"}}]}\n\ndata: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n") }));
        let provider_task =
            tokio::spawn(async move { axum::serve(provider_listener, provider).await.unwrap() });
        let control_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.gateway_control = control_listener.local_addr().unwrap();
        let gate = Arc::new(crate::gateway::AdmissionGate::initially_closed());
        let control = crate::gateway::control_router_with_benchmark(
            gate.clone(),
            "a".repeat(64),
            provider_address,
            config.provider_credential.clone(),
        )
        .unwrap();
        let control_task =
            tokio::spawn(async move { axum::serve(control_listener, control).await.unwrap() });
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_address = proxy_listener.local_addr().unwrap();
        let proxy = crate::gateway::router(gate.clone(), provider_address).unwrap();
        let proxy_task =
            tokio::spawn(async move { axum::serve(proxy_listener, proxy).await.unwrap() });
        async fn proxy_status(address: SocketAddr) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream
                .write_all(
                    b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            String::from_utf8(response).unwrap()
        }
        let plan = config.plans[0].clone();
        let policy = ApprovalPolicy::new(config.plans.clone()).unwrap();
        let mut admin_service = workload(&policy, &plan, &config.workload).unwrap().service;
        admin_service["metadata"]["uid"] = serde_json::json!("service-1");
        state.lock().await.service = Some(admin_service);
        let mut backend = KubernetesBackend::new(config.clone()).unwrap();
        assert_eq!(
            backend.profile_approved(&plan.model, &plan.runtime, &plan.profile),
            Some(true)
        );
        let mut unapproved_profile = plan.profile.clone();
        unapproved_profile.alias = "different".into();
        assert_eq!(
            backend.profile_approved(&plan.model, &plan.runtime, &unapproved_profile),
            Some(false)
        );
        backend.probe.route_fixture(provider_address);
        state.lock().await.orphan_pod = true;
        assert!(matches!(
            backend
                .import(plan.model.clone(), Box::pin(std::future::pending()))
                .await,
            Err("kubernetes_workload_exists")
        ));
        assert!(state.lock().await.actions.is_empty());
        state.lock().await.orphan_pod = false;
        backend.storage(&plan, false).await.unwrap();
        backend
            .client
            .create_recorded_import(
                &config.journal,
                &policy,
                &plan,
                &config.workload,
                &config.import,
            )
            .await
            .unwrap();
        state.lock().await.spoof_import_owner = true;
        assert!(matches!(
            backend
                .import(plan.model.clone(), Box::pin(std::future::pending()))
                .await,
            Err("kubernetes_workload_exists")
        ));
        state.lock().await.spoof_import_owner = false;
        gate.resume().unwrap();
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 200")
        );
        backend
            .import(plan.model.clone(), Box::pin(std::future::pending()))
            .await
            .unwrap();
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        backend
            .worker(
                &plan,
                WorkerAction::Verify,
                Box::pin(std::future::pending()),
            )
            .await
            .unwrap();
        let held = backend.serial.lock().await;
        assert!(matches!(
            tokio::time::timeout(
                Duration::from_secs(1),
                backend.import(plan.model.clone(), Box::pin(async {}))
            )
            .await,
            Ok(Err("host_import_cancelled"))
        ));
        drop(held);
        assert!(matches!(
            backend.import(plan.model.clone(), Box::pin(async {})).await,
            Err("host_import_cancelled")
        ));
        assert!(matches!(
            backend
                .worker(&plan, WorkerAction::Import, Box::pin(async {}))
                .await,
            Err("host_import_cancelled")
        ));
        state.lock().await.hold_next = true;
        let cancellation_state = state.clone();
        let after_job_created = async move {
            loop {
                if cancellation_state.lock().await.job.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        assert!(matches!(
            backend
                .worker(&plan, WorkerAction::Import, Box::pin(after_job_created))
                .await,
            Err("host_import_cancelled")
        ));
        state.lock().await.fail_next = true;
        assert!(matches!(
            backend
                .import(plan.model.clone(), Box::pin(std::future::pending()))
                .await,
            Err("kubernetes_worker_failed")
        ));
        {
            let state = state.lock().await;
            assert_eq!(
                state.actions,
                [
                    "import-worker",
                    "verify-worker",
                    "import-worker",
                    "import-worker"
                ]
            );
            assert!(state.job.is_none());
        }
        let load = || Command::Load {
            profile: plan.profile.clone(),
            model: Box::new(plan.model.clone()),
            runtime: Box::new(plan.runtime.clone()),
        };
        backend.call(load(), Duration::from_secs(30)).await.unwrap();
        assert_eq!(backend.observe().await.backend_status, "ready");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert!(backend.benchmark(plan.profile.id.clone()).await.is_ok());
        identity.store(false, std::sync::atomic::Ordering::Release);
        assert_eq!(backend.observe().await.backend_status, "loading");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        identity.store(true, std::sync::atomic::Ordering::Release);
        drop(backend);
        let mut backend = KubernetesBackend::new(config.clone()).unwrap();
        backend.probe.route_fixture(provider_address);
        assert_eq!(backend.observe().await.backend_status, "ready");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 200")
        );
        state.lock().await.service.as_mut().unwrap()["metadata"]["uid"] =
            serde_json::json!("replacement");
        assert_eq!(backend.observe().await.backend_status, "unavailable");
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        state.lock().await.service.as_mut().unwrap()["metadata"]["uid"] =
            serde_json::json!("service-1");
        assert_eq!(backend.observe().await.backend_status, "ready");
        let backend = Arc::new(backend);
        let engine = crate::engine::Engine::with_backend(
            crate::store::Store::open(&root.join("state.sqlite"), true).unwrap(),
            backend.clone(),
            Catalog {
                models: vec![plan.model.clone()],
                runtimes: vec![plan.runtime.clone()],
                tuning_profiles: vec![],
            },
        )
        .unwrap();
        {
            let mut db = engine.store().unwrap();
            assert!(db.save_profile(&plan.profile).unwrap());
            assert!(db.save_profile(&second_plan.profile).unwrap());
            db.mark_imported(&plan.model.reference).unwrap();
        }
        let worker = tokio::spawn(engine.clone().work());
        async fn finished(engine: &crate::engine::Engine, id: i64) -> crate::store::Job {
            tokio::time::timeout(Duration::from_secs(40), async {
                loop {
                    let job = engine.store().unwrap().job_log(id).unwrap().unwrap().0;
                    if ["succeeded", "failed", "cancelled"].contains(&job.phase.as_str()) {
                        return job;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("fixture job timed out")
        }
        let crate::store::Enqueue::Accepted(initial) = engine
            .store()
            .unwrap()
            .enqueue(
                "record-initial-profile",
                &crate::domain::Action::Activate {
                    profile: plan.profile.id.clone(),
                },
            )
            .unwrap()
        else {
            panic!("initial profile was not enqueued")
        };
        engine.notice.notify_one();
        assert_eq!(finished(&engine, initial).await.phase, "succeeded");
        state.lock().await.fail_next = true;
        crate::engine::lifecycle_contract::failed_switch_restores(
            &engine,
            "fixture",
            &second_plan.profile.id,
            "kubernetes_worker_failed",
        )
        .await;
        let crate::store::Enqueue::Accepted(switched) = engine
            .store()
            .unwrap()
            .enqueue(
                "successful-switch",
                &crate::domain::Action::Activate {
                    profile: second_plan.profile.id.clone(),
                },
            )
            .unwrap()
        else {
            panic!("switch was not enqueued")
        };
        engine.notice.notify_one();
        assert_eq!(finished(&engine, switched).await.phase, "succeeded");
        let sample = engine.snapshot().await;
        assert_eq!(sample.active_profile.as_deref(), Some("switch-target"));
        assert_eq!(sample.backend_status, "ready");
        crate::engine::lifecycle_contract::rollback_to(&engine, "fixture").await;
        let crate::store::Enqueue::Accepted(stop) = engine
            .store()
            .unwrap()
            .enqueue("final-stop", &crate::domain::Action::Stop)
            .unwrap()
        else {
            panic!("stop was not enqueued")
        };
        engine.notice.notify_one();
        assert_eq!(finished(&engine, stop).await.phase, "succeeded");
        assert_eq!(engine.snapshot().await.backend_status, "inactive");
        assert!(state.lock().await.deployment.is_none());
        state.lock().await.replace_claim = true;
        assert!(matches!(
            backend
                .import(plan.model.clone(), Box::pin(std::future::pending()))
                .await,
            Err("kubernetes_storage_unavailable")
        ));
        assert_eq!(state.lock().await.actions.len(), 9);
        state.lock().await.replace_claim = false;
        crate::engine::lifecycle_contract::exercise(&engine, "fixture", &plan.model.reference)
            .await;
        worker.abort();
        let _ = worker.await;
        drop(engine);
        drop(backend);

        let restart_controller = || {
            let mut backend = KubernetesBackend::new(config.clone()).unwrap();
            backend.probe.route_fixture(provider_address);
            let engine = crate::engine::Engine::with_backend(
                crate::store::Store::open(&root.join("state.sqlite"), true).unwrap(),
                Arc::new(backend),
                Catalog {
                    models: vec![plan.model.clone()],
                    runtimes: vec![plan.runtime.clone()],
                    tuning_profiles: vec![],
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
        let job = activate(&engine, "before-delete-restart", "fixture");
        assert_eq!(finished(&engine, job).await.phase, "succeeded");
        let (held, deleted) = tokio::sync::oneshot::channel();
        state.lock().await.hold_deployment_delete = Some(held);
        let job = activate(&engine, "delete-reply-lost", "switch-target");
        tokio::time::timeout(Duration::from_secs(10), deleted)
            .await
            .unwrap()
            .unwrap();
        assert!(state.lock().await.deployment.is_none());
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        drop(engine);
        let creates = state.lock().await.deployment_creates;

        let (engine, worker) = restart_controller();
        assert_eq!(activate(&engine, "delete-reply-lost", "switch-target"), job);
        assert_eq!(finished(&engine, job).await.phase, "succeeded");
        assert_eq!(state.lock().await.deployment_creates, creates + 1);
        let response = proxy_status(proxy_address).await;
        assert!(response.starts_with("HTTP/1.1 200") && response.contains("switch-target"));

        let (held, started) = tokio::sync::oneshot::channel();
        state.lock().await.hold_deployment_create = Some(held);
        let job = activate(&engine, "create-reply-lost", "fixture");
        tokio::time::timeout(Duration::from_secs(10), started)
            .await
            .unwrap()
            .unwrap();
        assert!(state.lock().await.deployment.is_some());
        assert!(
            proxy_status(proxy_address)
                .await
                .starts_with("HTTP/1.1 503")
        );
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        drop(engine);
        let creates = state.lock().await.deployment_creates;

        let (engine, worker) = restart_controller();
        assert_eq!(activate(&engine, "create-reply-lost", "fixture"), job);
        assert_eq!(finished(&engine, job).await.phase, "succeeded");
        assert_eq!(state.lock().await.deployment_creates, creates);
        let response = proxy_status(proxy_address).await;
        assert!(response.starts_with("HTTP/1.1 200") && response.contains("fixture"));
        worker.abort();
        let _ = worker.await;
        drop(engine);
        server.abort();
        provider_task.abort();
        control_task.abort();
        proxy_task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}
