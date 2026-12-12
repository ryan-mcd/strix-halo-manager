//! Render the existing approved Kubernetes templates without accessing the cluster.
#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Read};
use strix_manager::{
    kube_import::{ImportJobConfig, WorkerAction, import_job},
    kubernetes::{WorkloadConfig, workload},
    orchestration::{ApprovalPolicy, ApprovedPlan},
    store,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    workload: WorkloadConfig,
    import: ImportJobConfig,
    plans: Vec<ApprovedPlan>,
}

#[derive(Serialize)]
struct Templates {
    plan: ApprovedPlan,
    deployment: Value,
    service: Value,
    claim: Option<Value>,
    runtime_config: Option<Value>,
    import: Value,
    verify: Value,
    delete: Value,
}

fn main() -> store::Result<()> {
    let mut raw = Vec::new();
    io::stdin()
        .lock()
        .take(1024 * 1024 + 1)
        .read_to_end(&mut raw)?;
    if raw.len() > 1024 * 1024 {
        return Err("Kubernetes approval configuration exceeds size limit".into());
    }
    let config: Configuration = serde_json::from_slice(&raw)?;
    let policy = ApprovalPolicy::new(config.plans.clone())?;
    let mut templates = Vec::with_capacity(config.plans.len());
    for plan in config.plans {
        let objects = workload(&policy, &plan, &config.workload)?;
        let mut worker = config.import.clone();
        worker.action = WorkerAction::Import;
        let import = import_job(&policy, &plan, &config.workload, &worker)?;
        worker.action = WorkerAction::Verify;
        let verify = import_job(&policy, &plan, &config.workload, &worker)?;
        worker.action = WorkerAction::Delete;
        let delete = import_job(&policy, &plan, &config.workload, &worker)?;
        templates.push(Templates {
            plan,
            deployment: objects.deployment,
            service: objects.service,
            claim: objects.pvc,
            runtime_config: objects.config_map,
            import,
            verify,
            delete,
        });
    }
    serde_json::to_writer(io::stdout().lock(), &templates)?;
    Ok(())
}
