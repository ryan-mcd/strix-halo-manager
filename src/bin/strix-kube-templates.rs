//! Render the existing approved Kubernetes templates without accessing the cluster.
#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Read};
use strix_manager::{
    kube_import::{
        ImportJobConfig, WorkerAction, annotate_operator_plan, import_job, operator_import_job,
    },
    kubernetes::{WorkloadConfig, workload},
    orchestration::{ApprovalPolicy, ApprovedPlan, MAX_OPERATOR_PLAN_BYTES, operator_plan_policy},
    store,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    workload: WorkloadConfig,
    import: ImportJobConfig,
    plans: Vec<ApprovedPlan>,
    #[serde(default)]
    operator_plans: Vec<ApprovedPlan>,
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
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut raw)?;
    if raw.len() > 2 * 1024 * 1024 {
        return Err("Kubernetes approval configuration exceeds size limit".into());
    }
    let config: Configuration = serde_json::from_slice(&raw)?;
    let policy = ApprovalPolicy::new(config.plans.clone())?;
    let templates = if config.operator_plans.is_empty() {
        config
            .plans
            .iter()
            .map(|plan| render(&config, &policy, plan, None))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let mut all = config.plans.clone();
        all.extend(config.operator_plans.iter().cloned());
        ApprovalPolicy::new(all)?;
        let mut templates = Vec::new();
        for plan in &config.operator_plans {
            let policy = operator_plan_policy(plan, &config.plans)?;
            let encoded = serde_json::to_string(plan)?;
            if encoded.len() > MAX_OPERATOR_PLAN_BYTES {
                return Err("operator plan exceeds size limit".into());
            }
            templates.push(render(&config, &policy, plan, Some(&encoded))?);
        }
        templates
    };
    serde_json::to_writer(io::stdout().lock(), &templates)?;
    Ok(())
}

fn render(
    config: &Configuration,
    policy: &ApprovalPolicy,
    plan: &ApprovedPlan,
    encoded: Option<&str>,
) -> Result<Templates, &'static str> {
    let mut objects = workload(policy, plan, &config.workload)?;
    if let Some(encoded) = encoded {
        annotate_operator_plan(&mut objects.deployment, encoded);
        if let Some(runtime) = &mut objects.config_map {
            annotate_operator_plan(runtime, encoded);
        }
    }
    let job = |action| {
        let mut worker = config.import.clone();
        worker.action = action;
        if let Some(encoded) = encoded {
            operator_import_job(policy, plan, &config.workload, &worker, encoded)
        } else {
            import_job(policy, plan, &config.workload, &worker)
        }
    };
    Ok(Templates {
        plan: plan.clone(),
        deployment: objects.deployment,
        service: objects.service,
        claim: objects.pvc,
        runtime_config: objects.config_map,
        import: job(WorkerAction::Import)?,
        verify: job(WorkerAction::Verify)?,
        delete: job(WorkerAction::Delete)?,
    })
}
