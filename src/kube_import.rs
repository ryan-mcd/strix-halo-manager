//! Fixed import Job construction. Independent admission and job lifecycle
//! management are required before this can be used by the console.
use crate::{
    domain::Source,
    kubernetes::WorkloadConfig,
    orchestration::{ApprovalPolicy, ApprovedPlan, KubernetesStorage},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub const OPERATOR_PLAN_ANNOTATION: &str = "strix-manager.io/operator-plan";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkerAction {
    #[default]
    Import,
    Verify,
    Delete,
}

/// Administrator-only settings. The approval ConfigMap and its CA bundle must
/// be protected independently of the manager's Kubernetes service account.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportJobConfig {
    pub image: String,
    pub approval_config_map: String,
    pub offline_source_claim: Option<String>,
    /// Chosen internally by the lifecycle backend, never from configuration.
    #[serde(skip)]
    pub action: WorkerAction,
}

/// Generate a single restricted worker Job for an approved model. No browser
/// input controls its image, service account, paths, volumes or command.
pub fn import_job(
    policy: &ApprovalPolicy,
    plan: &ApprovedPlan,
    workload: &WorkloadConfig,
    config: &ImportJobConfig,
) -> Result<Value, &'static str> {
    policy.authorize(plan)?;
    // Also validate all workload settings and the configured claim.
    crate::kubernetes::workload(policy, plan, workload)?;
    if !crate::domain::image(&config.image)
        || !crate::kubernetes::label(&config.approval_config_map)
    {
        return Err("invalid_kubernetes_import_configuration");
    }
    let claim = match &workload.storage {
        KubernetesStorage::Existing { claim } | KubernetesStorage::Provision { claim, .. } => claim,
    };
    let verify = config.action == WorkerAction::Verify;
    let model_mount = if verify {
        json!({"name":"models","mountPath":"/var/lib/strix-models","readOnly":true})
    } else {
        json!({"name":"models","mountPath":"/var/lib/strix-models"})
    };
    let model_volume = if verify {
        json!({"name":"models","persistentVolumeClaim":{"claimName":claim,"readOnly":true}})
    } else {
        json!({"name":"models","persistentVolumeClaim":{"claimName":claim}})
    };
    let mut mounts = vec![
        model_mount,
        json!({"name":"approval","mountPath":"/run/strix-import","readOnly":true}),
        json!({"name":"tmp","mountPath":"/tmp"}),
    ];
    let mut volumes = vec![
        model_volume,
        json!({"name":"approval","configMap":{"name":config.approval_config_map,"defaultMode":292}}),
        json!({"name":"tmp","emptyDir":{"sizeLimit":"1Gi"}}),
    ];
    if config.action == WorkerAction::Import && matches!(plan.model.source, Source::Offline) {
        let source = config
            .offline_source_claim
            .as_ref()
            .filter(|source| crate::kubernetes::label(source) && *source != claim)
            .ok_or("invalid_kubernetes_import_configuration")?;
        mounts.push(json!({"name":"source","mountPath":"/var/lib/strix-source","readOnly":true}));
        volumes.push(
            json!({"name":"source","persistentVolumeClaim":{"claimName":source,"readOnly":true}}),
        );
    }
    let command = match config.action {
        WorkerAction::Import => "import-worker",
        WorkerAction::Verify => "verify-worker",
        WorkerAction::Delete => "delete-model-worker",
    };
    let labels = json!({"app.kubernetes.io/name":"strix-import", "app.kubernetes.io/instance":workload.installation});
    let name = format!("strix-{}-import", workload.installation);
    // The storage administrator sets the worker's UID on the private store.
    // fsGroup would make a writable local volume group-writable on mount.
    let mut job = json!({"apiVersion":"batch/v1","kind":"Job","metadata":{"name":name,"namespace":workload.namespace,"labels":labels},
        "spec":{"parallelism":1,"completions":1,"backoffLimit":0,"activeDeadlineSeconds":86400,
          "template":{"metadata":{"labels":labels},"spec":{"restartPolicy":"Never","automountServiceAccountToken":false,"enableServiceLinks":false,"serviceAccountName":"strix-inference",
            "securityContext":{"seccompProfile":{"type":"RuntimeDefault"}},
            "containers":[{"name":"import","image":config.image,"imagePullPolicy":"IfNotPresent","command":["/strix-manager"],"args":[command,plan.model.reference.id,plan.model.reference.revision],"resources":{},
              "securityContext":{"runAsNonRoot":true,"runAsUser":workload.run_as_uid,"runAsGroup":workload.run_as_gid,"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]},"seccompProfile":{"type":"RuntimeDefault"}},"volumeMounts":mounts}],"volumes":volumes}}}});
    workload.apply_node_placement(&mut job["spec"]["template"]["spec"]);
    if config.action == WorkerAction::Delete {
        job["spec"]["activeDeadlineSeconds"] = json!(900);
    }
    Ok(job)
}

pub fn annotate_operator_plan(object: &mut Value, plan: &str) {
    object["metadata"]["annotations"][OPERATOR_PLAN_ANNOTATION] = json!(plan);
}

pub fn operator_import_job(
    policy: &ApprovalPolicy,
    plan: &ApprovedPlan,
    workload: &WorkloadConfig,
    config: &ImportJobConfig,
    encoded_plan: &str,
) -> Result<Value, &'static str> {
    let mut job = import_job(policy, plan, workload, config)?;
    annotate_operator_plan(&mut job, encoded_plan);
    job["spec"]["template"]["spec"]["containers"][0]["args"]
        .as_array_mut()
        .ok_or("invalid_kubernetes_import_configuration")?
        .push(json!(encoded_plan));
    Ok(job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::Profile, engine::Catalog};

    #[test]
    fn job_uses_only_approved_model_and_fixed_restricted_mounts() {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let mut model = catalog.models.remove(0);
        let mut runtime = catalog.runtimes.remove(0);
        model.format = crate::domain::Format::Gguf;
        model.files[0].path = "model.gguf".into();
        runtime.adapter = crate::domain::Adapter::AiBoxGgufV1;
        runtime.formats = vec![crate::domain::Format::Gguf];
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
            profile,
            model,
            runtime,
        };
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let workload = WorkloadConfig {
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
        };
        let mut config = ImportJobConfig {
            image: format!("example.org/strix@sha256:{}", "a".repeat(64)),
            approval_config_map: "import-approval".into(),
            offline_source_claim: Some("offline-source".into()),
            action: WorkerAction::Import,
        };
        let job = import_job(&policy, &plan, &workload, &config).unwrap();
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert!(pod["securityContext"].get("fsGroup").is_none());
        assert_eq!(
            pod["containers"][0]["args"],
            json!([
                "import-worker",
                plan.model.reference.id,
                plan.model.reference.revision
            ])
        );
        assert_eq!(
            pod["containers"][0]["securityContext"]["allowPrivilegeEscalation"],
            false
        );
        assert_eq!(
            pod["volumes"][0]["persistentVolumeClaim"]["claimName"],
            "models"
        );
        assert_eq!(pod["volumes"][3]["persistentVolumeClaim"]["readOnly"], true);
        config.action = WorkerAction::Verify;
        config.offline_source_claim = None;
        let verify = import_job(&policy, &plan, &workload, &config).unwrap();
        let pod = &verify["spec"]["template"]["spec"];
        assert!(pod["securityContext"].get("fsGroup").is_none());
        assert_eq!(pod["containers"][0]["args"][0], "verify-worker");
        assert_eq!(pod["volumes"][0]["persistentVolumeClaim"]["readOnly"], true);
        assert_eq!(pod["volumes"].as_array().unwrap().len(), 3);
        config.action = WorkerAction::Delete;
        let deletion = import_job(&policy, &plan, &workload, &config).unwrap();
        let pod = &deletion["spec"]["template"]["spec"];
        assert_eq!(pod["containers"][0]["args"][0], "delete-model-worker");
        assert!(
            pod["volumes"][0]["persistentVolumeClaim"]
                .get("readOnly")
                .is_none()
        );
        assert_eq!(pod["volumes"].as_array().unwrap().len(), 3);
        assert_eq!(pod["automountServiceAccountToken"], false);
        config.action = WorkerAction::Import;
        config.offline_source_claim = Some("offline-source".into());
        let mut changed = plan.clone();
        changed.model.files[0].digest = "f".repeat(64);
        assert!(import_job(&policy, &changed, &workload, &config).is_err());
        config.offline_source_claim = Some("models".into());
        assert!(import_job(&policy, &plan, &workload, &config).is_err());
        config.offline_source_claim = Some("offline-source".into());
        config.image = "example.org/strix:latest".into();
        assert!(import_job(&policy, &plan, &workload, &config).is_err());
    }
}
