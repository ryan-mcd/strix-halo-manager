//! Fail-closed validation of Kubernetes writes against administrator-approved
//! workload templates. This is not enforcement until a separately deployed
//! admission webhook is configured to call it with failurePolicy: Fail.
use crate::{
    kube_import::{
        ImportJobConfig, OPERATOR_PLAN_ANNOTATION, WorkerAction, annotate_operator_plan,
        import_job, operator_import_job,
    },
    kubernetes::{WorkloadConfig, workload},
    orchestration::{ApprovalPolicy, ApprovedPlan, MAX_OPERATOR_PLAN_BYTES, operator_plan_policy},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::IpAddr;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardConfig {
    pub manager_service_account: String,
    pub workload: WorkloadConfig,
    pub plans: Vec<ApprovedPlan>,
    #[serde(default)]
    pub import: Option<ImportJobConfig>,
}

pub struct AdmissionGuard {
    username: String,
    namespace: String,
    cluster_ip: IpAddr,
    objects: Vec<Value>,
    config: GuardConfig,
}

impl AdmissionGuard {
    pub fn new(config: GuardConfig) -> Result<Self, &'static str> {
        let account = &config.manager_service_account;
        if account.is_empty()
            || account.len() > 63
            || !account
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || !account.as_bytes()[0].is_ascii_alphanumeric()
            || !account.as_bytes()[account.len() - 1].is_ascii_alphanumeric()
        {
            return Err("invalid_admission_configuration");
        }
        let cluster_ip = config
            .workload
            .service_cluster_ip
            .ok_or("admission_service_ip_required")?;
        let policy = ApprovalPolicy::new(config.plans.clone())?;
        let mut objects = Vec::new();
        if let Some(mut claim) = config.workload.storage.pvc()? {
            claim["metadata"]["namespace"] = json!(config.workload.namespace);
            objects.push(claim);
        }
        for plan in &config.plans {
            let generated = workload(&policy, plan, &config.workload)?;
            for object in [Some(generated.deployment), generated.config_map]
                .into_iter()
                .flatten()
            {
                if !objects.contains(&object) {
                    objects.push(object);
                }
            }
            if let Some(import) = &config.import {
                for action in [
                    crate::kube_import::WorkerAction::Import,
                    crate::kube_import::WorkerAction::Verify,
                    crate::kube_import::WorkerAction::Delete,
                ] {
                    let mut selected = import.clone();
                    selected.action = action;
                    let job = import_job(&policy, plan, &config.workload, &selected)?;
                    if !objects.contains(&job) {
                        objects.push(job);
                    }
                }
            }
        }
        Ok(Self {
            username: format!(
                "system:serviceaccount:{}:{account}",
                config.workload.namespace
            ),
            namespace: config.workload.namespace.clone(),
            cluster_ip,
            objects,
            config,
        })
    }

    /// Return an AdmissionReview v1 response. Malformed envelopes are errors;
    /// all valid but unapproved requests receive a generic denial.
    pub fn review(&self, review: &Value) -> Result<Value, &'static str> {
        if review["apiVersion"] != "admission.k8s.io/v1" || review["kind"] != "AdmissionReview" {
            return Err("invalid_admission_review");
        }
        let request = review
            .get("request")
            .filter(|value| value.is_object())
            .ok_or("invalid_admission_review")?;
        let uid = request
            .get("uid")
            .and_then(Value::as_str)
            .filter(|uid| {
                !uid.is_empty()
                    && uid.len() <= 128
                    && uid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
            .ok_or("invalid_admission_review")?;
        let allowed = self.authorize(request);
        Ok(
            json!({"apiVersion":"admission.k8s.io/v1","kind":"AdmissionReview","response":{"uid":uid,"allowed":allowed,"status":{"code":if allowed {200} else {403},"message":if allowed {"approved"} else {"workload is not approved"}}}}),
        )
    }

    fn authorize(&self, request: &Value) -> bool {
        if request
            .pointer("/userInfo/username")
            .and_then(Value::as_str)
            != Some(self.username.as_str())
            || request.get("namespace").and_then(Value::as_str) != Some(self.namespace.as_str())
            || request
                .get("subResource")
                .is_some_and(|v| v.as_str() != Some(""))
        {
            return false;
        }
        let operation = request.get("operation").and_then(Value::as_str);
        let object = match operation {
            Some("CREATE") => request.get("object"),
            Some("DELETE") => request.get("oldObject"),
            _ => None,
        };
        let Some(object) = object else {
            return false;
        };
        if request
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| {
                !name.is_empty()
                    && object.pointer("/metadata/name").and_then(Value::as_str) != Some(name)
            })
        {
            return false;
        }
        let (group, version, resource) = match object.get("kind").and_then(Value::as_str) {
            Some("Deployment") => ("apps", "v1", "deployments"),
            Some("Service") => ("", "v1", "services"),
            Some("ConfigMap") => ("", "v1", "configmaps"),
            Some("PersistentVolumeClaim") => ("", "v1", "persistentvolumeclaims"),
            Some("Job") => ("batch", "v1", "jobs"),
            _ => return false,
        };
        if request.pointer("/resource/group").and_then(Value::as_str) != Some(group)
            || request.pointer("/resource/version").and_then(Value::as_str) != Some(version)
            || request
                .pointer("/resource/resource")
                .and_then(Value::as_str)
                != Some(resource)
        {
            return false;
        }
        if operation == Some("DELETE")
            && (!matches!(resource, "deployments" | "configmaps" | "jobs")
                || request
                    .pointer("/options/propagationPolicy")
                    .and_then(Value::as_str)
                    != Some("Foreground")
                || object
                    .pointer("/metadata/uid")
                    .and_then(Value::as_str)
                    .is_none_or(|uid| {
                        uid.is_empty()
                            || uid.len() > 128
                            || !uid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                            || request
                                .pointer("/options/preconditions/uid")
                                .and_then(Value::as_str)
                                != Some(uid)
                    }))
        {
            return false;
        }
        let normalized;
        let object = if resource == "jobs" {
            normalized = match normalize_job(object) {
                Some(value) => value,
                None => return false,
            };
            &normalized
        } else {
            object
        };
        let deleting = operation == Some("DELETE");
        self.objects
            .iter()
            .any(|expected| matches_object(object, expected, self.cluster_ip, deleting))
            || self
                .operator_object(object, resource, deleting)
                .unwrap_or(false)
    }

    fn operator_object(&self, object: &Value, resource: &str, deleting: bool) -> Option<bool> {
        let encoded = object["metadata"]["annotations"][OPERATOR_PLAN_ANNOTATION].as_str()?;
        if encoded.len() > MAX_OPERATOR_PLAN_BYTES {
            return None;
        }
        let plan: ApprovedPlan = serde_json::from_str(encoded).ok()?;
        let policy = operator_plan_policy(&plan, &self.config.plans).ok()?;
        let matches =
            |expected: &Value| matches_object(object, expected, self.cluster_ip, deleting);
        if resource == "jobs" {
            let mut import = self.config.import.clone()?;
            return Some(
                [
                    WorkerAction::Import,
                    WorkerAction::Verify,
                    WorkerAction::Delete,
                ]
                .into_iter()
                .any(|action| {
                    import.action = action;
                    operator_import_job(&policy, &plan, &self.config.workload, &import, encoded)
                        .is_ok_and(|job| matches(&job))
                }),
            );
        }
        let generated = workload(&policy, &plan, &self.config.workload).ok()?;
        let mut expected = match resource {
            "deployments" => generated.deployment,
            "configmaps" => generated.config_map?,
            _ => return None,
        };
        annotate_operator_plan(&mut expected, encoded);
        Some(matches(&expected))
    }
}

/// Kubernetes generates Job selectors and template labels from the Job UID.
/// Accept only those exact generated fields and remove them before comparing
/// the remaining object with the administrator-approved template.
pub(crate) fn normalize_job(object: &Value) -> Option<Value> {
    let mut job = object.clone();
    let name = job.pointer("/metadata/name")?.as_str()?.to_owned();
    let uid = job
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let selector = job
        .pointer("/spec/selector")
        .cloned()
        .filter(|value| !value.is_null());
    if let Some(selector) = selector.as_ref() {
        let uid = uid.as_deref().filter(|uid| {
            !uid.is_empty()
                && uid.len() <= 128
                && uid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })?;
        if *selector != json!({"matchLabels":{"batch.kubernetes.io/controller-uid":uid}})
            || job
                .pointer("/spec/template/metadata/labels/batch.kubernetes.io~1controller-uid")
                .and_then(Value::as_str)
                != Some(uid)
        {
            return None;
        }
        job.pointer_mut("/spec")?
            .as_object_mut()?
            .remove("selector");
    }
    let labels = job
        .pointer_mut("/spec/template/metadata/labels")?
        .as_object_mut()?;
    for key in ["job-name", "batch.kubernetes.io/job-name"] {
        if let Some(value) = labels.remove(key)
            && value != name
        {
            return None;
        }
    }
    for key in ["controller-uid", "batch.kubernetes.io/controller-uid"] {
        if let Some(value) = labels.remove(key)
            && (uid.is_none() || value.as_str() != uid.as_deref())
        {
            return None;
        }
    }
    Some(job)
}

pub(crate) fn matches_object(
    actual: &Value,
    expected: &Value,
    cluster_ip: IpAddr,
    old_object: bool,
) -> bool {
    let Some(top) = actual.as_object() else {
        return false;
    };
    let kind = expected["kind"].as_str().unwrap_or("");
    if top.iter().any(|(key, value)| {
        let pending_claim = kind == "PersistentVolumeClaim" && value == &json!({"phase":"Pending"});
        ![
            "apiVersion",
            "kind",
            "metadata",
            "spec",
            "data",
            "binaryData",
            "immutable",
            "status",
        ]
        .contains(&key.as_str())
            || (key == "status"
                && !old_object
                && !value.is_null()
                && !value.as_object().is_some_and(|m| m.is_empty())
                && !pending_claim)
    }) {
        return false;
    }
    if actual.get("apiVersion") != expected.get("apiVersion")
        || actual.get("kind") != expected.get("kind")
        || actual.pointer("/metadata/name") != expected.pointer("/metadata/name")
        || actual.pointer("/metadata/namespace") != expected.pointer("/metadata/namespace")
    {
        return false;
    }
    let Some(metadata) = actual.get("metadata").and_then(Value::as_object) else {
        return false;
    };
    if metadata.keys().any(|key| {
        ![
            "name",
            "namespace",
            "labels",
            "annotations",
            "ownerReferences",
            "finalizers",
            "generateName",
            "uid",
            "resourceVersion",
            "generation",
            "creationTimestamp",
            "deletionTimestamp",
            "deletionGracePeriodSeconds",
            "managedFields",
        ]
        .contains(&key.as_str())
    }) || !approved_labels(metadata.get("labels"), expected.pointer("/metadata/labels"))
        || !approved_annotations(
            metadata.get("annotations"),
            expected.pointer("/metadata/annotations"),
            kind == "Deployment" && old_object,
        )
        || ["ownerReferences", "finalizers"].iter().any(|key| {
            metadata.get(*key).is_some_and(|value| {
                let claim_protection = *key == "finalizers"
                    && kind == "PersistentVolumeClaim"
                    && value == &json!(["kubernetes.io/pvc-protection"]);
                !(value.is_null()
                    || value.as_object().is_some_and(|m| m.is_empty())
                    || value.as_array().is_some_and(|a| a.is_empty())
                    || claim_protection)
            })
        })
        || metadata
            .get("generateName")
            .is_some_and(|value| value.as_str() != Some(""))
    {
        return false;
    }
    match kind {
        "ConfigMap" => {
            actual.get("data") == expected.get("data")
                && actual
                    .get("binaryData")
                    .is_none_or(|value| value.as_object().is_some_and(|m| m.is_empty()))
                && actual.get("immutable").is_none_or(|value| value == false)
        }
        _ => actual
            .get("spec")
            .zip(expected.get("spec"))
            .is_some_and(|(actual, expected)| {
                equivalent(actual, expected, kind, cluster_ip, "/spec")
            }),
    }
}

fn approved_annotations(
    actual: Option<&Value>,
    expected: Option<&Value>,
    deployment_revision: bool,
) -> bool {
    if expected.is_none()
        && actual.is_none_or(|value| {
            value.is_null()
                || value.as_object().is_some_and(|map| map.is_empty())
                || value.as_array().is_some_and(|array| array.is_empty())
        })
    {
        return true;
    }
    let Some(mut actual) = actual.and_then(Value::as_object).cloned() else {
        return false;
    };
    if deployment_revision
        && actual
            .get("deployment.kubernetes.io/revision")
            .and_then(Value::as_str)
            == Some("1")
    {
        actual.remove("deployment.kubernetes.io/revision");
    }
    expected.map_or_else(
        || actual.is_empty(),
        |value| value.as_object() == Some(&actual),
    )
}

fn approved_labels(actual: Option<&Value>, expected: Option<&Value>) -> bool {
    if actual == expected {
        return true;
    }
    if expected.is_none() {
        return actual.and_then(Value::as_object).is_some_and(|labels| {
            labels.len() == 1
                && labels
                    .get("strix-manager.io/operation")
                    .and_then(Value::as_str)
                    .is_some_and(|value| crate::domain::hex_len(value, 32))
        });
    }
    let (Some(actual), Some(expected)) = (
        actual.and_then(Value::as_object),
        expected.and_then(Value::as_object),
    ) else {
        return false;
    };
    if expected.contains_key("strix-manager.io/operation")
        || actual.len() != expected.len() + 1
        || !expected
            .iter()
            .all(|(key, value)| actual.get(key) == Some(value))
    {
        return false;
    }
    actual
        .get("strix-manager.io/operation")
        .and_then(Value::as_str)
        .is_some_and(|value| crate::domain::hex_len(value, 32))
}

fn equivalent(actual: &Value, expected: &Value, kind: &str, ip: IpAddr, path: &str) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            expected.iter().all(|(key, value)| {
                actual.get(key).is_some_and(|actual| {
                    equivalent(actual, value, kind, ip, &format!("{path}/{key}"))
                })
            }) && actual.iter().all(|(key, value)| {
                expected.contains_key(key) || default_extra(kind, ip, path, key, value, expected)
            })
        }
        (Value::Array(actual), Value::Array(expected)) => {
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| equivalent(a, b, kind, ip, &format!("{path}/*")))
        }
        (Value::String(actual), Value::Number(expected)) if path.contains("/resources/") => {
            actual.parse::<u64>().ok() == expected.as_u64()
        }
        _ => actual == expected,
    }
}

fn default_extra(
    kind: &str,
    ip: IpAddr,
    path: &str,
    key: &str,
    value: &Value,
    expected: &serde_json::Map<String, Value>,
) -> bool {
    match (kind, path, key) {
        ("Deployment", "/spec", "revisionHistoryLimit") => value == 10,
        ("Deployment", "/spec", "progressDeadlineSeconds") => value == 600,
        ("Deployment", "/spec/template/metadata", "creationTimestamp") => value.is_null(),
        ("Deployment", "/spec/template/spec", "restartPolicy") => value == "Always",
        ("Deployment", "/spec/template/spec", "dnsPolicy") => value == "ClusterFirst",
        ("Deployment", "/spec/template/spec", "schedulerName") => value == "default-scheduler",
        ("Deployment", "/spec/template/spec", "terminationGracePeriodSeconds") => value == 30,
        ("Deployment", "/spec/template/spec", "serviceAccount") => value == "strix-inference",
        ("Deployment", "/spec/template/spec/containers/*", "terminationMessagePath") => {
            value == "/dev/termination-log"
        }
        ("Deployment", "/spec/template/spec/containers/*", "terminationMessagePolicy") => {
            value == "File"
        }
        ("Deployment", "/spec/template/spec/containers/*/resources", "requests") => expected
            .get("limits")
            .is_some_and(|limits| equivalent(value, limits, kind, ip, &format!("{path}/requests"))),
        ("Deployment", "/spec/template/spec/volumes/*/emptyDir", "medium") => value == "",
        ("Job", "/spec", "completionMode") => value == "NonIndexed",
        ("Job", "/spec", "suspend" | "manualSelector") => value == false,
        ("Job", "/spec", "podReplacementPolicy") => value == "TerminatingOrFailed",
        ("Job", "/spec/template/metadata", "creationTimestamp") => value.is_null(),
        ("Job", "/spec/template/spec", "dnsPolicy") => value == "ClusterFirst",
        ("Job", "/spec/template/spec", "schedulerName") => value == "default-scheduler",
        ("Job", "/spec/template/spec", "terminationGracePeriodSeconds") => value == 30,
        ("Job", "/spec/template/spec", "serviceAccount") => value == "strix-inference",
        ("Job", "/spec/template/spec/containers/*", "terminationMessagePath") => {
            value == "/dev/termination-log"
        }
        ("Job", "/spec/template/spec/containers/*", "terminationMessagePolicy") => value == "File",
        ("Job", "/spec/template/spec/volumes/*/emptyDir", "medium") => value == "",
        ("Service", "/spec", "clusterIPs") => value == &json!([ip.to_string()]),
        ("Service", "/spec", "ipFamilies") => {
            value == &json!([if ip.is_ipv4() { "IPv4" } else { "IPv6" }])
        }
        ("Service", "/spec", "ipFamilyPolicy") => value == "SingleStack",
        ("Service", "/spec", "sessionAffinity") => value == "None",
        ("Service", "/spec", "internalTrafficPolicy") => value == "Cluster",
        ("PersistentVolumeClaim", "/spec", "volumeMode") => value == "Filesystem",
        ("PersistentVolumeClaim", "/spec", "volumeName") => value == "",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{Adapter, Format, Profile},
        engine::Catalog,
        orchestration::KubernetesStorage,
    };

    fn setup() -> (AdmissionGuard, Vec<Value>, ApprovedPlan, WorkloadConfig) {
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
            profile,
            model,
            runtime,
        };
        let workload_config = WorkloadConfig {
            namespace: "strix".into(),
            installation: "node-1".into(),
            storage: KubernetesStorage::Provision {
                claim: "models".into(),
                size_gib: 50,
                storage_class: Some("fast".into()),
            },
            gpu_resource: "amd.com/gpu".into(),
            credential_secret: "runtime-key".into(),
            run_as_uid: 1000,
            run_as_gid: 1000,
            service_port: 8080,
            node_placement: None,
            service_cluster_ip: Some("10.0.0.20".parse().unwrap()),
        };
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let generated = workload(&policy, &plan, &workload_config).unwrap();
        let objects = vec![
            generated.deployment,
            generated.service,
            generated.pvc.unwrap(),
        ];
        let guard = AdmissionGuard::new(GuardConfig {
            manager_service_account: "strix-manager".into(),
            workload: workload_config.clone(),
            plans: vec![plan.clone()],
            import: None,
        })
        .unwrap();
        (guard, objects, plan, workload_config)
    }

    fn review(object: Value, operation: &str) -> Value {
        let (group, resource) = match object["kind"].as_str().unwrap() {
            "Deployment" => ("apps", "deployments"),
            "Service" => ("", "services"),
            "ConfigMap" => ("", "configmaps"),
            "Job" => ("batch", "jobs"),
            "PersistentVolumeClaim" => ("", "persistentvolumeclaims"),
            _ => ("", "pods"),
        };
        let name = object["metadata"]["name"].clone();
        let mut request = json!({"uid":"request-1", "operation":operation, "namespace":"strix", "name":name, "resource":{"group":group,"version":"v1","resource":resource},"userInfo":{"username":"system:serviceaccount:strix:strix-manager"}});
        if operation == "DELETE" {
            request["oldObject"] = object;
            request["options"] =
                json!({"propagationPolicy":"Foreground","preconditions":{"uid":"deployment-1"}});
        } else {
            request["object"] = object;
        }
        json!({"apiVersion":"admission.k8s.io/v1", "kind":"AdmissionReview", "request":request})
    }

    fn allowed(guard: &AdmissionGuard, request: &Value) -> bool {
        guard.review(request).unwrap()["response"]["allowed"] == true
    }

    #[test]
    fn operator_plan_reconstructs_workload_and_rejects_untrusted_images() {
        let (guard, _, mut plan, config) = setup();
        plan.profile.id = "browser-profile".into();
        plan.profile.alias = "browser-model".into();
        let policy = operator_plan_policy(&plan, &guard.config.plans).unwrap();
        let mut deployment = workload(&policy, &plan, &config).unwrap().deployment;
        annotate_operator_plan(&mut deployment, &serde_json::to_string(&plan).unwrap());
        assert!(allowed(&guard, &review(deployment.clone(), "CREATE")));

        deployment["metadata"]["uid"] = json!("deployment-1");
        deployment["metadata"]["annotations"]["deployment.kubernetes.io/revision"] = json!("1");
        assert!(allowed(&guard, &review(deployment, "DELETE")));
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut changed = workload(&policy, &plan, &config).unwrap().deployment;
        annotate_operator_plan(&mut changed, &serde_json::to_string(&plan).unwrap());
        changed["spec"]["template"]["spec"]["containers"][0]["securityContext"]["privileged"] =
            json!(true);
        assert!(!allowed(&guard, &review(changed, "CREATE")));

        plan.runtime.image = format!("example.invalid/untrusted@sha256:{}", "e".repeat(64));
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut untrusted = workload(&policy, &plan, &config).unwrap().deployment;
        annotate_operator_plan(&mut untrusted, &serde_json::to_string(&plan).unwrap());
        assert!(!allowed(&guard, &review(untrusted, "CREATE")));
    }

    #[test]
    fn claim_admission_accepts_only_the_standard_create_defaults() {
        let (guard, mut objects, _, _) = setup();
        let mut claim = objects.pop().unwrap();
        claim["metadata"]["finalizers"] = json!(["kubernetes.io/pvc-protection"]);
        claim["spec"]["volumeMode"] = json!("Filesystem");
        claim["status"] = json!({"phase":"Pending"});
        assert!(allowed(&guard, &review(claim.clone(), "CREATE")));
        for (path, value) in [
            ("/metadata/finalizers", json!(["custom.example/finalizer"])),
            ("/spec/storageClassName", json!("unapproved")),
            ("/status/phase", json!("Bound")),
        ] {
            let mut changed = claim.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(!allowed(&guard, &review(changed, "CREATE")));
        }
    }

    #[test]
    fn admission_enforces_the_approved_memory_request() {
        let (_, _, mut plan, workload_config) = setup();
        plan.runtime.parameters.insert(
            "memory_gib".into(),
            crate::domain::Parameter {
                label: "Memory estimate".into(),
                min: 1,
                max: 64,
                default: 24,
            },
        );
        plan.profile.settings.insert("memory_gib".into(), 24);
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut deployment = workload(&policy, &plan, &workload_config)
            .unwrap()
            .deployment;
        let resources = &deployment["spec"]["template"]["spec"]["containers"][0]["resources"];
        assert_eq!(resources["requests"]["memory"], "24Gi");
        assert_eq!(resources["requests"]["amd.com/gpu"], 1);
        let guard = AdmissionGuard::new(GuardConfig {
            manager_service_account: "strix-manager".into(),
            workload: workload_config,
            plans: vec![plan],
            import: None,
        })
        .unwrap();
        assert!(allowed(&guard, &review(deployment.clone(), "CREATE")));
        deployment["spec"]["template"]["spec"]["containers"][0]["resources"]["requests"]["memory"] =
            json!("1Gi");
        assert!(!allowed(&guard, &review(deployment, "CREATE")));
    }

    #[test]
    fn import_jobs_require_approved_template_and_generated_selector_identity() {
        let (without_import, _, plan, workload) = setup();
        let import = ImportJobConfig {
            image: format!("example.org/strix@sha256:{}", "a".repeat(64)),
            approval_config_map: "import-approval".into(),
            offline_source_claim: Some("offline-source".into()),
            action: crate::kube_import::WorkerAction::Import,
        };
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut job = import_job(&policy, &plan, &workload, &import).unwrap();
        let mut verification = import.clone();
        verification.action = crate::kube_import::WorkerAction::Verify;
        let mut verification_job = import_job(&policy, &plan, &workload, &verification).unwrap();
        let mut deletion = import.clone();
        deletion.action = crate::kube_import::WorkerAction::Delete;
        let mut deletion_job = import_job(&policy, &plan, &workload, &deletion).unwrap();
        let guard = AdmissionGuard::new(GuardConfig {
            manager_service_account: "strix-manager".into(),
            workload,
            plans: vec![plan],
            import: Some(import),
        })
        .unwrap();
        assert!(!allowed(&without_import, &review(job.clone(), "CREATE")));
        assert!(allowed(&guard, &review(job.clone(), "CREATE")));
        assert!(allowed(&guard, &review(verification_job.clone(), "CREATE")));
        assert!(allowed(&guard, &review(deletion_job.clone(), "CREATE")));
        assert!(!allowed(
            &without_import,
            &review(deletion_job.clone(), "CREATE")
        ));
        deletion_job["spec"]["template"]["spec"]["containers"][0]["args"][2] =
            json!("f".repeat(64));
        assert!(!allowed(&guard, &review(deletion_job, "CREATE")));
        verification_job["spec"]["template"]["spec"]["volumes"][0]["persistentVolumeClaim"]["readOnly"] =
            json!(false);
        assert!(!allowed(&guard, &review(verification_job, "CREATE")));
        job["metadata"]["uid"] = json!("deployment-1");
        job["spec"]["selector"] =
            json!({"matchLabels":{"batch.kubernetes.io/controller-uid":"deployment-1"}});
        let labels = &mut job["spec"]["template"]["metadata"]["labels"];
        labels["batch.kubernetes.io/controller-uid"] = json!("deployment-1");
        labels["controller-uid"] = json!("deployment-1");
        labels["batch.kubernetes.io/job-name"] = json!("strix-node-1-import");
        labels["job-name"] = json!("strix-node-1-import");
        job["spec"]["completionMode"] = json!("NonIndexed");
        job["spec"]["manualSelector"] = json!(false);
        job["spec"]["suspend"] = json!(false);
        assert!(allowed(&guard, &review(job.clone(), "CREATE")));
        assert!(allowed(&guard, &review(job.clone(), "DELETE")));
        for (pointer, value) in [
            (
                "/spec/selector/matchLabels/batch.kubernetes.io~1controller-uid",
                json!("another"),
            ),
            (
                "/spec/template/metadata/labels/controller-uid",
                json!("another"),
            ),
            (
                "/spec/template/spec/containers/0/image",
                json!("example.org/evil:latest"),
            ),
            (
                "/spec/template/spec/containers/0/args/1",
                json!("unapproved"),
            ),
            (
                "/spec/template/spec/serviceAccountName",
                json!("privileged"),
            ),
            (
                "/spec/template/spec/volumes/0/persistentVolumeClaim/claimName",
                json!("other"),
            ),
            ("/spec/manualSelector", json!(true)),
        ] {
            let mut changed = job.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(!allowed(&guard, &review(changed, "CREATE")), "{pointer}");
        }
        let mut deletion = review(job, "DELETE");
        deletion["request"]["options"]["preconditions"]["uid"] = json!("another");
        assert!(!allowed(&guard, &deletion));
    }

    #[test]
    fn accepts_only_exact_approved_workloads_and_known_defaults() {
        let (guard, objects, _, _) = setup();
        assert!(allowed(&guard, &review(objects[0].clone(), "CREATE")));
        assert!(!allowed(&guard, &review(objects[1].clone(), "CREATE")));
        assert!(allowed(&guard, &review(objects[2].clone(), "CREATE")));
        let mut recorded = objects[0].clone();
        recorded["metadata"]["labels"]["strix-manager.io/operation"] = json!("a".repeat(32));
        assert!(allowed(&guard, &review(recorded.clone(), "CREATE")));
        recorded["metadata"]["labels"]["unapproved"] = json!("value");
        assert!(!allowed(&guard, &review(recorded, "CREATE")));
        let mut deployment = objects[0].clone();
        deployment["spec"]["revisionHistoryLimit"] = json!(10);
        deployment["spec"]["template"]["spec"]["restartPolicy"] = json!("Always");
        deployment["spec"]["template"]["spec"]["containers"][0]["terminationMessagePath"] =
            json!("/dev/termination-log");
        deployment["spec"]["template"]["spec"]["containers"][0]["resources"]["requests"] =
            json!({"amd.com/gpu":"1"});
        assert!(allowed(&guard, &review(deployment.clone(), "CREATE")));
        for mutation in [
            ("/spec/template/spec/hostNetwork", json!(true)),
            (
                "/spec/template/spec/serviceAccountName",
                json!("privileged"),
            ),
            (
                "/spec/template/spec/containers/0/securityContext/privileged",
                json!(true),
            ),
            (
                "/spec/template/spec/containers/0/image",
                json!("attacker/image:latest"),
            ),
            (
                "/spec/template/spec/containers/0/command",
                json!(["/bin/sh"]),
            ),
            (
                "/spec/template/spec/volumes/0/hostPath",
                json!({"path":"/"}),
            ),
            (
                "/spec/template/spec/volumes/1/secret/secretName",
                json!("other-secret"),
            ),
            (
                "/spec/template/spec/containers/0/securityContext/capabilities/add",
                json!(["SYS_ADMIN"]),
            ),
            (
                "/spec/template/spec/initContainers",
                json!([{"name":"evil"}]),
            ),
        ] {
            let mut changed = deployment.clone();
            let (path, value) = mutation;
            let (parent, key) = path.rsplit_once('/').unwrap();
            changed
                .pointer_mut(parent)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(key.into(), value);
            assert!(!allowed(&guard, &review(changed, "CREATE")), "{path}");
        }
        let mut service = objects[1].clone();
        service["spec"]["clusterIPs"] = json!(["10.0.0.20"]);
        service["spec"]["ipFamilies"] = json!(["IPv4"]);
        service["spec"]["ipFamilyPolicy"] = json!("SingleStack");
        assert!(!allowed(&guard, &review(service.clone(), "CREATE")));
        service["spec"]["externalIPs"] = json!(["203.0.113.1"]);
        assert!(!allowed(&guard, &review(service, "CREATE")));
        let mut pvc = objects[2].clone();
        pvc["metadata"]["labels"]["strix-manager.io/operation"] = json!("b".repeat(32));
        assert!(allowed(&guard, &review(pvc.clone(), "CREATE")));
        pvc["metadata"]["labels"]["arbitrary"] = json!("value");
        assert!(!allowed(&guard, &review(pvc.clone(), "CREATE")));
        pvc["metadata"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove("arbitrary");
        pvc["spec"]["storageClassName"] = json!("other");
        assert!(!allowed(&guard, &review(pvc, "CREATE")));
        let mut metadata = objects[0].clone();
        metadata["metadata"]["annotations"] = json!({"example.io/hook":"unapproved"});
        assert!(!allowed(&guard, &review(metadata, "CREATE")));
        let mut unknown_metadata = objects[0].clone();
        unknown_metadata["metadata"]["unexpected"] = json!("unapproved");
        assert!(!allowed(&guard, &review(unknown_metadata, "CREATE")));
        let mut api_metadata = objects[0].clone();
        api_metadata["metadata"]["uid"] = json!("deployment-1");
        api_metadata["metadata"]["resourceVersion"] = json!("42");
        api_metadata["metadata"]["generation"] = json!(1);
        api_metadata["metadata"]["creationTimestamp"] = json!("2026-12-06T00:00:00Z");
        api_metadata["metadata"]["managedFields"] = json!([]);
        assert!(allowed(&guard, &review(api_metadata, "CREATE")));
    }

    #[test]
    fn rejects_other_identities_updates_and_unfenced_deletion() {
        let (mut guard, objects, _, _) = setup();
        let mut other = review(objects[0].clone(), "CREATE");
        other["request"]["userInfo"]["username"] = json!("system:serviceaccount:strix:other");
        assert!(!allowed(&guard, &other));
        assert!(!allowed(&guard, &review(objects[0].clone(), "UPDATE")));
        let mut deployment = objects[0].clone();
        deployment["metadata"]["uid"] = json!("deployment-1");
        deployment["metadata"]["annotations"] = json!({"deployment.kubernetes.io/revision":"1"});
        deployment["status"] = json!({"replicas":1,"readyReplicas":1});
        let mut deletion = review(deployment, "DELETE");
        assert!(allowed(&guard, &deletion));
        let mut other_revision = deletion.clone();
        other_revision["request"]["oldObject"]["metadata"]["annotations"]["deployment.kubernetes.io/revision"] =
            json!("2");
        assert!(!allowed(&guard, &other_revision));
        deletion["request"]["options"]["preconditions"]["uid"] = json!("replacement");
        assert!(!allowed(&guard, &deletion));
        assert!(!allowed(&guard, &review(objects[1].clone(), "DELETE")));
        let config = json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"strix-node-1-runtime","namespace":"strix"},"data":{"strata.json":"approved"}});
        guard.objects.push(config.clone());
        let mut config = config;
        config["metadata"]["uid"] = json!("deployment-1");
        let mut deletion = review(config, "DELETE");
        assert!(allowed(&guard, &deletion));
        deletion["request"]["options"]["preconditions"]["uid"] = json!("replacement");
        assert!(!allowed(&guard, &deletion));
    }
}
