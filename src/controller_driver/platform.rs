use super::{driver_settings, installation_state, sample};
use std::time::Duration;
use strix_manager::{
    domain::{self, Model},
    driver::{
        DriverClient, DriverStep, fingerprint, profile_ref,
        v1::{
            InstallationState, Observation, OperationOutcome, OperationResult, ProfileRef,
            RevisionRef,
        },
    },
    engine::{
        BackendFuture, DRIVER_UNAVAILABLE, Orchestrator, SwitchProfiles, SwitchRecovery,
        SwitchWorkload,
    },
    gateway::ControlClient,
    host::{self, Command},
    now,
    orchestration::ApprovedPlan,
    podman_backend::{estimated_workload_memory, memory_pressure},
    store,
    telemetry::{BenchmarkReading, Sample},
};
use tonic::Code;

const INSPECT_TIMEOUT: Duration = Duration::from_secs(180);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const ARTIFACT_TIMEOUT: Duration = Duration::from_secs(1800);
const PODMAN_IMPORT_TIMEOUT: Duration = Duration::from_hours(12);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Podman,
    Kubernetes,
}

impl Platform {
    fn id(self) -> &'static str {
        match self {
            Self::Podman => "podman",
            Self::Kubernetes => "kubernetes",
        }
    }
}

pub(crate) struct PlatformDriver {
    platform: Platform,
    client: DriverClient,
    installation: String,
    namespace: String,
    gateway: ControlClient,
    hub_discovery: bool,
}

impl PlatformDriver {
    pub(crate) fn from_env(
        platform: Platform,
        controller_token: &str,
        namespace: String,
    ) -> store::Result<Self> {
        let (client, installation, driver_token) = driver_settings(controller_token)?;
        let gateway_key = super::optional_path("STRIX_GATEWAY_TOKEN_FILE")
            .ok_or("STRIX_GATEWAY_TOKEN_FILE missing")?;
        let gateway_token = host::secret(&gateway_key)?;
        if gateway_token == driver_token || gateway_token == controller_token {
            return Err("gateway credential must differ from private RPC credentials".into());
        }
        Ok(Self {
            platform,
            client,
            installation,
            namespace,
            gateway: ControlClient::new(
                std::env::var("STRIX_GATEWAY_CONTROL")?.parse()?,
                gateway_key,
            )?,
            hub_discovery: platform == Platform::Podman
                && std::env::var("STRIX_DRIVER_HUB_DISCOVERY").as_deref() == Ok("1"),
        })
    }

    fn step_id(&self, job: i64, step: &str) -> String {
        format!("{}:{job}:{step}", self.namespace)
    }

    async fn inspect(&self) -> Result<Observation, &'static str> {
        let view = self
            .client
            .observe_for(&self.installation, INSPECT_TIMEOUT)
            .await
            .map_err(rpc_error)?;
        let state = installation_state(&view).ok_or("driver_invalid_observation")?;
        if state == InstallationState::Unavailable {
            return Err(DRIVER_UNAVAILABLE);
        }
        if state == InstallationState::OwnershipUncertain {
            eprintln!(
                "Platform driver could not establish workload ownership: {}",
                view.reason_code
            );
            return Err("external_or_unapproved");
        }
        Ok(view)
    }

    async fn perform(
        &self,
        id: &str,
        step: DriverStep,
        timeout: Duration,
    ) -> Result<OperationResult, &'static str> {
        let lifecycle = matches!(
            &step,
            DriverStep::Check(_) | DriverStep::Activate(_) | DriverStep::Stop(_)
        );
        let response = self
            .client
            .perform(&self.installation, id, step, timeout)
            .await
            .map_err(rpc_error);
        if lifecycle
            && match &response {
                Err(code) => *code == DRIVER_UNAVAILABLE,
                Ok(result) => result.reason_code == "kubernetes_api_unavailable",
            }
        {
            self.suspend_after_driver_loss().await;
        }
        response
    }

    async fn suspend_after_driver_loss(&self) {
        if let Err(error) = self.gateway.suspend().await {
            eprintln!("gateway suspension after driver loss failed: {error}");
        }
    }

    async fn check_memory(
        &self,
        plan: &ApprovedPlan,
        profile: &ProfileRef,
        after_unload: bool,
    ) -> Result<(), &'static str> {
        let reading = self
            .client
            .read_profile_memory(&self.installation, profile.clone())
            .await
            .map_err(rpc_error);
        if reading
            .as_ref()
            .is_err_and(|error| *error == DRIVER_UNAVAILABLE)
        {
            self.suspend_after_driver_loss().await;
        }
        let reading = reading?;
        let preview = domain::preview(&plan.model, &plan.runtime, &plan.profile, true)?;
        let required = estimated_workload_memory(&preview, plan)?
            .checked_add(reading.runtime_overhead_bytes)
            .and_then(|value| value.checked_add(reading.host_reserve_bytes))
            .ok_or("memory_estimate_unavailable")?;
        let (available, insufficient) = if after_unload {
            (reading.host_available_bytes, "insufficient_memory_headroom")
        } else {
            (
                reading.host_capacity_bytes.filter(|capacity| *capacity > 0),
                "insufficient_memory_capacity",
            )
        };
        if available.ok_or("memory_info_unavailable")? < required {
            return Err(insufficient);
        }
        Ok(())
    }

    async fn activate(
        &self,
        id: &str,
        plan: ApprovedPlan,
        timeout: Duration,
    ) -> Result<(), &'static str> {
        self.gateway.drain().await?;
        let profile = profile_ref(&plan)?;
        let before = self.inspect().await?;
        let start_pending = before.reason_code == "podman_workload_created"
            && before
                .workload
                .as_ref()
                .is_some_and(|w| w.activation_operation_id == id);
        if self.platform == Platform::Podman
            && (installation_state(&before) == Some(InstallationState::Inactive) || start_pending)
        {
            self.check_memory(&plan, &profile, true).await?;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let response = self
                .perform(
                    id,
                    DriverStep::Activate(profile.clone()),
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                )
                .await?;
            match outcome(&response)? {
                OperationOutcome::Succeeded => {
                    if response.observed.as_ref().is_some_and(|o| {
                        installation_state(o) == Some(InstallationState::Ready)
                            && o.workload.as_ref().is_some_and(|w| {
                                w.activation_operation_id == id
                                    && w.profile.as_ref() == Some(&profile)
                            })
                    }) {
                        return Ok(());
                    }
                    return Err("switch_identity_not_verified");
                }
                _ if retryable(&response) => {}
                _ => return Err(operation_error(&response)),
            }
            if tokio::time::Instant::now() + RETRY_DELAY >= deadline {
                return Err("readiness_identity_failed");
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }

    async fn stop(&self, id: &str, profile: &str, timeout: Duration) -> Result<(), &'static str> {
        let before = self.inspect().await?;
        if installation_state(&before) == Some(InstallationState::Inactive) {
            self.gateway.suspend().await?;
            return Ok(());
        }
        let workload = before
            .workload
            .filter(|w| w.profile.as_ref().is_some_and(|p| p.id == profile))
            .ok_or("switch_identity_not_verified")?;
        self.gateway.drain().await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let response = self
                .perform(
                    id,
                    DriverStep::Stop(workload.clone()),
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                )
                .await?;
            match outcome(&response)? {
                OperationOutcome::Succeeded => {
                    return if response.observed.as_ref().and_then(installation_state)
                        == Some(InstallationState::Inactive)
                    {
                        Ok(())
                    } else {
                        Err("switch_workload_still_present")
                    };
                }
                _ if retryable(&response) => {}
                _ => return Err(operation_error(&response)),
            }
            if tokio::time::Instant::now() + RETRY_DELAY >= deadline {
                return Err(DRIVER_UNAVAILABLE);
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }

    async fn poll_artifact(
        &self,
        id: &str,
        step: DriverStep,
        timeout: Duration,
    ) -> Result<OperationResult, &'static str> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let response = self.perform(id, step.clone(), remaining).await?;
            if !retryable(&response) {
                return Ok(response);
            }
            if tokio::time::Instant::now() + RETRY_DELAY >= deadline {
                return Err("driver_operation_deadline");
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }

    fn switch_state(
        &self,
        view: &Observation,
        profiles: Option<SwitchProfiles<'_>>,
    ) -> Result<SwitchWorkload, &'static str> {
        if installation_state(view) == Some(InstallationState::Inactive) {
            return Ok(SwitchWorkload::Inactive);
        }
        let profile = &view
            .workload
            .as_ref()
            .and_then(|w| w.profile.as_ref())
            .ok_or("switch_identity_not_verified")?
            .id;
        if profiles.is_some_and(|allowed| !allowed.includes(profile)) {
            return Err("switch_unexpected_owned_profile");
        }
        match installation_state(view) {
            Some(InstallationState::Ready) => Ok(SwitchWorkload::Ready(profile.clone())),
            Some(InstallationState::Starting) => Ok(SwitchWorkload::Starting(profile.clone())),
            Some(InstallationState::Failed) => Ok(SwitchWorkload::Unready(profile.clone())),
            Some(InstallationState::Stopping) => Ok(SwitchWorkload::DeletingOwned(profile.clone())),
            _ => Err("switch_identity_not_verified"),
        }
    }
}

fn rpc_error(error: tonic::Status) -> &'static str {
    eprintln!("Platform driver RPC failed: {:?}", error.code());
    match error.code() {
        Code::FailedPrecondition if error.message() == "profile_unapproved" => "unapproved_plan",
        Code::Unavailable
        | Code::DeadlineExceeded
        | Code::Cancelled
        | Code::Unauthenticated
        | Code::NotFound => DRIVER_UNAVAILABLE,
        _ => "driver_protocol_error",
    }
}

fn hub_error(error: tonic::Status) -> &'static str {
    match error.message() {
        "hub_discovery_unavailable" => "hub_discovery_unavailable",
        "invalid_hub_repository" => "invalid_hub_repository",
        "invalid_hub_revision_or_path" => "invalid_hub_revision",
        "hub_metadata_failed" => "hub_metadata_failed",
        "hub_file_unavailable" => "hub_file_unavailable",
        "invalid_approval_policy" => "invalid_approval_policy",
        _ => rpc_error(error),
    }
}

fn outcome(response: &OperationResult) -> Result<OperationOutcome, &'static str> {
    OperationOutcome::try_from(response.outcome).map_err(|_| "driver_protocol_error")
}

fn retryable(response: &OperationResult) -> bool {
    match outcome(response) {
        Ok(OperationOutcome::InProgress) => true,
        Ok(OperationOutcome::Uncertain) => matches!(
            response.reason_code.as_str(),
            "podman_start_outcome_uncertain"
                | "podman_create_outcome_uncertain"
                | "podman_stop_outcome_uncertain"
                | "podman_remove_outcome_uncertain"
                | "kubernetes_create_outcome_uncertain"
                | "kubernetes_delete_outcome_uncertain"
        ),
        _ => false,
    }
}

fn operation_error(response: &OperationResult) -> &'static str {
    eprintln!(
        "Platform driver operation returned {:?}: {}",
        response.outcome, response.reason_code
    );
    match response.reason_code.as_str() {
        "kubernetes_api_unavailable"
        | "podman_rootless_unavailable"
        | "podman_inventory_unavailable"
        | "podman_inspection_unavailable" => DRIVER_UNAVAILABLE,
        "profile_unapproved" => "unapproved_plan",
        "unapproved_model" => "unapproved_model",
        "insufficient_memory_capacity" => "insufficient_memory_capacity",
        "insufficient_memory_headroom" => "insufficient_memory_headroom",
        "memory_estimate_unavailable" => "memory_estimate_unavailable",
        "memory_info_unavailable" => "memory_info_unavailable",
        "provider_identity_mismatch" => "provider_identity_mismatch",
        "podman_image_unavailable" => "podman_image_unavailable",
        "podman_workload_exists" => "podman_workload_exists",
        "artifact_verification_failed" => "artifact_verification_failed",
        "artifact_import_failed" => "artifact_import_failed",
        "artifact_delete_failed" => "artifact_delete_failed",
        "artifact_delete_cleanup_failed" => "artifact_delete_cleanup_failed",
        "model_in_use" => "model_in_use",
        "model_busy" => "model_busy",
        "model_delete_unapproved" => "model_delete_unapproved",
        "model_deletion_unavailable" => "model_deletion_unavailable",
        "kubernetes_model_delete_worker_failed" => "kubernetes_model_delete_worker_failed",
        "kubernetes_worker_failed" => "kubernetes_worker_failed",
        "kubernetes_workload_exists" => "kubernetes_workload_exists",
        "kubernetes_write_rejected" => "kubernetes_write_rejected",
        "import_already_published" => "import_already_published",
        "operation_conflict" => "driver_operation_conflict",
        _ if outcome(response) == Ok(OperationOutcome::Cancelled) => "host_import_cancelled",
        _ if outcome(response) == Ok(OperationOutcome::Uncertain) => "driver_operation_uncertain",
        _ => "driver_operation_rejected",
    }
}

fn ensure_success(response: OperationResult) -> Result<(), &'static str> {
    if outcome(&response)? == OperationOutcome::Succeeded {
        Ok(())
    } else {
        Err(operation_error(&response))
    }
}

impl SwitchRecovery for PlatformDriver {
    fn switch_identity(&self) -> String {
        format!("{}-driver:{}", self.platform.id(), self.installation)
    }

    fn can_retry_steps(&self) -> bool {
        true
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
            if admit.is_some() {
                return Err("switch_identity_not_verified");
            }
            self.switch_state(&self.inspect().await?, profiles)
        })
    }

    fn admit_plan<'a>(
        &'a self,
        profiles: Option<SwitchProfiles<'a>>,
        plan: &'a ApprovedPlan,
        _locally_approved: Option<bool>,
    ) -> BackendFuture<'a, Result<SwitchWorkload, &'static str>> {
        Box::pin(async move {
            let view = self.inspect().await?;
            let state = self.switch_state(&view, profiles)?;
            let approved = profile_ref(plan)?;
            if state != SwitchWorkload::Ready(approved.id.clone())
                || view.workload.and_then(|w| w.profile).as_ref() != Some(&approved)
            {
                return Err("switch_identity_not_verified");
            }
            self.gateway.resume().await?;
            Ok(state)
        })
    }

    fn load_for_switch(
        &self,
        _command: Command,
        _timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async { Err("driver_job_step_required") })
    }

    fn load_switch_step(
        &self,
        job: i64,
        step: &'static str,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        self.call_for_job(job, step, command, timeout)
    }
}

impl Orchestrator for PlatformDriver {
    fn model_deletion_enabled(&self) -> bool {
        true
    }

    fn delete_model_for_job(
        &self,
        job: i64,
        model: Model,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            let revision = RevisionRef {
                id: model.reference.id.clone(),
                revision: model.reference.revision.clone(),
            };
            let digest = fingerprint(&model)?;
            let response = self
                .poll_artifact(
                    &self.step_id(job, "delete-model"),
                    DriverStep::DeleteModel(revision, digest),
                    match self.platform {
                        Platform::Podman => Duration::from_secs(120),
                        Platform::Kubernetes => ARTIFACT_TIMEOUT,
                    },
                )
                .await?;
            ensure_success(response)
        })
    }

    fn simulated(&self) -> bool {
        false
    }

    fn switch_recovery(&self) -> Option<&dyn SwitchRecovery> {
        Some(self)
    }

    fn hub_discovery_enabled(&self) -> bool {
        self.hub_discovery
    }

    fn preview_approval(&self, plan: ApprovedPlan) -> BackendFuture<'_, Option<bool>> {
        Box::pin(async move {
            let reference = profile_ref(&plan).ok()?;
            self.client
                .is_profile_approved(&self.installation, reference)
                .await
                .ok()
        })
    }

    fn register_runtime_plan(
        &self,
        plan: ApprovedPlan,
        preview_only: bool,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            self.client
                .register_runtime_plan(&self.installation, &plan, preview_only)
                .await
                .map_err(|error| match error.message() {
                    "invalid_approval_policy" => "invalid_approval_policy",
                    "invalid_runtime_plan" => "invalid_runtime_plan",
                    "runtime_plan_rejected" => "runtime_plan_rejected",
                    "runtime_plan_write_failed" => "runtime_plan_write_failed",
                    _ if error.code() == Code::Unimplemented => "runtime_setup_unavailable",
                    _ => rpc_error(error),
                })
        })
    }

    fn hub_search(
        &self,
        repo: String,
    ) -> BackendFuture<'_, Result<strix_manager::hub::GgufRepository, &'static str>> {
        Box::pin(async move {
            if !self.hub_discovery {
                return Err("hub_discovery_unavailable");
            }
            self.client
                .search_hub(&self.installation, repo)
                .await
                .map_err(hub_error)
        })
    }

    fn hub_add(
        &self,
        repo: String,
        commit: String,
        path: String,
    ) -> BackendFuture<'_, Result<ApprovedPlan, &'static str>> {
        Box::pin(async move {
            if !self.hub_discovery {
                return Err("hub_discovery_unavailable");
            }
            self.client
                .approve_hub(&self.installation, repo, commit, path)
                .await
                .map_err(hub_error)
        })
    }

    fn observe(&self) -> BackendFuture<'_, Sample> {
        Box::pin(async move {
            let observation = self.inspect().await;
            let ready = matches!(&observation, Ok(o) if installation_state(o) == Some(InstallationState::Ready));
            let gateway = if ready {
                self.gateway.resume().await
            } else {
                self.gateway.suspend().await
            };
            let mut view = match observation {
                Ok(observation) => sample(observation).unwrap_or_default(),
                Err(code) => Sample {
                    timestamp: now(),
                    backend_status: code.into(),
                    ..Sample::default()
                },
            };
            if ready && gateway.is_err() {
                view.observed = false;
                view.backend_status = "gateway_unavailable".into();
            }
            view.simulated = false;
            view.gateway_available = Some(ready && gateway.is_ok());
            if self.platform == Platform::Podman {
                view.host_memory_pressure_percent =
                    std::fs::read_to_string("/proc/pressure/memory")
                        .ok()
                        .and_then(|text| memory_pressure(&text));
            }
            view
        })
    }

    fn import<'a>(
        &'a self,
        _model: Model,
        _cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>> {
        Box::pin(async { Err("driver_job_step_required") })
    }

    fn import_for_job<'a>(
        &'a self,
        job: i64,
        model: Model,
        mut cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>> {
        Box::pin(async move {
            if self.platform == Platform::Kubernetes {
                if installation_state(&self.inspect().await?) != Some(InstallationState::Inactive) {
                    return Err("kubernetes_workload_exists");
                }
                self.gateway.suspend().await?;
            }
            let revision = RevisionRef {
                id: model.reference.id.clone(),
                revision: model.reference.revision.clone(),
            };
            let digest = fingerprint(&model)?;
            let op = self.step_id(job, "import");
            let timeout = match self.platform {
                Platform::Podman => PODMAN_IMPORT_TIMEOUT,
                Platform::Kubernetes => ARTIFACT_TIMEOUT,
            };
            let attempt = || {
                self.poll_artifact(
                    &op,
                    DriverStep::Import(revision.clone(), digest.clone()),
                    timeout,
                )
            };
            let import = attempt();
            tokio::pin!(import);
            let imported = tokio::select! {
                biased;
                () = &mut cancelled => {
                    let cancel_timeout = Duration::from_secs(match self.platform {
                        Platform::Podman => 25,
                        Platform::Kubernetes => 150,
                    });
                    let receipt = self.poll_artifact(
                        &self.step_id(job, "cancel-import"),
                        DriverStep::Cancel(op.clone(), revision.clone(), digest.clone()),
                        cancel_timeout,
                    ).await?;
                    if outcome(&receipt)? == OperationOutcome::Cancelled {
                        return Err("host_import_cancelled");
                    }
                    ensure_success(receipt)?;
                    attempt().await?
                }
                result = &mut import => result?,
            };
            ensure_success(imported)?;
            ensure_success(
                self.poll_artifact(
                    &self.step_id(job, "verify"),
                    DriverStep::Verify(revision.clone(), digest.clone()),
                    ARTIFACT_TIMEOUT,
                )
                .await?,
            )
        })
    }

    fn call(
        &self,
        _command: Command,
        _timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async { Err("driver_job_step_required") })
    }

    fn call_for_job(
        &self,
        job: i64,
        step: &'static str,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            let id = self.step_id(job, step);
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
                    let reference = profile_ref(&plan)?;
                    if self.platform == Platform::Podman {
                        self.check_memory(&plan, &reference, false).await?;
                    }
                    ensure_success(
                        self.perform(&id, DriverStep::Check(reference), timeout)
                            .await?,
                    )
                }
                Command::Load {
                    profile,
                    model,
                    runtime,
                } => {
                    self.activate(
                        &id,
                        ApprovedPlan {
                            profile,
                            model: *model,
                            runtime: *runtime,
                        },
                        timeout,
                    )
                    .await
                }
                Command::Unload { profile } => self.stop(&id, &profile, timeout).await,
                _ => Err("unsupported_platform_operation"),
            }
        })
    }

    fn benchmark(
        &self,
        _profile: String,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
        Box::pin(async { Err("unapproved_plan") })
    }

    fn benchmark_for_plan(
        &self,
        plan: ApprovedPlan,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
        Box::pin(async move {
            let reference = profile_ref(&plan)?;
            let before = self.inspect().await?;
            if installation_state(&before) != Some(InstallationState::Ready)
                || before.workload.as_ref().and_then(|w| w.profile.as_ref()) != Some(&reference)
            {
                return Err("switch_identity_not_verified");
            }
            let reading = self
                .gateway
                .benchmark(plan.runtime.adapter, &plan.profile.alias)
                .await?;
            let after = self.inspect().await?;
            if installation_state(&after) != Some(InstallationState::Ready)
                || before.workload != after.workload
            {
                return Err("switch_identity_not_verified");
            }
            Ok(reading)
        })
    }
}
