use super::{BackendFuture, DRIVER_UNAVAILABLE, Engine, Plan};
use crate::{
    host::Command,
    orchestration::ApprovedPlan,
    store::{self, SwitchIntent},
};
use std::time::Duration;

pub(super) const INSPECT_BACKEND: &str = "switch_recovery_inspect_backend";
const INTERRUPTED: &str = "interrupted_switch";

#[derive(Clone, Copy)]
pub struct SwitchProfiles<'a> {
    pub target: &'a str,
    pub previous: Option<&'a str>,
}

impl SwitchProfiles<'_> {
    pub fn includes(self, profile: &str) -> bool {
        self.target == profile || self.previous == Some(profile)
    }
}

impl SwitchIntent {
    fn profiles(&self) -> SwitchProfiles<'_> {
        SwitchProfiles {
            target: &self.target,
            previous: self.previous.as_deref(),
        }
    }

    fn is_restart(&self) -> bool {
        self.previous.as_deref() == Some(&self.target)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SwitchWorkload {
    Inactive,
    Ready(String),
    Starting(String),
    Unready(String),
    Deleting,
    DeletingOwned(String),
}

/// A portable backend can inspect its ownership journal without admitting
/// traffic. It can open admission only after verifying the requested profile.
pub trait SwitchRecovery: Send + Sync {
    fn switch_identity(&self) -> String;

    fn can_retry_steps(&self) -> bool {
        false
    }

    fn suspend_admission(&self) -> BackendFuture<'_, Result<(), &'static str>>;

    fn inspect_switch<'a>(
        &'a self,
        profiles: Option<SwitchProfiles<'a>>,
        admit: Option<&'a str>,
    ) -> BackendFuture<'a, Result<SwitchWorkload, &'static str>>;

    /// Run the normal approved load path with admission held closed.
    fn load_for_switch(
        &self,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>>;

    fn load_switch_step(
        &self,
        _job: i64,
        _step: &'static str,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        self.load_for_switch(command, timeout)
    }

    fn admit_plan<'a>(
        &'a self,
        profiles: Option<SwitchProfiles<'a>>,
        plan: &'a ApprovedPlan,
        locally_approved: Option<bool>,
    ) -> BackendFuture<'a, Result<SwitchWorkload, &'static str>> {
        if locally_approved != Some(true) {
            return Box::pin(async { Err("unapproved_plan") });
        }
        self.inspect_switch(profiles, Some(&plan.profile.id))
    }
}

enum Resolution {
    TargetReady,
    PreviousReady(String),
    Inactive(String),
}

type Reconciliation = Result<Resolution, &'static str>;

fn database_error(error: Box<dyn std::error::Error + Send + Sync>) -> &'static str {
    eprintln!("switch store error: {error}");
    "database_error"
}

impl Engine {
    pub(super) async fn activate_recoverable(
        &self,
        backend: &dyn SwitchRecovery,
        job: i64,
        target: Plan,
        restart: bool,
    ) -> Result<(), &'static str> {
        let _switch = self.switch.lock().await;
        if self
            .store()
            .and_then(|store| store.switch_admission_held())
            .map_err(database_error)?
        {
            backend.suspend_admission().await?;
        }
        let target_id = &target.profile.id;
        let before = backend.inspect_switch(None, None).await?;
        if restart && before != SwitchWorkload::Ready(target_id.clone()) {
            return Err("restart_profile_changed");
        }
        let previous = match before {
            SwitchWorkload::Ready(active) if &active == target_id && !restart => {
                self.admit_ready(backend, None, target_id).await?;
                return self
                    .store()
                    .and_then(|mut store| store.ready(target_id))
                    .map_err(database_error);
            }
            SwitchWorkload::Ready(active) | SwitchWorkload::Unready(active) => {
                self.plan(&active)
                    .map_err(|_| "active_profile_not_recoverable")?;
                Some(active)
            }
            SwitchWorkload::Inactive => None,
            SwitchWorkload::Starting(_)
            | SwitchWorkload::Deleting
            | SwitchWorkload::DeletingOwned(_) => {
                return Err("externally_managed_or_unhealthy");
            }
        };
        self.preflight(job, &target).await?;
        let mut intent = SwitchIntent {
            job,
            backend: backend.switch_identity(),
            target: target_id.clone(),
            previous,
            failure: None,
        };
        self.store()
            .and_then(|mut store| store.begin_switch(&intent))
            .map_err(database_error)?;
        self.changed();

        let result = async {
            if let Some(previous) = &intent.previous {
                self.phase(job, "draining")?;
                self.unload(&intent, previous).await?;
            }
            self.load_closed(backend, &intent, &target, "activate-target")
                .await?;
            Ok(Resolution::TargetReady)
        }
        .await;
        let result = match result {
            Ok(ready) => Ok(ready),
            Err(error) => {
                self.resolve_failed_attempt(backend, &mut intent, error)
                    .await
            }
        };
        if result
            .as_ref()
            .is_err_and(|code| *code == DRIVER_UNAVAILABLE)
        {
            // Keep the SQLite intent. The driver may be restarting after it
            // performed the requested step but before it returned its reply.
            return Err(DRIVER_UNAVAILABLE);
        }
        self.record_resolution(Some(backend), &intent, result)
            .await
            .map_err(database_error)
    }

    pub(super) async fn resume_switch(&self, mut intent: SwitchIntent) -> store::Result<()> {
        let _switch = self.switch.lock().await;
        let backend = self.backend.switch_recovery();
        let result = match backend {
            Some(backend) if backend.switch_identity() == intent.backend => {
                self.reconcile_switch(backend, &mut intent).await
            }
            Some(_) => Err("switch_recovery_backend_changed"),
            None => Err("switch_recovery_backend_unavailable"),
        };
        if result
            .as_ref()
            .is_err_and(|code| *code == DRIVER_UNAVAILABLE)
        {
            drop(_switch);
            tokio::time::sleep(Duration::from_secs(2)).await;
            return Ok(());
        }
        self.record_job_event(intent.job, "reconciling_switch");
        self.record_resolution(backend, &intent, result).await
    }

    async fn reconcile_switch(
        &self,
        backend: &dyn SwitchRecovery,
        intent: &mut SwitchIntent,
    ) -> Reconciliation {
        backend.suspend_admission().await?;
        let mut state = if backend.can_retry_steps() {
            backend
                .inspect_switch(Some(intent.profiles()), None)
                .await?
        } else {
            wait_for_workload(backend, intent).await?
        };
        if let SwitchWorkload::DeletingOwned(profile) = state {
            self.unload(intent, &profile).await?;
            state = wait_for_workload(backend, intent).await?;
        }
        if backend.can_retry_steps()
            && let (Some(failure), SwitchWorkload::Starting(profile)) = (&intent.failure, &state)
            && intent.previous.as_ref() == Some(profile)
        {
            let previous = self.plan(profile)?;
            match self
                .load_closed(backend, intent, &previous, "activate-previous")
                .await
            {
                Ok(()) => {
                    self.record_job_event(intent.job, "previous_profile_restored");
                    return Ok(Resolution::PreviousReady(failure.clone()));
                }
                Err(DRIVER_UNAVAILABLE) => return Err(DRIVER_UNAVAILABLE),
                Err(error) => {
                    self.record_job_event(intent.job, error);
                    state = wait_for_workload(backend, intent).await?;
                }
            }
        }
        if intent.failure.is_none() {
            match state {
                SwitchWorkload::Ready(ref profile)
                    if profile == &intent.target && self.target_may_have_started(intent)? =>
                {
                    return self.confirm_target(backend, intent).await;
                }
                SwitchWorkload::Inactive | SwitchWorkload::Starting(_) => {
                    if let SwitchWorkload::Starting(ref profile) = state
                        && (!backend.can_retry_steps() || profile != &intent.target)
                    {
                        return self
                            .restore_previous(backend, intent, state, INTERRUPTED.into())
                            .await;
                    }
                    let attempt = async {
                        let target = self.plan(&intent.target)?;
                        if !intent.is_restart() || !self.target_may_have_started(intent)? {
                            self.preflight(intent.job, &target).await?;
                        }
                        self.load_closed(backend, intent, &target, "activate-target")
                            .await
                    }
                    .await;
                    return match attempt {
                        Ok(()) => Ok(Resolution::TargetReady),
                        Err(error) => self.resolve_failed_attempt(backend, intent, error).await,
                    };
                }
                _ => {}
            }
        }
        let failure = intent.failure.clone().unwrap_or_else(|| INTERRUPTED.into());
        self.restore_previous(backend, intent, state, failure).await
    }

    async fn resolve_failed_attempt(
        &self,
        backend: &dyn SwitchRecovery,
        intent: &mut SwitchIntent,
        error: &'static str,
    ) -> Reconciliation {
        backend.suspend_admission().await?;
        if error == DRIVER_UNAVAILABLE {
            return Err(error);
        }
        let state = wait_for_workload(backend, intent).await?;
        if state == SwitchWorkload::Ready(intent.target.clone())
            && self.target_may_have_started(intent)?
        {
            self.record_job_event(intent.job, error);
            return self.confirm_target(backend, intent).await;
        }
        self.restore_previous(backend, intent, state, error.into())
            .await
    }

    async fn restore_previous(
        &self,
        backend: &dyn SwitchRecovery,
        intent: &mut SwitchIntent,
        state: SwitchWorkload,
        failure: String,
    ) -> Reconciliation {
        if intent.failure.is_none() {
            self.store()
                .and_then(|mut store| store.record_switch_failure(intent.job, &failure))
                .map_err(database_error)?;
            intent.failure = Some(failure.clone());
        }
        if let SwitchWorkload::Ready(ref active) = state
            && intent.previous.as_deref() == Some(active)
        {
            self.admit_ready(backend, Some(intent.profiles()), active)
                .await?;
            self.record_job_event(intent.job, "previous_profile_restored");
            return Ok(Resolution::PreviousReady(failure));
        }
        match state {
            SwitchWorkload::Inactive => {}
            SwitchWorkload::Ready(profile)
            | SwitchWorkload::Unready(profile)
            | SwitchWorkload::Starting(profile)
                if intent.profiles().includes(&profile) =>
            {
                let unloaded = self.unload(intent, &profile).await;
                if wait_for_workload(backend, intent).await? != SwitchWorkload::Inactive {
                    unloaded?;
                    return Err("switch_workload_still_present");
                }
            }
            _ => return Err("switch_previous_not_ready"),
        }
        let Some(previous) = &intent.previous else {
            return Ok(Resolution::Inactive(failure));
        };
        let previous = self.plan(previous)?;
        self.record_job_event(intent.job, "restoring_previous_profile");
        if let Err(error) = self
            .load_closed(backend, intent, &previous, "activate-previous")
            .await
        {
            self.record_job_event(intent.job, error);
            backend.suspend_admission().await?;
            if wait_for_workload(backend, intent).await?
                != SwitchWorkload::Ready(previous.profile.id.clone())
            {
                return Err("switch_previous_not_ready");
            }
            self.admit_ready(backend, Some(intent.profiles()), &previous.profile.id)
                .await?;
        }
        self.record_job_event(intent.job, "previous_profile_restored");
        Ok(Resolution::PreviousReady(failure))
    }

    async fn confirm_target(
        &self,
        backend: &dyn SwitchRecovery,
        intent: &SwitchIntent,
    ) -> Reconciliation {
        self.admit_ready(backend, Some(intent.profiles()), &intent.target)
            .await?;
        self.record_job_event(intent.job, "switch_target_verified_after_reconciliation");
        Ok(Resolution::TargetReady)
    }

    async fn load_closed(
        &self,
        backend: &dyn SwitchRecovery,
        intent: &SwitchIntent,
        plan: &Plan,
        step: &'static str,
    ) -> Result<(), &'static str> {
        self.phase(intent.job, "loading")?;
        backend
            .load_switch_step(
                intent.job,
                step,
                Command::Load {
                    profile: plan.profile.clone(),
                    model: Box::new(plan.model.clone()),
                    runtime: Box::new(plan.runtime.clone()),
                },
                Duration::from_secs(1220),
            )
            .await?;
        self.phase(intent.job, "readiness")?;
        self.admit_ready(backend, Some(intent.profiles()), &plan.profile.id)
            .await?;
        Ok(())
    }

    async fn admit_ready(
        &self,
        backend: &dyn SwitchRecovery,
        profiles: Option<SwitchProfiles<'_>>,
        expected: &str,
    ) -> Result<(), &'static str> {
        let plan = self.plan(expected)?;
        let locally_approved =
            self.backend
                .profile_approved(&plan.model, &plan.runtime, &plan.profile);
        if backend
            .admit_plan(profiles, &plan.approval(), locally_approved)
            .await?
            != SwitchWorkload::Ready(expected.into())
        {
            return Err("switch_identity_not_verified");
        }
        Ok(())
    }

    async fn unload(&self, intent: &SwitchIntent, profile: &str) -> Result<(), &'static str> {
        // A previous Stop may already be journaled when a reply is lost.
        let step = if intent.previous.as_deref() == Some(profile)
            && (!intent.is_restart() || !self.target_may_have_started(intent)?)
        {
            "stop-previous"
        } else {
            "stop-failed-target"
        };
        self.call(
            intent.job,
            step,
            Command::Unload {
                profile: profile.into(),
            },
            75,
        )
        .await
    }

    fn target_may_have_started(&self, intent: &SwitchIntent) -> Result<bool, &'static str> {
        // A restart reuses the profile ID. The durable loading phase is recorded
        // only after the old workload has been removed, so old readiness alone
        // cannot complete an interrupted restart.
        if !intent.is_restart() {
            return Ok(true);
        }
        self.store()
            .and_then(|store| store.activation_started(intent.job))
            .map_err(database_error)
    }

    async fn record_resolution(
        &self,
        backend: Option<&dyn SwitchRecovery>,
        intent: &SwitchIntent,
        result: Reconciliation,
    ) -> store::Result<()> {
        let failure;
        let (profile, error, fenced) = match result {
            Ok(Resolution::TargetReady) => (Some(intent.target.as_str()), None, false),
            Ok(Resolution::PreviousReady(code)) => {
                let error = if code == INTERRUPTED {
                    "interrupted_switch_previous_restored"
                } else {
                    failure = code;
                    failure.as_str()
                };
                (intent.previous.as_deref(), Some(error), false)
            }
            Ok(Resolution::Inactive(code)) => {
                failure = code;
                (None, Some(failure.as_str()), false)
            }
            Err(detail) => {
                self.record_job_event(intent.job, detail);
                if let Some(backend) = backend
                    && let Err(error) = backend.suspend_admission().await
                {
                    self.record_job_event(intent.job, error);
                }
                (None, Some(INSPECT_BACKEND), true)
            }
        };
        self.store()?
            .complete_switch(intent, profile, error, fenced)?;
        self.changed();
        Ok(())
    }
}

async fn wait_for_workload(
    backend: &dyn SwitchRecovery,
    intent: &SwitchIntent,
) -> Result<SwitchWorkload, &'static str> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(200);
    loop {
        let observed = tokio::time::timeout_at(
            deadline + Duration::from_secs(30),
            backend.inspect_switch(Some(intent.profiles()), None),
        )
        .await
        .map_err(|_| "switch_recovery_readiness_timeout")??;
        let expired = tokio::time::Instant::now() >= deadline;
        match observed {
            SwitchWorkload::Starting(profile) if expired => {
                return Ok(SwitchWorkload::Unready(profile));
            }
            SwitchWorkload::Deleting | SwitchWorkload::DeletingOwned(_) if expired => {
                return Err("switch_recovery_deletion_pending");
            }
            SwitchWorkload::Starting(_)
            | SwitchWorkload::Deleting
            | SwitchWorkload::DeletingOwned(_) => {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            state => return Ok(state),
        }
    }
}
