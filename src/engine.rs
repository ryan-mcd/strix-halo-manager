use crate::{
    domain::{self, Action, Adapter, Model, Profile, Runtime},
    host::{Client, Command},
    now,
    orchestration::ApprovedPlan,
    store::{self, Job, Store},
    telemetry::{self, Benchmark, BenchmarkReading, Sample},
};
use serde::Deserialize;
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::{Notify, watch};

mod switch_recovery;
pub use switch_recovery::{SwitchProfiles, SwitchRecovery, SwitchWorkload};
pub const DRIVER_UNAVAILABLE: &str = "driver_unavailable";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub models: Vec<Model>,
    pub runtimes: Vec<Runtime>,
    #[serde(default)]
    pub tuning_profiles: Vec<Profile>,
}

#[derive(Clone)]
struct Plan {
    profile: Profile,
    model: Model,
    runtime: Runtime,
}

impl Plan {
    fn approval(&self) -> ApprovedPlan {
        ApprovedPlan {
            profile: self.profile.clone(),
            model: self.model.clone(),
            runtime: self.runtime.clone(),
        }
    }
}

#[derive(Clone)]
pub struct Engine {
    store: Arc<Mutex<Store>>,
    backend: Arc<dyn Orchestrator>,
    installed: Arc<Vec<Runtime>>,
    tuning_profiles: Arc<Vec<Profile>>,
    switch: Arc<tokio::sync::Mutex<()>>,
    catalog_writes: Arc<tokio::sync::Mutex<()>>,
    pub notice: Arc<Notify>,
    pub version: watch::Sender<u64>,
}

pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Lifecycle boundary used by the job engine. Implementations must independently
/// enforce their administrator-approved configuration and report actual state.
pub trait Orchestrator: Send + Sync {
    fn simulated(&self) -> bool;
    fn switch_recovery(&self) -> Option<&dyn SwitchRecovery> {
        None
    }
    fn hub_discovery_enabled(&self) -> bool {
        false
    }
    fn model_deletion_enabled(&self) -> bool {
        false
    }
    fn delete_model_for_job(
        &self,
        _job: i64,
        _model: Model,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async { Err("model_deletion_unavailable") })
    }
    fn hub_search(
        &self,
        _repo: String,
    ) -> BackendFuture<'_, Result<crate::hub::GgufRepository, &'static str>> {
        Box::pin(async { Err("hub_discovery_unavailable") })
    }
    fn hub_add(
        &self,
        _repo: String,
        _commit: String,
        _path: String,
    ) -> BackendFuture<'_, Result<crate::orchestration::ApprovedPlan, &'static str>> {
        Box::pin(async { Err("hub_discovery_unavailable") })
    }
    /// The legacy backend cannot determine profile approval locally.
    fn profile_approved(
        &self,
        _model: &Model,
        _runtime: &Runtime,
        _profile: &Profile,
    ) -> Option<bool> {
        None
    }
    fn preview_approval(&self, plan: ApprovedPlan) -> BackendFuture<'_, Option<bool>> {
        Box::pin(async move { self.profile_approved(&plan.model, &plan.runtime, &plan.profile) })
    }
    fn register_runtime_plan(
        &self,
        _plan: ApprovedPlan,
        _preview_only: bool,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async { Err("runtime_setup_unavailable") })
    }
    fn observe(&self) -> BackendFuture<'_, Sample>;
    fn import<'a>(
        &'a self,
        model: Model,
        cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>>;
    fn import_for_job<'a>(
        &'a self,
        _job: i64,
        model: Model,
        cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>> {
        self.import(model, cancelled)
    }
    fn call(
        &self,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>>;
    fn call_for_job(
        &self,
        _job: i64,
        _step: &'static str,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        self.call(command, timeout)
    }
    fn benchmark(
        &self,
        profile: String,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>>;
    fn benchmark_for_plan(
        &self,
        plan: ApprovedPlan,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
        self.benchmark(plan.profile.id)
    }
}

struct HostBackend(Client);

struct DemoBackend {
    root: PathBuf,
    running: Mutex<Option<(String, i64)>>,
}

impl Orchestrator for HostBackend {
    fn simulated(&self) -> bool {
        false
    }

    fn observe(&self) -> BackendFuture<'_, Sample> {
        Box::pin(async move {
            self.0
                .call(Command::Observe, Duration::from_secs(8))
                .await
                .ok()
                .and_then(|reply| reply.sample)
                .unwrap_or_else(|| Sample {
                    timestamp: now(),
                    backend_status: "unavailable".into(),
                    ..Sample::default()
                })
        })
    }

    fn import<'a>(
        &'a self,
        model: Model,
        cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>> {
        Box::pin(async move {
            match self.0.import(model, cancelled).await?.error.as_deref() {
                None => Ok(()),
                Some("host_import_cancelled") => Err("host_import_cancelled"),
                Some("host_manifest_unapproved") => Err("host_manifest_unapproved"),
                Some("host_busy") => Err("host_busy"),
                Some(_) => Err("host_import_failed"),
            }
        })
    }

    fn call(
        &self,
        command: Command,
        timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            let reply = self.0.call(command, timeout).await?;
            if let Some(error) = reply.error {
                return Err(match error.as_str() {
                    "host_busy" => "host_busy",
                    "host_manifest_unapproved" => "host_manifest_unapproved",
                    "host_profile_unapproved" => "host_profile_unapproved",
                    "host_import_failed" => "host_import_failed",
                    "host_preflight_failed" => "host_preflight_failed",
                    "host_load_failed" => "host_load_failed",
                    "host_drain_failed_or_external_change" => {
                        "host_drain_failed_or_external_change"
                    }
                    _ => "host_error",
                });
            }
            Ok(())
        })
    }

    fn benchmark(
        &self,
        profile: String,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
        Box::pin(async move {
            self.0
                .call(Command::Benchmark { profile }, Duration::from_secs(140))
                .await?
                .benchmark
                .ok_or("benchmark_failed_or_busy")
        })
    }
}

impl Orchestrator for DemoBackend {
    fn simulated(&self) -> bool {
        true
    }

    fn observe(&self) -> BackendFuture<'_, Sample> {
        Box::pin(async move {
            let active = self.running.lock().ok().and_then(|active| active.clone());
            Sample {
                timestamp: now(),
                observed: true,
                simulated: true,
                active_profile: active.as_ref().map(|(profile, _)| profile.clone()),
                backend_status: if active.is_some() {
                    "ready"
                } else {
                    "inactive"
                }
                .into(),
                uptime_seconds: active
                    .as_ref()
                    .map(|(_, at)| now().saturating_sub(*at) as u64),
                active_requests: active.as_ref().map(|_| 0),
                queued_requests: active.as_ref().map(|_| 0),
                disk_available_bytes: disk_space(&self.root),
                ..Sample::default()
            }
        })
    }

    fn import<'a>(
        &'a self,
        model: Model,
        cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>> {
        Box::pin(async move {
            tokio::select! {
                biased;
                () = cancelled => return Err("host_import_cancelled"),
                () = tokio::time::sleep(Duration::from_millis(700)) => {}
            }
            let root = self.root.clone();
            tokio::task::spawn_blocking(move || import_fixture(&root, &model))
                .await
                .map_err(|_| "fixture_error")?
        })
    }

    fn call(
        &self,
        command: Command,
        _timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            match command {
                Command::Import { .. } => unreachable!(),
                Command::Preflight { .. } => Ok(()),
                Command::Unload { profile } => {
                    let mut running = self.running.lock().map_err(|_| "fixture_error")?;
                    if running.as_ref().is_none_or(|(id, _)| id != &profile) {
                        return Err("host_drain_failed_or_external_change");
                    }
                    running.take();
                    Ok(())
                }
                Command::Load { profile, .. } => {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                    if profile.alias == "fixture-failure" {
                        return Err("host_load_failed");
                    }
                    let mut running = self.running.lock().map_err(|_| "fixture_error")?;
                    if running.is_some() {
                        return Err("host_busy");
                    }
                    *running = Some((profile.id, now()));
                    Ok(())
                }
                Command::Observe | Command::Benchmark { .. } => unreachable!(),
            }
        })
    }

    fn benchmark(
        &self,
        _profile: String,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
        Box::pin(async {
            Ok(BenchmarkReading {
                prompt_tokens: Some(128),
                output_tokens: Some(100),
                prefill_tokens_per_second: Some(512.0),
                decode_tokens_per_second: Some(10.26),
                ttft_ms: Some(250.0),
                elapsed_ms: 10_000.0,
                runtime_memory_bytes: Some(32 * 1024 * 1024),
                power_samples: vec![(0.0, 50.0), (10.0, 50.0)],
            })
        })
    }
}

impl Engine {
    pub fn hub_discovery_enabled(&self) -> bool {
        self.backend.hub_discovery_enabled()
    }
    pub fn model_deletion_enabled(&self) -> bool {
        self.backend.model_deletion_enabled()
    }
    pub async fn hub_search(
        &self,
        repo: String,
    ) -> Result<crate::hub::GgufRepository, &'static str> {
        self.backend.hub_search(repo).await
    }

    pub async fn hub_add(
        &self,
        repo: String,
        commit: String,
        path: String,
    ) -> Result<crate::orchestration::ApprovedPlan, &'static str> {
        let _edit = self.catalog_edit().await;
        let plan = self.backend.hub_add(repo, commit, path).await?;
        let mut store = self.store().map_err(|_| "database_error")?;
        if store
            .model_deletion_pending(&plan.model.reference)
            .map_err(|_| "database_error")?
        {
            return Err("model_deleting");
        }
        if !store
            .save_model(&plan.model)
            .map_err(|_| "database_error")?
            || !store
                .save_profile(&plan.profile)
                .map_err(|_| "database_error")?
        {
            return Err("immutable_revision");
        }
        drop(store);
        self.changed();
        Ok(plan)
    }
    pub fn new(
        store: Store,
        client: Option<Client>,
        state_dir: &Path,
        catalog: Catalog,
    ) -> store::Result<Self> {
        let backend: Arc<dyn Orchestrator> = match client {
            Some(client) => Arc::new(HostBackend(client)),
            None => {
                let root = state_dir.join("fixture-artifacts");
                std::fs::create_dir_all(&root)?;
                Arc::new(DemoBackend {
                    root,
                    running: Mutex::new(None),
                })
            }
        };
        Self::with_backend(store, backend, catalog)
    }

    pub fn with_backend(
        store: Store,
        backend: Arc<dyn Orchestrator>,
        catalog: Catalog,
    ) -> store::Result<Self> {
        let mut tuning_ids = std::collections::BTreeSet::new();
        if catalog.tuning_profiles.len() > 64 {
            return Err("too many configured tuning profiles".into());
        }
        for profile in &catalog.tuning_profiles {
            let model = catalog
                .models
                .iter()
                .find(|model| model.reference == profile.model);
            let runtime = catalog
                .runtimes
                .iter()
                .find(|runtime| runtime.reference == profile.runtime);
            if !tuning_ids.insert(&profile.id)
                || model.zip(runtime).is_none_or(|(model, runtime)| {
                    domain::preview(model, runtime, profile, false).is_err()
                })
            {
                return Err("invalid or conflicting configured tuning profile".into());
            }
        }
        let (version, _) = watch::channel(0);
        let engine = Self {
            store: Arc::new(Mutex::new(store)),
            backend,
            installed: Arc::new(catalog.runtimes),
            tuning_profiles: Arc::new(catalog.tuning_profiles),
            switch: Arc::new(tokio::sync::Mutex::new(())),
            catalog_writes: Arc::new(tokio::sync::Mutex::new(())),
            notice: Arc::new(Notify::new()),
            version,
        };
        let mut db = engine.store()?;
        for model in catalog.models {
            if !model.valid() || !db.seed_model(&model)? {
                return Err("invalid or conflicting configured model".into());
            }
        }
        for runtime in engine.installed.iter() {
            if !runtime.valid() || !db.save_runtime(runtime)? {
                return Err("invalid or conflicting configured runtime".into());
            }
        }
        drop(db);
        Ok(engine)
    }

    pub fn store(&self) -> store::Result<MutexGuard<'_, Store>> {
        self.store
            .lock()
            .map_err(|_| "database mutex failed".into())
    }

    pub async fn catalog_edit(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.catalog_writes.lock().await
    }

    pub fn tuning_profiles(&self) -> &[Profile] {
        &self.tuning_profiles
    }

    pub fn changed(&self) {
        self.version
            .send_modify(|current| *current = current.wrapping_add(1));
    }
    pub fn demo(&self) -> bool {
        self.backend.simulated()
    }
    pub fn approved(&self, store: &Store, runtime: &Runtime) -> bool {
        if self.demo() {
            runtime.adapter == Adapter::MockV1 && runtime.image.starts_with("example.invalid/")
        } else {
            runtime.adapter.host_format().is_some()
                && (self.installed.contains(runtime)
                    || store.registered_runtime(runtime).unwrap_or(false))
        }
    }

    pub async fn preview_approval(&self, plan: ApprovedPlan) -> Option<bool> {
        self.backend.preview_approval(plan).await
    }

    pub async fn register_runtime_plan(
        &self,
        plan: ApprovedPlan,
        preview_only: bool,
    ) -> Result<(), &'static str> {
        self.backend.register_runtime_plan(plan, preview_only).await
    }

    fn plan(&self, id: &str) -> Result<Plan, &'static str> {
        let store = self.store().map_err(|_| "database_error")?;
        let profile = store
            .profile(id)
            .map_err(|_| "database_error")?
            .ok_or("profile_missing")?;
        let model = store
            .model(&profile.model)
            .map_err(|_| "database_error")?
            .ok_or("model_missing")?;
        let runtime = store
            .runtime(&profile.runtime)
            .map_err(|_| "database_error")?
            .ok_or("runtime_missing")?;
        if !self.approved(&store, &runtime) {
            return Err("runtime_unapproved");
        }
        if !store
            .imported(&model.reference)
            .map_err(|_| "database_error")?
        {
            return Err("import_required");
        }
        domain::preview(&model, &runtime, &profile, true)?;
        Ok(Plan {
            profile,
            model,
            runtime,
        })
    }

    pub async fn snapshot(&self) -> Sample {
        let _switch = self.switch.lock().await;
        self.observe().await
    }

    async fn observe(&self) -> Sample {
        let held = self
            .store()
            .and_then(|store| store.switch_admission_held())
            .unwrap_or(true);
        if held {
            if let Some(backend) = self.backend.switch_recovery()
                && let Err(error) = backend.suspend_admission().await
            {
                eprintln!("switch admission suspension failed: {error}");
            }
            return Sample {
                timestamp: now(),
                backend_status: "unavailable".into(),
                ..Sample::default()
            };
        }
        self.backend.observe().await
    }

    pub async fn monitor(self) {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous = Sample::default();
        loop {
            interval.tick().await;
            let Ok(_switch) = self.switch.try_lock() else {
                continue;
            };
            let sample = self.observe().await.with_rates(&previous);
            if let Ok(mut store) = self.store() {
                let active_phase = store.jobs().is_ok_and(|jobs| {
                    jobs.iter().any(|job| {
                        matches!(
                            job.phase.as_str(),
                            "preparing" | "draining" | "loading" | "readiness"
                        )
                    })
                });
                if !active_phase && sample.observed {
                    let _ = store.observe(sample.active_profile.as_deref());
                }
                if let Err(error) = store.sample(&sample) {
                    eprintln!("telemetry store error: {error}");
                }
            }
            previous = sample;
            self.changed();
        }
    }

    pub async fn work(self) {
        loop {
            let interrupted = self.store().and_then(|store| store.pending_switch());
            match interrupted {
                Ok(Some(intent)) => {
                    if let Err(error) = self.resume_switch(intent).await {
                        eprintln!("switch recovery store error: {error}");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    eprintln!("switch recovery lookup error: {error}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            }
            let next = self.store().and_then(|mut store| store.claim());
            match next {
                Ok(Some(job)) => {
                    self.changed();
                    let (phase, failure) = match self.execute(&job).await {
                        Ok(()) => ("succeeded", None),
                        Err("host_import_cancelled") => ("cancelled", None),
                        Err(code) => ("failed", Some(code)),
                    };
                    if let Err(error) = self
                        .store()
                        .and_then(|mut store| store.phase(job.id, phase, failure))
                    {
                        eprintln!("job store error: {error}");
                    }
                    self.changed();
                }
                Ok(None) => {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(1), self.notice.notified()).await;
                }
                Err(error) => {
                    eprintln!("job claim error: {error}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    }

    fn phase(&self, job: i64, phase: &str) -> Result<(), &'static str> {
        self.store()
            .and_then(|mut store| store.phase(job, phase, None))
            .map_err(|_| "database_error")?;
        self.changed();
        Ok(())
    }

    fn record_job_event(&self, job: i64, event: &str) {
        if let Err(error) = self
            .store()
            .and_then(|mut store| store.job_event(job, event))
        {
            eprintln!("job log store error: {error}");
        }
    }

    async fn import(&self, job: i64, model: Model) -> Result<(), &'static str> {
        let cancelled = async {
            let mut changes = self.version.subscribe();
            loop {
                if self
                    .store()
                    .and_then(|store| store.cancel_requested(job))
                    .unwrap_or(false)
                {
                    break;
                }
                if changes.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        self.backend
            .import_for_job(job, model, Box::pin(cancelled))
            .await
    }

    async fn delete_model(&self, job: i64, model: &domain::Revision) -> Result<(), &'static str> {
        if !self.model_deletion_enabled() {
            return Err("model_deletion_unavailable");
        }
        let (entry, imported) = {
            let store = self.store().map_err(|_| "database_error")?;
            let Some(entry) = store.model(model).map_err(|_| "database_error")? else {
                return Ok(());
            };
            if store.model_in_use(model).map_err(|_| "database_error")? {
                return Err("model_in_use");
            }
            let imported = store.imported(model).map_err(|_| "database_error")?;
            (entry, imported)
        };
        match self.backend.delete_model_for_job(job, entry).await {
            Ok(()) => {}
            Err("unapproved_model") if !imported => {}
            Err(
                error
                @ ("artifact_delete_cleanup_failed" | "kubernetes_model_delete_worker_failed"),
            ) => {
                self.store()
                    .and_then(|mut store| store.forget_import(model))
                    .map_err(|_| "database_error")?;
                return Err(error);
            }
            Err(error) => return Err(error),
        }
        self.store()
            .and_then(|mut store| store.delete_model(model))
            .map_err(|_| "database_error")
    }

    async fn call(
        &self,
        job: i64,
        step: &'static str,
        command: Command,
        seconds: u64,
    ) -> Result<(), &'static str> {
        self.backend
            .call_for_job(job, step, command, Duration::from_secs(seconds))
            .await
    }

    async fn preflight(&self, job: i64, plan: &Plan) -> Result<(), &'static str> {
        self.call(
            job,
            "preflight",
            Command::Preflight {
                profile: plan.profile.clone(),
                model: Box::new(plan.model.clone()),
                runtime: Box::new(plan.runtime.clone()),
            },
            1220,
        )
        .await
    }

    async fn load(&self, job: i64, plan: &Plan) -> Result<(), &'static str> {
        self.phase(job, "loading")?;
        self.call(
            job,
            "load",
            Command::Load {
                profile: plan.profile.clone(),
                model: Box::new(plan.model.clone()),
                runtime: Box::new(plan.runtime.clone()),
            },
            1220,
        )
        .await?;
        self.phase(job, "readiness")?;
        for _ in 0..90 {
            let sample = self.snapshot().await;
            if sample.backend_status == "ready"
                && sample.active_profile.as_deref() == Some(&plan.profile.id)
            {
                return Ok(());
            }
            if matches!(
                sample.backend_status.as_str(),
                "failed" | "external_or_unapproved"
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Err("readiness_identity_failed")
    }

    async fn activate(&self, job: i64, target: Plan, restart: bool) -> Result<(), &'static str> {
        if let Some(backend) = self.backend.switch_recovery() {
            return self
                .activate_recoverable(backend, job, target, restart)
                .await;
        }
        let before = self.snapshot().await;
        if !before.observed {
            return Err("host_unavailable");
        }
        let target_ready = before.backend_status == "ready"
            && before.active_profile.as_deref() == Some(&target.profile.id);
        if restart && !target_ready {
            return Err("restart_profile_changed");
        }
        if !restart && target_ready {
            return self
                .store()
                .and_then(|mut store| store.ready(&target.profile.id))
                .map_err(|_| "database_error");
        }
        let previous = match before.active_profile.as_deref() {
            Some(id) => Some(
                self.plan(id)
                    .map_err(|_| "active_profile_not_recoverable")?,
            ),
            None if before.backend_status == "inactive" => None,
            None => return Err("externally_managed_or_unhealthy"),
        };
        self.preflight(job, &target).await?;
        self.store()
            .and_then(|mut store| store.desire(Some(&target.profile.id)))
            .map_err(|_| "database_error")?;
        if let Some(plan) = &previous {
            self.phase(job, "draining")?;
            if let Err(code) = self
                .call(
                    job,
                    "stop-previous",
                    Command::Unload {
                        profile: plan.profile.id.clone(),
                    },
                    75,
                )
                .await
            {
                let observed = self.snapshot().await;
                self.store()
                    .and_then(|mut store| {
                        store.failed_switch(observed.active_profile.as_deref(), code)
                    })
                    .map_err(|_| "database_error")?;
                return Err(code);
            }
        }
        match self.load(job, &target).await {
            Ok(()) => self
                .store()
                .and_then(|mut store| store.ready(&target.profile.id))
                .map_err(|_| "database_error"),
            Err(code) => {
                self.record_job_event(job, code);
                let observed = self.snapshot().await;
                let mut restored = if observed.backend_status == "ready" {
                    observed.active_profile
                } else {
                    None
                };
                if restored.is_none()
                    && matches!(
                        observed.backend_status.as_str(),
                        "inactive" | "failed" | "loading"
                    )
                {
                    if observed.backend_status != "inactive" {
                        let _ = self
                            .call(
                                job,
                                "stop-failed-target",
                                Command::Unload {
                                    profile: target.profile.id.clone(),
                                },
                                75,
                            )
                            .await;
                    }
                    if let Some(plan) = &previous {
                        self.record_job_event(job, "restoring_previous_profile");
                        let event = match self.load(job, plan).await {
                            Ok(()) => {
                                restored = Some(plan.profile.id.clone());
                                "previous_profile_restored"
                            }
                            Err(error) => error,
                        };
                        self.record_job_event(job, event);
                    }
                }
                let outcome = if previous
                    .as_ref()
                    .is_some_and(|plan| restored.as_deref() != Some(&plan.profile.id))
                {
                    "rollback_failed_inspect_host"
                } else {
                    code
                };
                self.store()
                    .and_then(|mut store| store.failed_switch(restored.as_deref(), outcome))
                    .map_err(|_| "database_error")?;
                Err(outcome)
            }
        }
    }

    async fn execute(&self, job: &Job) -> Result<(), &'static str> {
        if !matches!(job.action, Action::Activate { .. })
            && self
                .store()
                .and_then(|store| store.switch_admission_held())
                .map_err(|_| "database_error")?
        {
            return Err(switch_recovery::INSPECT_BACKEND);
        }
        match &job.action {
            Action::Import { model } => {
                let entry = self
                    .store()
                    .and_then(|store| store.model(model))
                    .map_err(|_| "database_error")?
                    .ok_or("model_missing")?;
                self.import(job.id, entry).await?;
                self.store()
                    .and_then(|mut store| store.mark_imported(model))
                    .map_err(|_| "database_error")
            }
            Action::DeleteModel { model } => self.delete_model(job.id, model).await,
            Action::Stage { profile } => {
                let _switch = self.switch.lock().await;
                self.preflight(job.id, &self.plan(profile)?).await
            }
            Action::Activate { profile } => self.activate(job.id, self.plan(profile)?, false).await,
            Action::Restart { profile } => self.activate(job.id, self.plan(profile)?, true).await,
            Action::Rollback => {
                let deployment = self
                    .store()
                    .and_then(|store| store.deployment())
                    .map_err(|_| "database_error")?;
                let sample = self.snapshot().await;
                let target = if sample.active_profile == deployment.last_good {
                    deployment.previous_good
                } else {
                    deployment.last_good
                };
                self.activate(
                    job.id,
                    self.plan(&target.ok_or("rollback_unavailable")?)?,
                    false,
                )
                .await
            }
            Action::Stop => {
                let _switch = self.switch.lock().await;
                let sample = self.observe().await;
                if !sample.observed {
                    if sample.backend_status == DRIVER_UNAVAILABLE {
                        return Err(DRIVER_UNAVAILABLE);
                    }
                    return Err("host_unavailable");
                }
                if let Some(profile) = sample.active_profile {
                    self.phase(job.id, "draining")?;
                    self.call(job.id, "stop", Command::Unload { profile }, 75)
                        .await?;
                } else if sample.backend_status != "inactive" {
                    return Err("externally_managed_or_unhealthy");
                }
                self.store()
                    .and_then(|mut store| {
                        store.desire(None)?;
                        store.observe(None)
                    })
                    .map_err(|_| "database_error")
            }
            Action::Benchmark => {
                let _switch = self.switch.lock().await;
                let observed = self.observe().await;
                let plan =
                    self.plan(&observed.active_profile.ok_or("serving_profile_required")?)?;
                let simulated = self.demo();
                let reading = self.backend.benchmark_for_plan(plan.approval()).await?;
                let seconds = reading.elapsed_ms / 1000.0;
                let energy = telemetry::integrate(
                    &reading.power_samples,
                    0.0,
                    seconds,
                    if simulated { 10.0 } else { 1.5 },
                    reading.output_tokens.unwrap_or_default(),
                );
                let measurement = Benchmark {
                    profile: plan.profile.id,
                    model_revision: plan.model.reference.key(),
                    artifact_digests: plan
                        .model
                        .files
                        .iter()
                        .map(|file| file.digest.clone())
                        .collect(),
                    runtime_image: plan.runtime.image,
                    tokenizer: plan.model.tokenizer,
                    simulated,
                    workload: match plan.runtime.adapter {
                        Adapter::MockV1 => "fixture-power-v1",
                        Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1 => "llama-chat-v1",
                        _ => "openai-chat-v1",
                    }
                    .into(),
                    timestamp: now(),
                    concurrency: 1,
                    warm: true,
                    context: plan.profile.settings["context"],
                    prompt_tokens: reading.prompt_tokens,
                    output_tokens: reading.output_tokens,
                    prefill_tokens_per_second: reading.prefill_tokens_per_second,
                    decode_tokens_per_second: reading.decode_tokens_per_second,
                    ttft_ms: reading.ttft_ms,
                    elapsed_ms: Some(reading.elapsed_ms),
                    runtime_memory_bytes: reading.runtime_memory_bytes,
                    avg_soc_watts: energy
                        .as_ref()
                        .filter(|energy| energy.coverage >= 1.0)
                        .map(|energy| energy.joules / seconds),
                    energy,
                };
                self.store()
                    .and_then(|mut store| store.add_benchmark(job.id, &measurement))
                    .map_err(|_| "database_error")
            }
        }
    }
}

fn disk_space(root: &Path) -> Option<u64> {
    let info = nix::sys::statvfs::statvfs(root).ok()?;
    u128::from(info.blocks_available())
        .checked_mul(u128::from(info.fragment_size()))?
        .try_into()
        .ok()
}

fn import_fixture(root: &Path, model: &Model) -> Result<(), &'static str> {
    use sha2::{Digest, Sha256};
    const FIXTURE: &[u8] = include_bytes!("../fixtures/model.bin");
    if !model.valid()
        || model.format != domain::Format::Fixture
        || model.source != domain::Source::Offline
        || model.files.len() != 1
        || model.files[0].bytes != FIXTURE.len() as u64
        || model.files[0].digest != hex::encode(Sha256::digest(FIXTURE))
    {
        return Err("fixture_hash_or_size_mismatch");
    }
    let final_path = root.join(&model.files[0].digest);
    if final_path.exists() {
        if std::fs::read(&final_path).ok().as_deref() == Some(FIXTURE) {
            return Ok(());
        }
        return Err("fixture_hash_or_size_mismatch");
    }
    use std::io::Write;
    let temp = root.join(crate::random().map_err(|_| "fixture_error")?);
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(FIXTURE)?;
        file.sync_all()?;
        std::fs::rename(&temp, &final_path)?;
        std::fs::File::open(root)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(|_| "fixture_storage_failed")
}

#[cfg(test)]
pub(crate) mod lifecycle_contract {
    use super::Engine;
    use crate::{
        domain::{Action, Revision},
        store::Enqueue,
    };
    use std::time::Duration;

    /// Roll back an already successful switch and observe the previous profile.
    pub async fn rollback_to(engine: &Engine, previous: &str) {
        let Enqueue::Accepted(id) = engine
            .store()
            .unwrap()
            .enqueue("contract-rollback", &Action::Rollback)
            .unwrap()
        else {
            panic!("contract rollback was not accepted")
        };
        engine.notice.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                let record = engine.store().unwrap().job_log(id).unwrap().unwrap().0;
                if ["succeeded", "failed", "cancelled"].contains(&record.phase.as_str()) {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("contract rollback timed out");
        assert_eq!(result.phase, "succeeded", "{:?}", result.error);
        let sample = engine.snapshot().await;
        assert_eq!(sample.backend_status, "ready");
        assert_eq!(sample.active_profile.as_deref(), Some(previous));
    }

    /// Each fixture injects a backend failure after the previous profile is ready.
    pub async fn failed_switch_restores(
        engine: &Engine,
        previous: &str,
        target: &str,
        expected_error: &str,
    ) {
        let Enqueue::Accepted(id) = engine
            .store()
            .unwrap()
            .enqueue(
                "contract-failed-switch",
                &Action::Activate {
                    profile: target.into(),
                },
            )
            .unwrap()
        else {
            panic!("contract switch was not accepted")
        };
        engine.notice.notify_one();
        let (result, events) = tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                let result = engine.store().unwrap().job_log(id).unwrap().unwrap();
                if ["succeeded", "failed", "cancelled"].contains(&result.0.phase.as_str()) {
                    break result;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("contract switch timed out");
        assert_eq!(result.phase, "failed");
        assert_eq!(result.error.as_deref(), Some(expected_error));
        assert!(
            events
                .iter()
                .any(|event| event.event == "previous_profile_restored")
        );
        let sample = engine.snapshot().await;
        assert_eq!(sample.backend_status, "ready");
        assert_eq!(sample.active_profile.as_deref(), Some(previous));
    }

    /// Run against an inactive backend with an approved model and profile.
    pub async fn exercise(engine: &Engine, profile: &str, model: &Revision) {
        async fn job(engine: &Engine, key: &str, action: Action) {
            let Enqueue::Accepted(id) = engine.store().unwrap().enqueue(key, &action).unwrap()
            else {
                panic!("contract job was not accepted: {key}")
            };
            assert!(
                matches!(engine.store().unwrap().enqueue(key, &action).unwrap(), Enqueue::Accepted(replayed) if replayed == id)
            );
            engine.notice.notify_one();
            let result = tokio::time::timeout(Duration::from_secs(40), async {
                loop {
                    let record = engine.store().unwrap().job_log(id).unwrap().unwrap().0;
                    if ["succeeded", "failed", "cancelled"].contains(&record.phase.as_str()) {
                        break record;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("contract job timed out");
            assert_eq!(result.phase, "succeeded", "{key}: {:?}", result.error);
        }

        assert_eq!(engine.snapshot().await.backend_status, "inactive");
        job(
            engine,
            "contract-import",
            Action::Import {
                model: model.clone(),
            },
        )
        .await;
        job(
            engine,
            "contract-stage",
            Action::Stage {
                profile: profile.into(),
            },
        )
        .await;
        assert_eq!(engine.snapshot().await.backend_status, "inactive");
        let previous_benchmarks = engine.store().unwrap().benchmarks().unwrap().len();
        job(
            engine,
            "contract-activate",
            Action::Activate {
                profile: profile.into(),
            },
        )
        .await;
        let sample = engine.snapshot().await;
        assert_eq!(sample.backend_status, "ready");
        assert_eq!(sample.active_profile.as_deref(), Some(profile));
        job(engine, "contract-benchmark", Action::Benchmark).await;
        let benchmarks = engine.store().unwrap().benchmarks().unwrap();
        assert_eq!(benchmarks.len(), previous_benchmarks + 1);
        assert_eq!(benchmarks[0].output_tokens, Some(7));
        job(engine, "contract-stop", Action::Stop).await;
        let sample = engine.snapshot().await;
        assert_eq!(sample.backend_status, "inactive");
        assert!(sample.active_profile.is_none());
    }
}

#[cfg(test)]
mod backend_contract_tests {
    use super::{BackendFuture, Catalog, Engine, Orchestrator};
    use crate::{
        domain::{Action, Model, Profile},
        host::Command,
        store::Store,
        telemetry::{BenchmarkReading, Sample},
    };
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
        time::Duration,
    };

    #[derive(Default)]
    struct FixtureBackend {
        active: Mutex<Option<String>>,
        calls: Mutex<Vec<String>>,
    }

    impl Orchestrator for FixtureBackend {
        fn simulated(&self) -> bool {
            true
        }
        fn observe(&self) -> BackendFuture<'_, Sample> {
            Box::pin(async move {
                let active = self.active.lock().unwrap().clone();
                Sample {
                    observed: true,
                    active_profile: active.clone(),
                    backend_status: if active.is_some() {
                        "ready"
                    } else {
                        "inactive"
                    }
                    .into(),
                    ..Sample::default()
                }
            })
        }
        fn import<'a>(
            &'a self,
            _model: Model,
            _cancelled: BackendFuture<'a, ()>,
        ) -> BackendFuture<'a, Result<(), &'static str>> {
            Box::pin(async { Ok(()) })
        }
        fn call(
            &self,
            command: Command,
            _timeout: Duration,
        ) -> BackendFuture<'_, Result<(), &'static str>> {
            Box::pin(async move {
                match command {
                    Command::Preflight { profile, .. } => self
                        .calls
                        .lock()
                        .unwrap()
                        .push(format!("preflight:{}", profile.id)),
                    Command::Unload { profile } => {
                        self.calls.lock().unwrap().push(format!("unload:{profile}"));
                        let mut active = self.active.lock().unwrap();
                        if active.as_deref() != Some(profile.as_str()) {
                            return Err("host_drain_failed_or_external_change");
                        }
                        *active = None;
                    }
                    Command::Load { profile, .. } => {
                        self.calls
                            .lock()
                            .unwrap()
                            .push(format!("load:{}", profile.id));
                        if profile.id == "broken" {
                            return Err("host_load_failed");
                        }
                        let mut active = self.active.lock().unwrap();
                        if active.is_some() {
                            return Err("host_busy");
                        }
                        *active = Some(profile.id);
                    }
                    _ => unreachable!(),
                }
                Ok(())
            })
        }
        fn benchmark(
            &self,
            _profile: String,
        ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
            Box::pin(async { Err("benchmark_failed_or_busy") })
        }
    }

    #[tokio::test]
    async fn injected_backend_uses_shared_switch_and_rollback_flow() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("strix-engine-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let model = catalog.models[0].clone();
        let runtime = catalog.runtimes[0].clone();
        let profile = |id: &str| Profile {
            schema: 1,
            id: id.into(),
            model: model.reference.clone(),
            runtime: runtime.reference.clone(),
            alias: id.into(),
            settings: runtime
                .parameters
                .iter()
                .map(|(name, value)| (name.clone(), value.default))
                .collect(),
        };
        let backend = Arc::new(FixtureBackend::default());
        let engine = Engine::with_backend(
            Store::open(&root.join("state.sqlite"), true).unwrap(),
            backend.clone(),
            catalog,
        )
        .unwrap();
        {
            let mut store = engine.store().unwrap();
            store.save_profile(&profile("good")).unwrap();
            store.save_profile(&profile("broken")).unwrap();
            store.mark_imported(&model.reference).unwrap();
            store
                .enqueue(
                    "first",
                    &Action::Activate {
                        profile: "good".into(),
                    },
                )
                .unwrap();
        }
        let first = engine.store().unwrap().claim().unwrap().unwrap();
        assert_eq!(engine.execute(&first).await, Ok(()));
        engine
            .store()
            .unwrap()
            .phase(first.id, "succeeded", None)
            .unwrap();
        engine
            .store()
            .unwrap()
            .enqueue(
                "restart",
                &Action::Restart {
                    profile: "good".into(),
                },
            )
            .unwrap();
        let restart = engine.store().unwrap().claim().unwrap().unwrap();
        assert_eq!(engine.execute(&restart).await, Ok(()));
        engine
            .store()
            .unwrap()
            .phase(restart.id, "succeeded", None)
            .unwrap();
        engine
            .store()
            .unwrap()
            .enqueue(
                "second",
                &Action::Activate {
                    profile: "broken".into(),
                },
            )
            .unwrap();
        let second = engine.store().unwrap().claim().unwrap().unwrap();
        assert_eq!(engine.execute(&second).await, Err("host_load_failed"));
        assert_eq!(backend.active.lock().unwrap().as_deref(), Some("good"));
        assert_eq!(
            *backend.calls.lock().unwrap(),
            [
                "preflight:good",
                "load:good",
                "preflight:good",
                "unload:good",
                "load:good",
                "preflight:broken",
                "unload:good",
                "load:broken",
                "load:good"
            ]
        );
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }
}
