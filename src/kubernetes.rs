//! Experimental Kubernetes API and workload primitives used by the lifecycle backend.
//! An independently enforced admission policy is required before use.
use crate::orchestration::{ApprovalPolicy, ApprovedPlan, KubernetesStorage, runtime_command};
use axum::body::{Body, to_bytes};
use hyper::{Method, Request, StatusCode};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncReadExt;

/// In-cluster Kubernetes API transport. It uses only the configured
/// cluster CA, and rereads the projected service-account token for every request.
/// The experimental console backend uses this client for workload operations.
pub struct ClusterClient {
    client: Client<HttpsConnector<HttpConnector>, Body>,
    origin: String,
    namespace: String,
    token_path: PathBuf,
}

/// Identity returned by this API server for a Deployment created by this client.
/// A name or label discovered on its own cannot create this capability.
pub struct CreatedDeployment {
    origin: String,
    namespace: String,
    name: String,
    uid: String,
    generation: u64,
    plan_digest: [u8; 32],
}

pub struct CreatedService {
    origin: String,
    namespace: String,
    name: String,
    uid: String,
    selector: Value,
    port: u16,
    plan_digest: [u8; 32],
}

/// ReplicaSet identities observed before deleting one owned Deployment. This
/// capability is bound to its API server, namespace and installation.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeletionFence {
    origin: String,
    namespace: String,
    deployment_name: String,
    deployment_uid: String,
    installation: String,
    replica_uids: Vec<String>,
}

const DEPLOYMENT_INTENT: &str = "kubernetes-deployment-intent.json";
const DEPLOYMENT_OWNER: &str = "kubernetes-deployment-owner.json";
const DEPLOYMENT_DELETION: &str = "kubernetes-deployment-deletion.json";
const CONFIG_DELETION: &str = "kubernetes-config-deletion.json";
const IMPORT_INTENT: &str = "kubernetes-import-intent.json";
const IMPORT_OWNER: &str = "kubernetes-import-owner.json";
const IMPORT_DELETION: &str = "kubernetes-import-deletion.json";
const OPERATION_LABEL: &str = "strix-manager.io/operation";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DeploymentIntent {
    version: u8,
    origin: String,
    namespace: String,
    installation: String,
    operation: String,
    plan_digest: String,
    spec_digest: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DeploymentRecord {
    intent: DeploymentIntent,
    uid: String,
    generation: u64,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DeletionRecord {
    owner: DeploymentRecord,
    fence: DeletionFence,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ImportDeletionRecord {
    owner: DeploymentRecord,
    pod_uids: Vec<String>,
}

/// Only application-generated named resources can be created by the recorded
/// resource API. Existing administrator-provided claims are never created.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordedKind {
    Service,
    RuntimeConfig,
    ProvisionedClaim,
}

impl RecordedKind {
    fn names(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Service => (
                "services",
                "kubernetes-service-intent.json",
                "kubernetes-service-owner.json",
            ),
            Self::RuntimeConfig => (
                "configmaps",
                "kubernetes-config-intent.json",
                "kubernetes-config-owner.json",
            ),
            Self::ProvisionedClaim => (
                "persistentvolumeclaims",
                "kubernetes-claim-intent.json",
                "kubernetes-claim-owner.json",
            ),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct NamedIntent {
    version: u8,
    origin: String,
    namespace: String,
    installation: String,
    kind: RecordedKind,
    name: String,
    operation: String,
    object_digest: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct NamedRecord {
    intent: NamedIntent,
    uid: String,
}

pub struct RecordedResource {
    intent: NamedIntent,
    uid: String,
}

/// Named object recovery retains the approved plan needed to reconstruct its
/// template. A Service or PVC may match more than one plan; any matching plan
/// is equivalent for that resource.
pub enum ReconciledResource {
    Absent,
    Owned {
        plan: Box<ApprovedPlan>,
        resource: RecordedResource,
    },
}

/// Restart reconciliation never adopts an unrecorded workload. Deletion must
/// remain serialized with all other operations until it reports inactive.
pub enum ReconciledDeployment {
    Inactive,
    Owned {
        plan: Box<ApprovedPlan>,
        deployment: CreatedDeployment,
    },
    Deleting {
        plan: Box<ApprovedPlan>,
    },
}

impl RecordedResource {
    pub fn uid(&self) -> &str {
        &self.uid
    }
}

/// API observations only; `Available` does not mean the served model identity
/// has been verified, and `Missing` does not prove dependent Pods have exited.
#[derive(Debug, PartialEq, Eq)]
pub enum DeploymentState {
    Missing,
    Changed,
    Terminating,
    Progressing,
    Available,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StorageState {
    Missing,
    Changed,
    Pending,
    Bound,
}

/// An import Job is identified by a private creation intent and API UID.
pub struct CreatedImport {
    intent: DeploymentIntent,
    uid: String,
    generation: u64,
}

impl CreatedImport {
    pub(crate) fn uid(&self) -> &str {
        &self.uid
    }
}

pub enum ReconciledImport {
    Inactive,
    Owned {
        plan: Box<ApprovedPlan>,
        action: crate::kube_import::WorkerAction,
        job: CreatedImport,
    },
    Deleting {
        plan: Box<ApprovedPlan>,
        action: crate::kube_import::WorkerAction,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ImportState {
    Running,
    Complete,
    Failed,
}

impl ClusterClient {
    pub fn new(
        host: IpAddr,
        port: u16,
        namespace: String,
        ca_pem: &[u8],
        token_path: PathBuf,
    ) -> Result<Self, &'static str> {
        if port == 0
            || !label(&namespace)
            || !token_path.is_absolute()
            || ca_pem.is_empty()
            || ca_pem.len() > 1024 * 1024
        {
            return Err("invalid_kubernetes_configuration");
        }
        let mut roots = rustls::RootCertStore::empty();
        let certs = rustls_pemfile::certs(&mut std::io::Cursor::new(ca_pem))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "invalid_kubernetes_ca")?;
        if certs.is_empty() || certs.len() > 64 {
            return Err("invalid_kubernetes_ca");
        }
        for cert in certs {
            roots.add(cert).map_err(|_| "invalid_kubernetes_ca")?;
        }
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_only()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new()).build(connector);
        let authority = match host {
            IpAddr::V4(host) => host.to_string(),
            IpAddr::V6(host) => format!("[{host}]"),
        };
        Ok(Self {
            client,
            origin: format!("https://{authority}:{port}"),
            namespace,
            token_path,
        })
    }

    /// Observe a named Deployment without allowing arbitrary URLs or API paths.
    pub async fn deployment(&self, name: &str) -> Result<Option<Value>, &'static str> {
        if !label(name) {
            return Err("invalid_kubernetes_name");
        }
        self.get(format!(
            "/apis/apps/v1/namespaces/{}/deployments/{name}",
            self.namespace
        ))
        .await
    }

    /// Observe a configured PVC without granting access to arbitrary resources.
    pub async fn pvc(&self, name: &str) -> Result<Option<Value>, &'static str> {
        if !dns_subdomain(name) {
            return Err("invalid_kubernetes_name");
        }
        self.get(format!(
            "/api/v1/namespaces/{}/persistentvolumeclaims/{name}",
            self.namespace
        ))
        .await
    }

    /// Observe a claim selected by an approved plan. A bound claim is not proof
    /// that its contents were verified or that a Pod can mount it.
    pub async fn storage_state(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        expected_uid: Option<&str>,
    ) -> Result<StorageState, &'static str> {
        if config.namespace != self.namespace {
            return Err("invalid_kubernetes_configuration");
        }
        workload(policy, plan, config)?;
        let name = match &config.storage {
            KubernetesStorage::Existing { claim } | KubernetesStorage::Provision { claim, .. } => {
                claim
            }
        };
        let value = self.pvc(name).await?;
        storage_state(
            value.as_ref(),
            name,
            &self.namespace,
            &config.storage,
            expected_uid,
        )
    }

    /// Create a PVC only when the administrator selected provisioning through a
    /// named storage class. Existing claims are never changed. A successful
    /// create does not imply binding or model availability; conflicts and
    /// ambiguous timeouts must be reconciled before retrying.
    pub async fn create_storage(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<Option<String>, &'static str> {
        if config.namespace != self.namespace {
            return Err("invalid_kubernetes_configuration");
        }
        let objects = workload(policy, plan, config)?;
        let Some(pvc) = objects.pvc else {
            return Ok(None);
        };
        let name = match &config.storage {
            KubernetesStorage::Provision { claim, .. } => claim,
            KubernetesStorage::Existing { .. } => return Err("invalid_kubernetes_configuration"),
        };
        let path = format!(
            "/api/v1/namespaces/{}/persistentvolumeclaims",
            self.namespace
        );
        let (status, body) = self.request(Method::POST, path, Some(pvc)).await?;
        if status == StatusCode::CONFLICT {
            return Err("kubernetes_conflict");
        }
        if status != StatusCode::CREATED {
            return Err("kubernetes_request_failed");
        }
        Ok(Some(object_uid(&body, name, &self.namespace)?))
    }

    /// Create the private gateway Service generated for an approved plan.
    /// A conflict is not treated as evidence that an existing object is safe.
    pub async fn create_gateway_service(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<CreatedService, &'static str> {
        if config.namespace != self.namespace {
            return Err("invalid_kubernetes_configuration");
        }
        let service = workload(policy, plan, config)?.service;
        let name = format!("strix-{}", config.installation);
        let selector = service["spec"]["selector"].clone();
        let uid = self.create_named("services", &name, service).await?;
        Ok(CreatedService {
            origin: self.origin.clone(),
            namespace: self.namespace.clone(),
            name,
            uid,
            selector,
            port: config.service_port,
            plan_digest: plan_digest(plan)?,
        })
    }

    /// Create the fixed runtime ConfigMap when the selected adapter needs it.
    /// A caller must independently constrain ConfigMap mutation and reconcile
    /// conflicts before starting any workload.
    pub async fn create_runtime_config(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<Option<String>, &'static str> {
        if config.namespace != self.namespace {
            return Err("invalid_kubernetes_configuration");
        }
        let Some(map) = workload(policy, plan, config)?.config_map else {
            return Ok(None);
        };
        let name = format!("strix-{}-runtime", config.installation);
        self.create_named("configmaps", &name, map).await.map(Some)
    }

    /// Record an intent before creating a fixed Service, runtime ConfigMap or
    /// provisioned PVC. Callers must serialize all journal operations. Existing
    /// administrator-provided claims are never created through this method.
    pub async fn create_recorded_resource(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        kind: RecordedKind,
    ) -> Result<RecordedResource, &'static str> {
        let (_, intent_name, owner_name) = kind.names();
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        if kind == RecordedKind::RuntimeConfig {
            match rustix::fs::statat(&dir, CONFIG_DELETION, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_deletion_pending"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        match rustix::fs::statat(&dir, owner_name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err("kubernetes_journal_exists"),
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err("kubernetes_journal_failed"),
        }
        let operation = crate::random().map_err(|_| "kubernetes_journal_failed")?[..32].to_owned();
        let (intent, object) = self.named_intent(policy, plan, config, kind, operation)?;
        crate::podman::write_private_record(directory, intent_name, &intent)
            .map_err(|_| "kubernetes_journal_failed")?;
        let (resource, _, _) = kind.names();
        let uid = self
            .create_named(resource, &intent.name, object.clone())
            .await?;
        let observed = self
            .inspect_recorded_resource(&intent, &object, config)
            .await?;
        if observed.uid != uid {
            return Err("kubernetes_resource_changed");
        }
        self.commit_named_record(directory, &intent, &observed)?;
        Ok(observed)
    }

    /// Reconcile a lost create response. A missing object remains unresolved:
    /// the original request may still be in flight at the API server.
    pub async fn recover_pending_resource(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        kind: RecordedKind,
    ) -> Result<RecordedResource, &'static str> {
        let (_, intent_name, _) = kind.names();
        if kind == RecordedKind::RuntimeConfig {
            let dir =
                crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
            match rustix::fs::statat(&dir, CONFIG_DELETION, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_deletion_pending"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let intent: NamedIntent = crate::podman::read_private_record(directory, intent_name)
            .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected, object) =
            self.named_intent(policy, plan, config, kind, intent.operation.clone())?;
        if intent != expected {
            return Err("kubernetes_journal_mismatch");
        }
        let observed = self
            .inspect_recorded_resource(&intent, &object, config)
            .await?;
        self.commit_named_record(directory, &intent, &observed)?;
        Ok(observed)
    }

    /// Recover only the recorded UID and the current exact approved template.
    pub async fn recover_recorded_resource(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        kind: RecordedKind,
    ) -> Result<RecordedResource, &'static str> {
        let (_, intent_name, owner_name) = kind.names();
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        match rustix::fs::statat(&dir, intent_name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err("kubernetes_pending_unresolved"),
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err("kubernetes_journal_failed"),
        }
        let record: NamedRecord = crate::podman::read_private_record(directory, owner_name)
            .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected, object) =
            self.named_intent(policy, plan, config, kind, record.intent.operation.clone())?;
        if record.intent != expected {
            return Err("kubernetes_journal_mismatch");
        }
        let observed = self
            .inspect_recorded_resource(&record.intent, &object, config)
            .await?;
        if observed.uid != record.uid {
            return Err("kubernetes_resource_changed");
        }
        Ok(observed)
    }

    /// Discover only a journaled resource and select an approved template for
    /// it. A fixed-name resource without a journal is never adopted. The caller
    /// must hold the exclusive journal lock throughout lifecycle operations.
    pub async fn reconcile_resource(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        config: &WorkloadConfig,
        kind: RecordedKind,
    ) -> Result<ReconciledResource, &'static str> {
        let (resource_name, pending_name, owner_name) = kind.names();
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        let exists =
            |name| match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(_) => Err("kubernetes_journal_failed"),
            };
        if kind == RecordedKind::RuntimeConfig && exists(CONFIG_DELETION)? {
            return Err("kubernetes_deletion_pending");
        }
        let pending = exists(pending_name)?;
        let intent = if pending {
            Some(
                crate::podman::read_private_record::<NamedIntent>(directory, pending_name)
                    .map_err(|_| "invalid_kubernetes_journal")?,
            )
        } else if exists(owner_name)? {
            let record: NamedRecord = crate::podman::read_private_record(directory, owner_name)
                .map_err(|_| "invalid_kubernetes_journal")?;
            Some(record.intent)
        } else {
            None
        };
        let Some(intent) = intent else {
            // The configured name must still come from an approved template.
            // Existing claims cannot enter this creation/reconciliation path.
            let mut approved = None;
            for plan in policy.plans() {
                match self.named_intent(policy, plan, config, kind, "0".repeat(32)) {
                    Ok((expected, _)) => {
                        approved = Some(expected);
                        break;
                    }
                    Err("kubernetes_resource_not_required") => continue,
                    Err(error) => return Err(error),
                }
            }
            let Some(expected) = approved else {
                return Ok(ReconciledResource::Absent);
            };
            let path = format!(
                "/api/v1/namespaces/{}/{resource_name}/{}",
                self.namespace, expected.name
            );
            if self.get(path).await?.is_some() {
                return Err("kubernetes_unrecorded_resource");
            }
            return Ok(ReconciledResource::Absent);
        };
        let plan = policy
            .plans()
            .iter()
            .find(|plan| {
                self.named_intent(policy, plan, config, kind, intent.operation.clone())
                    .is_ok_and(|(expected, _)| expected == intent)
            })
            .ok_or("kubernetes_journal_mismatch")?
            .clone();
        let resource = if pending {
            self.recover_pending_resource(directory, policy, &plan, config, kind)
                .await?
        } else {
            self.recover_recorded_resource(directory, policy, &plan, config, kind)
                .await?
        };
        Ok(ReconciledResource::Owned {
            plan: Box::new(plan),
            resource,
        })
    }

    /// Resume an interrupted runtime ConfigMap retirement by reconstructing its
    /// approved template. This does not delete the Service or model PVC.
    pub async fn reconcile_runtime_config_deletion(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        config: &WorkloadConfig,
    ) -> Result<bool, &'static str> {
        let record: NamedRecord = crate::podman::read_private_record(directory, CONFIG_DELETION)
            .map_err(|_| "invalid_kubernetes_journal")?;
        let plan = policy
            .plans()
            .iter()
            .find(|plan| {
                self.named_intent(
                    policy,
                    plan,
                    config,
                    RecordedKind::RuntimeConfig,
                    record.intent.operation.clone(),
                )
                .is_ok_and(|(expected, _)| expected == record.intent)
            })
            .ok_or("kubernetes_journal_mismatch")?;
        self.resume_runtime_config_deletion(directory, policy, plan, config)
            .await
    }

    /// Bind a verified Service record to the active approved plan for readiness
    /// and endpoint ownership checks. The Service itself can outlive a profile.
    pub fn service_from_record(
        &self,
        recorded: &RecordedResource,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<CreatedService, &'static str> {
        let (expected, service) = self.named_intent(
            policy,
            plan,
            config,
            RecordedKind::Service,
            recorded.intent.operation.clone(),
        )?;
        if recorded.intent != expected {
            return Err("kubernetes_journal_mismatch");
        }
        Ok(CreatedService {
            origin: self.origin.clone(),
            namespace: self.namespace.clone(),
            name: expected.name,
            uid: recorded.uid.clone(),
            selector: service["spec"]["selector"].clone(),
            port: config.service_port,
            plan_digest: plan_digest(plan)?,
        })
    }

    /// Bind an administrator-provisioned Service only after its UID and exact
    /// approved template are observed. The manager needs no Service writes.
    pub async fn admin_service(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        expected_uid: &str,
    ) -> Result<CreatedService, &'static str> {
        if config.namespace != self.namespace
            || expected_uid.is_empty()
            || expected_uid.len() > 128
            || !expected_uid
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err("invalid_kubernetes_configuration");
        }
        let ip = config
            .service_cluster_ip
            .ok_or("invalid_kubernetes_configuration")?;
        let template = workload(policy, plan, config)?.service;
        let name = format!("strix-{}", config.installation);
        let path = format!("/api/v1/namespaces/{}/services/{name}", self.namespace);
        let actual = self.get(path).await?.ok_or("kubernetes_service_missing")?;
        if object_uid(&actual, &name, &self.namespace)? != expected_uid
            || actual
                .pointer("/metadata/deletionTimestamp")
                .is_some_and(|value| !value.is_null())
            || !crate::kube_admission::matches_object(&actual, &template, ip, true)
        {
            return Err("kubernetes_service_changed");
        }
        Ok(CreatedService {
            origin: self.origin.clone(),
            namespace: self.namespace.clone(),
            name,
            uid: expected_uid.into(),
            selector: template["spec"]["selector"].clone(),
            port: config.service_port,
            plan_digest: plan_digest(plan)?,
        })
    }

    /// Start retirement only after the Deployment deletion fence has settled.
    /// The caller must hold the exclusive journal lock throughout this operation.
    pub async fn prepare_runtime_config_deletion(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<(), &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        for name in [
            DEPLOYMENT_INTENT,
            DEPLOYMENT_OWNER,
            DEPLOYMENT_DELETION,
            CONFIG_DELETION,
            RecordedKind::RuntimeConfig.names().1,
        ] {
            match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_pending_unresolved"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let owner: NamedRecord =
            crate::podman::read_private_record(directory, RecordedKind::RuntimeConfig.names().2)
                .map_err(|_| "invalid_kubernetes_journal")?;
        let observed = self
            .recover_recorded_resource(directory, policy, plan, config, RecordedKind::RuntimeConfig)
            .await?;
        if owner.uid != observed.uid || owner.intent != observed.intent {
            return Err("kubernetes_journal_mismatch");
        }
        if !self.runtime_config_idle(config).await? {
            return Err("kubernetes_workload_active");
        }
        crate::podman::write_private_record(directory, CONFIG_DELETION, &owner)
            .map_err(|_| "kubernetes_journal_failed")
    }

    /// Retry a UID-preconditioned ConfigMap deletion after an interruption.
    /// A completed call retires only this ConfigMap's journal records.
    pub async fn resume_runtime_config_deletion(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<bool, &'static str> {
        let record: NamedRecord = crate::podman::read_private_record(directory, CONFIG_DELETION)
            .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected, template) = self.named_intent(
            policy,
            plan,
            config,
            RecordedKind::RuntimeConfig,
            record.intent.operation.clone(),
        )?;
        if record.intent != expected
            || record.uid.is_empty()
            || record.uid.len() > 128
            || !record
                .uid
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err("kubernetes_journal_mismatch");
        }
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        for name in [
            DEPLOYMENT_INTENT,
            DEPLOYMENT_OWNER,
            DEPLOYMENT_DELETION,
            RecordedKind::RuntimeConfig.names().1,
        ] {
            match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_pending_unresolved"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let owner_name = RecordedKind::RuntimeConfig.names().2;
        let owner_exists =
            match rustix::fs::statat(&dir, owner_name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => {
                    let owner: NamedRecord =
                        crate::podman::read_private_record(directory, owner_name)
                            .map_err(|_| "invalid_kubernetes_journal")?;
                    if owner != record {
                        return Err("kubernetes_journal_mismatch");
                    }
                    true
                }
                Err(rustix::io::Errno::NOENT) => false,
                Err(_) => return Err("kubernetes_journal_failed"),
            };
        if !self.runtime_config_idle(config).await? {
            return Err("kubernetes_workload_active");
        }
        let path = format!(
            "/api/v1/namespaces/{}/configmaps/{}",
            self.namespace, record.intent.name
        );
        if let Some(actual) = self.get(path.clone()).await? {
            if object_uid(&actual, &record.intent.name, &self.namespace)? != record.uid
                || !crate::kube_admission::matches_object(
                    &actual,
                    &template,
                    config
                        .service_cluster_ip
                        .ok_or("invalid_kubernetes_configuration")?,
                    true,
                )
            {
                return Err("kubernetes_resource_changed");
            }
            if actual
                .pointer("/metadata/deletionTimestamp")
                .is_none_or(Value::is_null)
            {
                let options = json!({"apiVersion":"v1","kind":"DeleteOptions","propagationPolicy":"Foreground","preconditions":{"uid":record.uid}});
                let (status, _) = self.request(Method::DELETE, path, Some(options)).await?;
                match status {
                    StatusCode::OK | StatusCode::ACCEPTED => {}
                    StatusCode::CONFLICT => return Err("kubernetes_conflict"),
                    _ => return Err("kubernetes_request_failed"),
                }
            }
            return Ok(false);
        }
        let current: NamedRecord = crate::podman::read_private_record(directory, CONFIG_DELETION)
            .map_err(|_| "invalid_kubernetes_journal")?;
        if current != record {
            return Err("kubernetes_journal_mismatch");
        }
        if owner_exists {
            rustix::fs::unlinkat(&dir, owner_name, rustix::fs::AtFlags::empty())
                .map_err(|_| "kubernetes_journal_failed")?;
            dir.sync_all().map_err(|_| "kubernetes_journal_failed")?;
        }
        rustix::fs::unlinkat(&dir, CONFIG_DELETION, rustix::fs::AtFlags::empty())
            .map_err(|_| "kubernetes_journal_failed")?;
        dir.sync_all().map_err(|_| "kubernetes_journal_failed")?;
        Ok(true)
    }

    async fn runtime_config_idle(&self, config: &WorkloadConfig) -> Result<bool, &'static str> {
        for _ in 0..2 {
            if self
                .deployment(&format!("strix-{}", config.installation))
                .await?
                .is_some()
            {
                return Ok(false);
            }
            for list in [
                self.list_replicasets().await?,
                self.get(format!(
                    "/api/v1/namespaces/{}/pods?limit=500",
                    self.namespace
                ))
                .await?
                .ok_or("kubernetes_response_invalid")?,
            ] {
                for item in list_items(&list)? {
                    if item.pointer("/metadata/namespace").and_then(Value::as_str)
                        != Some(self.namespace.as_str())
                    {
                        return Err("kubernetes_response_invalid");
                    }
                    if item
                        .pointer("/metadata/labels/app.kubernetes.io~1instance")
                        .and_then(Value::as_str)
                        == Some(config.installation.as_str())
                    {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn named_intent(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        kind: RecordedKind,
        operation: String,
    ) -> Result<(NamedIntent, Value), &'static str> {
        if config.namespace != self.namespace
            || config.service_cluster_ip.is_none()
            || !crate::domain::hex_len(&operation, 32)
        {
            return Err("invalid_kubernetes_configuration");
        }
        let generated = workload(policy, plan, config)?;
        let mut object = match kind {
            RecordedKind::Service => generated.service,
            RecordedKind::RuntimeConfig => generated
                .config_map
                .ok_or("kubernetes_resource_not_required")?,
            RecordedKind::ProvisionedClaim => generated
                .pvc
                .ok_or("kubernetes_existing_claim_not_createable")?,
        };
        let name = object
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .filter(|name| dns_subdomain(name))
            .ok_or("invalid_kubernetes_configuration")?
            .to_owned();
        object["metadata"]["labels"][OPERATION_LABEL] = json!(operation);
        let object_digest = hex::encode(Sha256::digest(
            serde_json::to_vec(&object).map_err(|_| "invalid_kubernetes_configuration")?,
        ));
        Ok((
            NamedIntent {
                version: 1,
                origin: self.origin.clone(),
                namespace: self.namespace.clone(),
                installation: config.installation.clone(),
                kind,
                name,
                operation,
                object_digest,
            },
            object,
        ))
    }

    async fn inspect_recorded_resource(
        &self,
        intent: &NamedIntent,
        expected: &Value,
        config: &WorkloadConfig,
    ) -> Result<RecordedResource, &'static str> {
        let (resource, _, _) = intent.kind.names();
        let path = format!(
            "/api/v1/namespaces/{}/{resource}/{}",
            self.namespace, intent.name
        );
        let mut actual = self
            .get(path)
            .await?
            .ok_or("kubernetes_pending_unresolved")?;
        if actual
            .pointer("/metadata/deletionTimestamp")
            .is_some_and(|value| !value.is_null())
        {
            return Err("kubernetes_resource_changed");
        }
        let uid = object_uid(&actual, &intent.name, &self.namespace)?;
        if intent.kind == RecordedKind::ProvisionedClaim {
            normalize_bound_claim(&mut actual)?;
        }
        if !crate::kube_admission::matches_object(
            &actual,
            expected,
            config
                .service_cluster_ip
                .ok_or("invalid_kubernetes_configuration")?,
            true,
        ) {
            return Err("kubernetes_resource_changed");
        }
        Ok(RecordedResource {
            intent: intent.clone(),
            uid,
        })
    }

    fn commit_named_record(
        &self,
        directory: &Path,
        intent: &NamedIntent,
        observed: &RecordedResource,
    ) -> Result<(), &'static str> {
        let (_, intent_name, owner_name) = intent.kind.names();
        let record = NamedRecord {
            intent: intent.clone(),
            uid: observed.uid.clone(),
        };
        match crate::podman::write_private_record(directory, owner_name, &record) {
            Ok(()) => {}
            Err("podman_journal_exists") => {
                let existing: NamedRecord =
                    crate::podman::read_private_record(directory, owner_name)
                        .map_err(|_| "invalid_kubernetes_journal")?;
                if existing != record {
                    return Err("kubernetes_journal_mismatch");
                }
            }
            Err(_) => return Err("kubernetes_journal_failed"),
        }
        let current: NamedIntent = crate::podman::read_private_record(directory, intent_name)
            .map_err(|_| "invalid_kubernetes_journal")?;
        if &current != intent {
            return Err("kubernetes_journal_mismatch");
        }
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        rustix::fs::unlinkat(&dir, intent_name, rustix::fs::AtFlags::empty())
            .map_err(|_| "kubernetes_journal_failed")?;
        dir.sync_all().map_err(|_| "kubernetes_journal_failed")?;
        Ok(())
    }

    async fn create_named(
        &self,
        resource: &'static str,
        name: &str,
        object: Value,
    ) -> Result<String, &'static str> {
        let path = format!("/api/v1/namespaces/{}/{resource}", self.namespace);
        let (status, body) = self.request(Method::POST, path, Some(object)).await?;
        if status == StatusCode::CONFLICT {
            return Err("kubernetes_conflict");
        }
        if status != StatusCode::CREATED {
            return Err("kubernetes_request_failed");
        }
        object_uid(&body, name, &self.namespace)
    }

    /// Persist an import intent before creating a fixed, approved Job. The
    /// caller must hold the journal lock and serialize all lifecycle changes.
    /// Storage readiness, exclusive access and independent admission are caller
    /// prerequisites; API acceptance does not establish import completion.
    pub async fn create_recorded_import(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        import: &crate::kube_import::ImportJobConfig,
    ) -> Result<CreatedImport, &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        for name in [
            IMPORT_OWNER,
            IMPORT_DELETION,
            DEPLOYMENT_INTENT,
            DEPLOYMENT_OWNER,
            DEPLOYMENT_DELETION,
            CONFIG_DELETION,
        ] {
            match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_journal_exists"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let operation = crate::random().map_err(|_| "kubernetes_journal_failed")?[..32].to_owned();
        let (intent, object) = self.import_intent(policy, plan, config, import, operation)?;
        if !self.runtime_config_idle(config).await? {
            return Err("kubernetes_workload_active");
        }
        crate::podman::write_private_record(directory, IMPORT_INTENT, &intent)
            .map_err(|_| "kubernetes_journal_failed")?;
        let path = format!("/apis/batch/v1/namespaces/{}/jobs", self.namespace);
        let (status, body) = self
            .request(Method::POST, path, Some(object.clone()))
            .await?;
        if status == StatusCode::CONFLICT {
            return Err("kubernetes_conflict");
        }
        if status != StatusCode::CREATED {
            return Err("kubernetes_request_failed");
        }
        let name = format!("strix-{}-import", config.installation);
        let uid = object_uid(&body, &name, &self.namespace)?;
        let generation = body
            .pointer("/metadata/generation")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or("kubernetes_response_invalid")?;
        let (created, _) = self.inspect_import(&intent, &object, config).await?;
        if created.uid != uid || created.generation != generation {
            return Err("kubernetes_import_changed");
        }
        self.commit_import(directory, &intent, &created)?;
        Ok(created)
    }

    /// Reconcile an ambiguous create or an ownership record without adopting
    /// an unrecorded Job. A missing pending Job may still be in flight.
    pub async fn recover_recorded_import(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        import: &crate::kube_import::ImportJobConfig,
    ) -> Result<CreatedImport, &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        match rustix::fs::statat(&dir, IMPORT_DELETION, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err("kubernetes_deletion_pending"),
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err("kubernetes_journal_failed"),
        }
        let pending =
            match rustix::fs::statat(&dir, IMPORT_INTENT, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => true,
                Err(rustix::io::Errno::NOENT) => false,
                Err(_) => return Err("kubernetes_journal_failed"),
            };
        let record = if pending {
            None
        } else {
            Some(
                crate::podman::read_private_record::<DeploymentRecord>(directory, IMPORT_OWNER)
                    .map_err(|_| "invalid_kubernetes_journal")?,
            )
        };
        let intent = if let Some(record) = &record {
            record.intent.clone()
        } else {
            crate::podman::read_private_record::<DeploymentIntent>(directory, IMPORT_INTENT)
                .map_err(|_| "invalid_kubernetes_journal")?
        };
        let (expected, object) =
            self.import_intent(policy, plan, config, import, intent.operation.clone())?;
        if intent != expected {
            return Err("kubernetes_journal_mismatch");
        }
        let (created, _) = self.inspect_import(&intent, &object, config).await?;
        if let Some(record) = record {
            if record.uid != created.uid || record.generation != created.generation {
                return Err("kubernetes_import_changed");
            }
        } else {
            self.commit_import(directory, &intent, &created)?;
        }
        Ok(created)
    }

    /// Recover both the exact approved plan and worker action from protected
    /// journal records; unrecorded fixed-name Jobs are never adopted. The
    /// caller must hold the exclusive journal lock across all operations.
    pub async fn reconcile_import(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        config: &WorkloadConfig,
        import: &crate::kube_import::ImportJobConfig,
    ) -> Result<ReconciledImport, &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        let exists =
            |name| match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(_) => Err("kubernetes_journal_failed"),
            };
        let pending = exists(IMPORT_INTENT)?;
        let owner = exists(IMPORT_OWNER)?;
        let deleting = exists(IMPORT_DELETION)?;
        if pending && deleting {
            return Err("kubernetes_journal_mismatch");
        }
        if pending || owner || deleting {
            for name in [
                DEPLOYMENT_INTENT,
                DEPLOYMENT_OWNER,
                DEPLOYMENT_DELETION,
                CONFIG_DELETION,
            ] {
                if exists(name)? {
                    return Err("kubernetes_journal_mismatch");
                }
            }
        }
        let intent = if deleting {
            let record: ImportDeletionRecord =
                crate::podman::read_private_record(directory, IMPORT_DELETION)
                    .map_err(|_| "invalid_kubernetes_journal")?;
            Some(record.owner.intent)
        } else if pending {
            Some(
                crate::podman::read_private_record::<DeploymentIntent>(directory, IMPORT_INTENT)
                    .map_err(|_| "invalid_kubernetes_journal")?,
            )
        } else if owner {
            let record: DeploymentRecord =
                crate::podman::read_private_record(directory, IMPORT_OWNER)
                    .map_err(|_| "invalid_kubernetes_journal")?;
            Some(record.intent)
        } else {
            None
        };
        let Some(intent) = intent else {
            if config.namespace != self.namespace || !label(&config.installation) {
                return Err("invalid_kubernetes_configuration");
            }
            let path = format!(
                "/apis/batch/v1/namespaces/{}/jobs/strix-{}-import",
                self.namespace, config.installation
            );
            if self.get(path).await?.is_some() {
                return Err("kubernetes_unrecorded_import");
            }
            return Ok(ReconciledImport::Inactive);
        };
        let mut matches = Vec::new();
        for plan in policy.plans() {
            for action in [
                crate::kube_import::WorkerAction::Import,
                crate::kube_import::WorkerAction::Verify,
            ] {
                let mut candidate = import.clone();
                candidate.action = action;
                if self
                    .import_intent(policy, plan, config, &candidate, intent.operation.clone())
                    .is_ok_and(|(expected, _)| expected == intent)
                {
                    matches.push((plan.clone(), candidate));
                }
            }
        }
        if matches.len() != 1 {
            return Err("kubernetes_journal_mismatch");
        }
        let (plan, selected) = matches.pop().ok_or("kubernetes_journal_mismatch")?;
        if deleting {
            return if self
                .resume_import_deletion(directory, policy, &plan, config, &selected)
                .await?
            {
                Ok(ReconciledImport::Inactive)
            } else {
                Ok(ReconciledImport::Deleting {
                    plan: Box::new(plan),
                    action: selected.action,
                })
            };
        }
        let job = self
            .recover_recorded_import(directory, policy, &plan, config, &selected)
            .await?;
        Ok(ReconciledImport::Owned {
            plan: Box::new(plan),
            action: selected.action,
            job,
        })
    }

    /// Observe the recorded Job, rechecking its UID, generation and template.
    /// Completion alone does not verify storage integrity or Pod termination.
    pub async fn import_state(
        &self,
        job: &CreatedImport,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        import: &crate::kube_import::ImportJobConfig,
    ) -> Result<ImportState, &'static str> {
        let (expected, object) =
            self.import_intent(policy, plan, config, import, job.intent.operation.clone())?;
        if job.intent != expected {
            return Err("kubernetes_journal_mismatch");
        }
        let (observed, value) = self.inspect_import(&expected, &object, config).await?;
        if observed.uid != job.uid || observed.generation != job.generation {
            return Err("kubernetes_import_changed");
        }
        import_state(&value)
    }

    fn import_intent(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        import: &crate::kube_import::ImportJobConfig,
        operation: String,
    ) -> Result<(DeploymentIntent, Value), &'static str> {
        if config.namespace != self.namespace
            || config.service_cluster_ip.is_none()
            || !crate::domain::hex_len(&operation, 32)
        {
            return Err("invalid_kubernetes_configuration");
        }
        let mut object = crate::kube_import::import_job(policy, plan, config, import)?;
        object["metadata"]["labels"][OPERATION_LABEL] = json!(operation);
        let spec_digest = hex::encode(Sha256::digest(
            serde_json::to_vec(&object).map_err(|_| "invalid_kubernetes_configuration")?,
        ));
        Ok((
            DeploymentIntent {
                version: 1,
                origin: self.origin.clone(),
                namespace: self.namespace.clone(),
                installation: config.installation.clone(),
                operation,
                plan_digest: hex::encode(plan_digest(plan)?),
                spec_digest,
            },
            object,
        ))
    }

    async fn inspect_import(
        &self,
        intent: &DeploymentIntent,
        expected: &Value,
        config: &WorkloadConfig,
    ) -> Result<(CreatedImport, Value), &'static str> {
        let name = format!("strix-{}-import", config.installation);
        let path = format!("/apis/batch/v1/namespaces/{}/jobs/{name}", self.namespace);
        let value = self
            .get(path)
            .await?
            .ok_or("kubernetes_pending_unresolved")?;
        let uid = object_uid(&value, &name, &self.namespace)?;
        let generation = value
            .pointer("/metadata/generation")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or("kubernetes_response_invalid")?;
        if value
            .pointer("/metadata/deletionTimestamp")
            .is_some_and(|value| !value.is_null())
        {
            return Err("kubernetes_import_changed");
        }
        let normalized =
            crate::kube_admission::normalize_job(&value).ok_or("kubernetes_import_changed")?;
        if !crate::kube_admission::matches_object(
            &normalized,
            expected,
            config
                .service_cluster_ip
                .ok_or("invalid_kubernetes_configuration")?,
            true,
        ) {
            return Err("kubernetes_import_changed");
        }
        Ok((
            CreatedImport {
                intent: intent.clone(),
                uid,
                generation,
            },
            value,
        ))
    }

    fn commit_import(
        &self,
        directory: &Path,
        intent: &DeploymentIntent,
        created: &CreatedImport,
    ) -> Result<(), &'static str> {
        let record = DeploymentRecord {
            intent: intent.clone(),
            uid: created.uid.clone(),
            generation: created.generation,
        };
        match crate::podman::write_private_record(directory, IMPORT_OWNER, &record) {
            Ok(()) => {}
            Err("podman_journal_exists") => {
                let existing: DeploymentRecord =
                    crate::podman::read_private_record(directory, IMPORT_OWNER)
                        .map_err(|_| "invalid_kubernetes_journal")?;
                if existing != record {
                    return Err("kubernetes_journal_mismatch");
                }
            }
            Err(_) => return Err("kubernetes_journal_failed"),
        }
        let current: DeploymentIntent =
            crate::podman::read_private_record(directory, IMPORT_INTENT)
                .map_err(|_| "invalid_kubernetes_journal")?;
        if current != *intent {
            return Err("kubernetes_journal_mismatch");
        }
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        rustix::fs::unlinkat(&dir, IMPORT_INTENT, rustix::fs::AtFlags::empty())
            .map_err(|_| "kubernetes_journal_failed")?;
        dir.sync_all().map_err(|_| "kubernetes_journal_failed")
    }

    /// Persist the Job and currently observed Pod identities before requesting
    /// deletion. The caller holds the journal lock until retirement completes.
    pub async fn prepare_import_deletion(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        import: &crate::kube_import::ImportJobConfig,
        job: &CreatedImport,
    ) -> Result<(), &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        for name in [IMPORT_INTENT, IMPORT_DELETION] {
            match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_pending_unresolved"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let owner: DeploymentRecord = crate::podman::read_private_record(directory, IMPORT_OWNER)
            .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected, object) =
            self.import_intent(policy, plan, config, import, owner.intent.operation.clone())?;
        if owner.intent != expected
            || job.intent != expected
            || owner.uid != job.uid
            || owner.generation != job.generation
        {
            return Err("kubernetes_journal_mismatch");
        }
        let (observed, _) = self.inspect_import(&expected, &object, config).await?;
        if observed.uid != owner.uid || observed.generation != owner.generation {
            return Err("kubernetes_import_changed");
        }
        let pods = self
            .get(format!(
                "/api/v1/namespaces/{}/pods?limit=500",
                self.namespace
            ))
            .await?
            .ok_or("kubernetes_response_invalid")?;
        let pod_uids = import_pods(
            &pods,
            &self.namespace,
            &config.installation,
            &owner.uid,
            &[],
        )?;
        let record = ImportDeletionRecord { owner, pod_uids };
        crate::podman::write_private_record(directory, IMPORT_DELETION, &record)
            .map_err(|_| "kubernetes_journal_failed")
    }

    /// Retry a foreground, UID-preconditioned delete. Retire the journal only
    /// after repeated observations find neither the Job nor matching Pods.
    pub async fn resume_import_deletion(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        import: &crate::kube_import::ImportJobConfig,
    ) -> Result<bool, &'static str> {
        let record: ImportDeletionRecord =
            crate::podman::read_private_record(directory, IMPORT_DELETION)
                .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected, template) = self.import_intent(
            policy,
            plan,
            config,
            import,
            record.owner.intent.operation.clone(),
        )?;
        let valid_uid = |uid: &str| {
            !uid.is_empty()
                && uid.len() <= 128
                && uid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        };
        let unique: std::collections::BTreeSet<_> = record.pod_uids.iter().collect();
        if expected != record.owner.intent
            || !valid_uid(&record.owner.uid)
            || record.owner.generation == 0
            || record.pod_uids.len() > 128
            || unique.len() != record.pod_uids.len()
            || record.pod_uids.iter().any(|uid| !valid_uid(uid))
        {
            return Err("kubernetes_journal_mismatch");
        }
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        match rustix::fs::statat(&dir, IMPORT_INTENT, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err("kubernetes_pending_unresolved"),
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err("kubernetes_journal_failed"),
        }
        let owner_exists =
            match rustix::fs::statat(&dir, IMPORT_OWNER, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => {
                    let owner: DeploymentRecord =
                        crate::podman::read_private_record(directory, IMPORT_OWNER)
                            .map_err(|_| "invalid_kubernetes_journal")?;
                    if owner != record.owner {
                        return Err("kubernetes_journal_mismatch");
                    }
                    true
                }
                Err(rustix::io::Errno::NOENT) => false,
                Err(_) => return Err("kubernetes_journal_failed"),
            };
        let name = format!("strix-{}-import", config.installation);
        let path = format!("/apis/batch/v1/namespaces/{}/jobs/{name}", self.namespace);
        if let Some(actual) = self.get(path.clone()).await? {
            let normalized =
                crate::kube_admission::normalize_job(&actual).ok_or("kubernetes_import_changed")?;
            if object_uid(&actual, &name, &self.namespace)? != record.owner.uid
                || actual
                    .pointer("/metadata/generation")
                    .and_then(Value::as_u64)
                    != Some(record.owner.generation)
                || !crate::kube_admission::matches_object(
                    &normalized,
                    &template,
                    config
                        .service_cluster_ip
                        .ok_or("invalid_kubernetes_configuration")?,
                    true,
                )
            {
                return Err("kubernetes_import_changed");
            }
            if actual
                .pointer("/metadata/deletionTimestamp")
                .is_none_or(Value::is_null)
            {
                let options = json!({"apiVersion":"v1","kind":"DeleteOptions","propagationPolicy":"Foreground","preconditions":{"uid":record.owner.uid}});
                let (status, _) = self.request(Method::DELETE, path, Some(options)).await?;
                match status {
                    StatusCode::OK | StatusCode::ACCEPTED => {}
                    StatusCode::CONFLICT => return Err("kubernetes_conflict"),
                    _ => return Err("kubernetes_request_failed"),
                }
            }
            return Ok(false);
        }
        for _ in 0..2 {
            let pods = self
                .get(format!(
                    "/api/v1/namespaces/{}/pods?limit=500",
                    self.namespace
                ))
                .await?
                .ok_or("kubernetes_response_invalid")?;
            if !import_pods(
                &pods,
                &self.namespace,
                &config.installation,
                &record.owner.uid,
                &record.pod_uids,
            )?
            .is_empty()
            {
                return Ok(false);
            }
            if self.get(path.clone()).await?.is_some() {
                return Err("kubernetes_import_changed");
            }
        }
        let current: ImportDeletionRecord =
            crate::podman::read_private_record(directory, IMPORT_DELETION)
                .map_err(|_| "invalid_kubernetes_journal")?;
        if current != record {
            return Err("kubernetes_journal_mismatch");
        }
        if owner_exists {
            let owner: DeploymentRecord =
                crate::podman::read_private_record(directory, IMPORT_OWNER)
                    .map_err(|_| "invalid_kubernetes_journal")?;
            if owner != record.owner {
                return Err("kubernetes_journal_mismatch");
            }
            rustix::fs::unlinkat(&dir, IMPORT_OWNER, rustix::fs::AtFlags::empty())
                .map_err(|_| "kubernetes_journal_failed")?;
            dir.sync_all().map_err(|_| "kubernetes_journal_failed")?;
        }
        rustix::fs::unlinkat(&dir, IMPORT_DELETION, rustix::fs::AtFlags::empty())
            .map_err(|_| "kubernetes_journal_failed")?;
        dir.sync_all().map_err(|_| "kubernetes_journal_failed")?;
        Ok(true)
    }

    /// Submit the fixed Deployment for an exact approved plan. Independent
    /// admission enforcement, staged storage and operation serialization are
    /// prerequisites outside this experimental primitive. A successful create
    /// does not establish that the model is ready or even scheduled.
    pub async fn create_deployment(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<CreatedDeployment, &'static str> {
        if config.namespace != self.namespace {
            return Err("invalid_kubernetes_configuration");
        }
        let deployment = workload(policy, plan, config)?.deployment;
        self.submit_deployment(plan, config, deployment).await
    }

    async fn submit_deployment(
        &self,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        deployment: Value,
    ) -> Result<CreatedDeployment, &'static str> {
        let name = format!("strix-{}", config.installation);
        let path = format!("/apis/apps/v1/namespaces/{}/deployments", self.namespace);
        let (status, body) = self.request(Method::POST, path, Some(deployment)).await?;
        if status == StatusCode::CONFLICT {
            return Err("kubernetes_conflict");
        }
        if status != StatusCode::CREATED {
            return Err("kubernetes_request_failed");
        }
        let uid = object_uid(&body, &name, &self.namespace)?;
        let generation = body
            .pointer("/metadata/generation")
            .and_then(Value::as_u64)
            .filter(|generation| *generation > 0)
            .ok_or("kubernetes_response_invalid")?;
        Ok(CreatedDeployment {
            origin: self.origin.clone(),
            namespace: self.namespace.clone(),
            name,
            uid,
            generation,
            plan_digest: plan_digest(plan)?,
        })
    }

    /// Persist a unique intent before creating an approved Deployment. The
    /// caller must hold an exclusive journal lock and serialize all lifecycle
    /// changes. An ambiguous API result leaves the intent for reconciliation.
    pub async fn create_recorded_deployment(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<CreatedDeployment, &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        for name in [
            DEPLOYMENT_OWNER,
            DEPLOYMENT_DELETION,
            CONFIG_DELETION,
            IMPORT_INTENT,
            IMPORT_OWNER,
            IMPORT_DELETION,
        ] {
            match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_journal_exists"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let operation = crate::random().map_err(|_| "kubernetes_journal_failed")?[..32].to_owned();
        let (intent, object) = self.deployment_intent(policy, plan, config, operation)?;
        crate::podman::write_private_record(directory, DEPLOYMENT_INTENT, &intent)
            .map_err(|_| "kubernetes_journal_failed")?;
        let created = self.submit_deployment(plan, config, object.clone()).await?;
        let observed = self
            .inspect_recorded_deployment(plan, config, &intent, &object)
            .await?;
        if observed.uid != created.uid || observed.generation != created.generation {
            return Err("kubernetes_deployment_changed");
        }
        self.commit_deployment_record(directory, &intent, &observed)?;
        Ok(observed)
    }

    /// Recover an interrupted create only if the unique intent, approved plan,
    /// current settings and observed Deployment all agree. Absence remains
    /// unresolved because the original create may still be in flight.
    pub async fn recover_pending_deployment(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<CreatedDeployment, &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        for name in [DEPLOYMENT_DELETION, CONFIG_DELETION] {
            match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_deletion_pending"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let intent: DeploymentIntent =
            crate::podman::read_private_record(directory, DEPLOYMENT_INTENT)
                .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected_intent, object) =
            self.deployment_intent(policy, plan, config, intent.operation.clone())?;
        if intent != expected_intent {
            return Err("kubernetes_journal_mismatch");
        }
        let observed = self
            .inspect_recorded_deployment(plan, config, &intent, &object)
            .await?;
        self.commit_deployment_record(directory, &intent, &observed)?;
        Ok(observed)
    }

    /// Recover a previously committed Deployment only after checking its UID,
    /// generation and full approved template against the current API object.
    pub async fn recover_recorded_deployment(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<CreatedDeployment, &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        for name in [DEPLOYMENT_INTENT, DEPLOYMENT_DELETION] {
            match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_pending_unresolved"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let record: DeploymentRecord =
            crate::podman::read_private_record(directory, DEPLOYMENT_OWNER)
                .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected_intent, object) =
            self.deployment_intent(policy, plan, config, record.intent.operation.clone())?;
        if record.intent != expected_intent {
            return Err("kubernetes_journal_mismatch");
        }
        let observed = self
            .inspect_recorded_deployment(plan, config, &record.intent, &object)
            .await?;
        if observed.uid != record.uid || observed.generation != record.generation {
            return Err("kubernetes_deployment_changed");
        }
        Ok(observed)
    }

    /// Reconstruct a workload from the protected journal and approved plans.
    /// The caller holds the exclusive journal lock across reconciliation and
    /// subsequent lifecycle operations. An unrecorded Deployment is an error.
    pub async fn reconcile_deployment(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        config: &WorkloadConfig,
    ) -> Result<ReconciledDeployment, &'static str> {
        self.reconcile_deployment_matching(directory, policy, config, |_| true)
            .await
    }

    pub(crate) async fn reconcile_deployment_matching(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        config: &WorkloadConfig,
        allowed: impl FnOnce(&str) -> bool,
    ) -> Result<ReconciledDeployment, &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        let exists =
            |name| match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(_) => Err("kubernetes_journal_failed"),
            };
        let pending = exists(DEPLOYMENT_INTENT)?;
        let owner = exists(DEPLOYMENT_OWNER)?;
        let deleting = exists(DEPLOYMENT_DELETION)?;
        if exists(CONFIG_DELETION)? {
            return Err("kubernetes_deletion_pending");
        }
        if pending && deleting {
            return Err("kubernetes_journal_mismatch");
        }
        let intent = if deleting {
            let record: DeletionRecord =
                crate::podman::read_private_record(directory, DEPLOYMENT_DELETION)
                    .map_err(|_| "invalid_kubernetes_journal")?;
            Some(record.owner.intent)
        } else if pending {
            Some(
                crate::podman::read_private_record::<DeploymentIntent>(
                    directory,
                    DEPLOYMENT_INTENT,
                )
                .map_err(|_| "invalid_kubernetes_journal")?,
            )
        } else if owner {
            let record: DeploymentRecord =
                crate::podman::read_private_record(directory, DEPLOYMENT_OWNER)
                    .map_err(|_| "invalid_kubernetes_journal")?;
            Some(record.intent)
        } else {
            None
        };
        let Some(intent) = intent else {
            if config.namespace != self.namespace || !label(&config.installation) {
                return Err("invalid_kubernetes_configuration");
            }
            if self
                .deployment(&format!("strix-{}", config.installation))
                .await?
                .is_some()
            {
                return Err("kubernetes_unrecorded_deployment");
            }
            return Ok(ReconciledDeployment::Inactive);
        };
        let mut matches = policy.plans().iter().filter(|plan| {
            self.deployment_intent(policy, plan, config, intent.operation.clone())
                .is_ok_and(|(expected, _)| expected == intent)
        });
        let plan = matches.next().ok_or("kubernetes_journal_mismatch")?.clone();
        if matches.next().is_some() {
            return Err("kubernetes_journal_mismatch");
        }
        if !allowed(&plan.profile.id) {
            return Err("switch_unexpected_owned_profile");
        }
        if deleting {
            return if self
                .resume_recorded_deletion(directory, policy, &plan, config)
                .await?
            {
                Ok(ReconciledDeployment::Inactive)
            } else {
                Ok(ReconciledDeployment::Deleting {
                    plan: Box::new(plan),
                })
            };
        }
        let deployment = if pending {
            self.recover_pending_deployment(directory, policy, &plan, config)
                .await?
        } else {
            self.recover_recorded_deployment(directory, policy, &plan, config)
                .await?
        };
        Ok(ReconciledDeployment::Owned {
            plan: Box::new(plan),
            deployment,
        })
    }

    fn deployment_intent(
        &self,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        operation: String,
    ) -> Result<(DeploymentIntent, Value), &'static str> {
        if config.namespace != self.namespace
            || config.service_cluster_ip.is_none()
            || !crate::domain::hex_len(&operation, 32)
        {
            return Err("invalid_kubernetes_configuration");
        }
        let mut object = workload(policy, plan, config)?.deployment;
        object["metadata"]["labels"][OPERATION_LABEL] = json!(operation);
        let spec_digest = hex::encode(Sha256::digest(
            serde_json::to_vec(&object).map_err(|_| "invalid_kubernetes_configuration")?,
        ));
        let intent = DeploymentIntent {
            version: 1,
            origin: self.origin.clone(),
            namespace: self.namespace.clone(),
            installation: config.installation.clone(),
            operation,
            plan_digest: hex::encode(plan_digest(plan)?),
            spec_digest,
        };
        Ok((intent, object))
    }

    async fn inspect_recorded_deployment(
        &self,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        intent: &DeploymentIntent,
        expected: &Value,
    ) -> Result<CreatedDeployment, &'static str> {
        let name = format!("strix-{}", config.installation);
        let actual = self
            .deployment(&name)
            .await?
            .ok_or("kubernetes_pending_unresolved")?;
        if actual
            .pointer("/metadata/deletionTimestamp")
            .is_some_and(|value| !value.is_null())
            || !crate::kube_admission::matches_object(
                &actual,
                expected,
                config
                    .service_cluster_ip
                    .ok_or("invalid_kubernetes_configuration")?,
                true,
            )
        {
            return Err("kubernetes_deployment_changed");
        }
        let uid = object_uid(&actual, &name, &self.namespace)?;
        let generation = actual
            .pointer("/metadata/generation")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or("kubernetes_response_invalid")?;
        Ok(CreatedDeployment {
            origin: intent.origin.clone(),
            namespace: self.namespace.clone(),
            name,
            uid,
            generation,
            plan_digest: plan_digest(plan)?,
        })
    }

    fn commit_deployment_record(
        &self,
        directory: &Path,
        intent: &DeploymentIntent,
        deployment: &CreatedDeployment,
    ) -> Result<(), &'static str> {
        let record = DeploymentRecord {
            intent: intent.clone(),
            uid: deployment.uid.clone(),
            generation: deployment.generation,
        };
        match crate::podman::write_private_record(directory, DEPLOYMENT_OWNER, &record) {
            Ok(()) => {}
            Err("podman_journal_exists") => {
                let existing: DeploymentRecord =
                    crate::podman::read_private_record(directory, DEPLOYMENT_OWNER)
                        .map_err(|_| "invalid_kubernetes_journal")?;
                if existing != record {
                    return Err("kubernetes_journal_mismatch");
                }
            }
            Err(_) => return Err("kubernetes_journal_failed"),
        }
        let current: DeploymentIntent =
            crate::podman::read_private_record(directory, DEPLOYMENT_INTENT)
                .map_err(|_| "invalid_kubernetes_journal")?;
        if &current != intent {
            return Err("kubernetes_journal_mismatch");
        }
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        rustix::fs::unlinkat(&dir, DEPLOYMENT_INTENT, rustix::fs::AtFlags::empty())
            .map_err(|_| "kubernetes_journal_failed")?;
        dir.sync_all().map_err(|_| "kubernetes_journal_failed")?;
        Ok(())
    }

    /// Check controller availability before and after the provider reports the
    /// approved alias. This is not full readiness: callers must independently
    /// enforce workload admission and artifact integrity, account for changes
    /// between observations, and serialize operations.
    pub async fn verify_available_identity(
        &self,
        deployment: &CreatedDeployment,
        service: &CreatedService,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        probe: &crate::provider::ProviderProbe,
    ) -> Result<(), &'static str> {
        policy.authorize(plan)?;
        if deployment.plan_digest != plan_digest(plan)?
            || service.plan_digest != deployment.plan_digest
        {
            return Err("kubernetes_plan_changed");
        }
        if service.origin != self.origin
            || service.namespace != self.namespace
            || service.name != deployment.name
        {
            return Err("invalid_kubernetes_capability");
        }
        if self.deployment_state(deployment).await? != DeploymentState::Available {
            return Err("kubernetes_not_available");
        }
        self.verify_service(service, probe.address()).await?;
        self.verify_service_backend(service, deployment).await?;
        probe.verify_health(policy, plan).await?;
        probe.verify_identity(policy, plan).await?;
        if self.deployment_state(deployment).await? != DeploymentState::Available {
            return Err("kubernetes_not_available");
        }
        self.verify_service(service, probe.address()).await?;
        self.verify_service_backend(service, deployment).await?;
        Ok(())
    }

    /// Observe request counters only while the same approved workload and
    /// Service are observed around the sample. This does not quiesce traffic.
    pub async fn provider_metrics(
        &self,
        deployment: &CreatedDeployment,
        service: &CreatedService,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        probe: &crate::provider::ProviderProbe,
    ) -> Result<crate::provider::ProviderMetrics, &'static str> {
        self.verify_available_identity(deployment, service, policy, plan, probe)
            .await?;
        let metrics = probe.metrics(policy, plan).await?;
        if self.deployment_state(deployment).await? != DeploymentState::Available {
            return Err("kubernetes_not_available");
        }
        self.verify_service(service, probe.address()).await?;
        self.verify_service_backend(service, deployment).await?;
        Ok(metrics)
    }

    async fn verify_service(
        &self,
        expected: &CreatedService,
        address: std::net::SocketAddr,
    ) -> Result<(), &'static str> {
        let path = format!(
            "/api/v1/namespaces/{}/services/{}",
            self.namespace, expected.name
        );
        let service = self.get(path).await?.ok_or("kubernetes_service_changed")?;
        check_service(&service, expected, address)
    }

    async fn verify_service_backend(
        &self,
        service: &CreatedService,
        deployment: &CreatedDeployment,
    ) -> Result<(), &'static str> {
        let path = format!(
            "/apis/discovery.k8s.io/v1/namespaces/{}/endpointslices?labelSelector=kubernetes.io%2Fservice-name%3D{}",
            self.namespace, service.name
        );
        let slices = self.get(path).await?.ok_or("kubernetes_backend_changed")?;
        let (pod_name, pod_uid, addresses) = endpoint_target(&slices, service)?;
        let pod_path = format!("/api/v1/namespaces/{}/pods/{pod_name}", self.namespace);
        let pod = self
            .get(pod_path)
            .await?
            .ok_or("kubernetes_backend_changed")?;
        if object_uid(&pod, &pod_name, &self.namespace)? != pod_uid
            || pod
                .pointer("/metadata/deletionTimestamp")
                .is_some_and(|v| !v.is_null())
            || pod.pointer("/status/phase").and_then(Value::as_str) != Some("Running")
            || !pod_has_addresses(&pod, &addresses)
        {
            return Err("kubernetes_backend_changed");
        }
        let (replicaset_name, replicaset_uid) = controller_owner(&pod, "apps/v1", "ReplicaSet")?;
        let path = format!(
            "/apis/apps/v1/namespaces/{}/replicasets/{replicaset_name}",
            self.namespace
        );
        let replicaset = self.get(path).await?.ok_or("kubernetes_backend_changed")?;
        if object_uid(&replicaset, &replicaset_name, &self.namespace)? != replicaset_uid
            || replicaset
                .pointer("/metadata/deletionTimestamp")
                .is_some_and(|v| !v.is_null())
        {
            return Err("kubernetes_backend_changed");
        }
        let (owner_name, owner_uid) = controller_owner(&replicaset, "apps/v1", "Deployment")?;
        if owner_name != deployment.name || owner_uid != deployment.uid {
            return Err("kubernetes_backend_changed");
        }
        Ok(())
    }
}

fn controller_owner(
    value: &Value,
    api: &str,
    kind: &str,
) -> Result<(String, String), &'static str> {
    let owners = value
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .ok_or("kubernetes_backend_changed")?;
    let mut matches = owners
        .iter()
        .filter(|owner| owner.get("controller").and_then(Value::as_bool) == Some(true));
    let owner = matches.next().ok_or("kubernetes_backend_changed")?;
    if matches.next().is_some()
        || owner.get("apiVersion").and_then(Value::as_str) != Some(api)
        || owner.get("kind").and_then(Value::as_str) != Some(kind)
    {
        return Err("kubernetes_backend_changed");
    }
    let name = owner
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| dns_subdomain(name))
        .ok_or("kubernetes_backend_changed")?;
    let uid = owner
        .get("uid")
        .and_then(Value::as_str)
        .filter(|uid| {
            !uid.is_empty()
                && uid.len() <= 128
                && uid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .ok_or("kubernetes_backend_changed")?;
    Ok((name.into(), uid.into()))
}

fn endpoint_target(
    slices: &Value,
    service: &CreatedService,
) -> Result<(String, String, Vec<IpAddr>), &'static str> {
    if slices
        .pointer("/metadata/continue")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return Err("kubernetes_backend_changed");
    }
    let items = slices
        .get("items")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty() && items.len() <= 2)
        .ok_or("kubernetes_backend_changed")?;
    let mut identity: Option<(String, String)> = None;
    let mut addresses = Vec::new();
    let mut families = std::collections::BTreeSet::new();
    for slice in items {
        if slice.pointer("/metadata/namespace").and_then(Value::as_str)
            != Some(service.namespace.as_str())
            || slice
                .pointer("/metadata/labels/kubernetes.io~1service-name")
                .and_then(Value::as_str)
                != Some(service.name.as_str())
            || controller_owner(slice, "v1", "Service")?
                != (service.name.clone(), service.uid.clone())
        {
            return Err("kubernetes_backend_changed");
        }
        let ports = slice
            .get("ports")
            .and_then(Value::as_array)
            .filter(|p| p.len() == 1)
            .ok_or("kubernetes_backend_changed")?;
        if ports[0]["name"] != "inference"
            || ports[0]["protocol"] != "TCP"
            || ports[0]["port"].as_u64() != Some(8080)
        {
            return Err("kubernetes_backend_changed");
        }
        let endpoints = slice
            .get("endpoints")
            .and_then(Value::as_array)
            .filter(|e| e.len() == 1)
            .ok_or("kubernetes_backend_changed")?;
        let endpoint = &endpoints[0];
        if endpoint
            .pointer("/conditions/ready")
            .and_then(Value::as_bool)
            != Some(true)
            || endpoint
                .pointer("/conditions/terminating")
                .and_then(Value::as_bool)
                == Some(true)
            || endpoint.pointer("/targetRef/kind").and_then(Value::as_str) != Some("Pod")
            || endpoint
                .pointer("/targetRef/namespace")
                .and_then(Value::as_str)
                != Some(service.namespace.as_str())
        {
            return Err("kubernetes_backend_changed");
        }
        let name = endpoint
            .pointer("/targetRef/name")
            .and_then(Value::as_str)
            .filter(|name| dns_subdomain(name))
            .ok_or("kubernetes_backend_changed")?;
        let uid = endpoint
            .pointer("/targetRef/uid")
            .and_then(Value::as_str)
            .filter(|uid| {
                !uid.is_empty()
                    && uid.len() <= 128
                    && uid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            .ok_or("kubernetes_backend_changed")?;
        let family = slice
            .get("addressType")
            .and_then(Value::as_str)
            .filter(|family| ["IPv4", "IPv6"].contains(family))
            .ok_or("kubernetes_backend_changed")?;
        if !families.insert(family) {
            return Err("kubernetes_backend_changed");
        }
        let new_identity = (name.to_owned(), uid.to_owned());
        if identity
            .as_ref()
            .is_some_and(|previous| previous != &new_identity)
        {
            return Err("kubernetes_backend_changed");
        }
        identity = Some(new_identity);
        let endpoint_addresses = endpoint
            .get("addresses")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty() && a.len() <= 2)
            .ok_or("kubernetes_backend_changed")?;
        for address in endpoint_addresses {
            let ip = address
                .as_str()
                .and_then(|value| value.parse::<IpAddr>().ok())
                .ok_or("kubernetes_backend_changed")?;
            if (family == "IPv4") != ip.is_ipv4() || addresses.contains(&ip) {
                return Err("kubernetes_backend_changed");
            }
            addresses.push(ip);
        }
    }
    let (name, uid) = identity.ok_or("kubernetes_backend_changed")?;
    Ok((name, uid, addresses))
}

fn pod_has_addresses(pod: &Value, addresses: &[IpAddr]) -> bool {
    let mut pod_addresses = Vec::new();
    if let Some(primary) = pod
        .pointer("/status/podIP")
        .and_then(Value::as_str)
        .and_then(|v| v.parse::<IpAddr>().ok())
    {
        pod_addresses.push(primary);
    }
    if let Some(ips) = pod.pointer("/status/podIPs").and_then(Value::as_array) {
        if ips.len() > 2 {
            return false;
        }
        for ip in ips {
            let Some(ip) = ip
                .get("ip")
                .and_then(Value::as_str)
                .and_then(|v| v.parse::<IpAddr>().ok())
            else {
                return false;
            };
            if !pod_addresses.contains(&ip) {
                pod_addresses.push(ip);
            }
        }
    }
    !pod_addresses.is_empty() && addresses.iter().all(|ip| pod_addresses.contains(ip))
}

fn check_service(
    service: &Value,
    expected: &CreatedService,
    address: std::net::SocketAddr,
) -> Result<(), &'static str> {
    if object_uid(service, &expected.name, &expected.namespace)? != expected.uid
        || service.pointer("/spec/type").and_then(Value::as_str) != Some("ClusterIP")
        || service.pointer("/spec/selector") != Some(&expected.selector)
        || service
            .pointer("/spec/clusterIP")
            .and_then(Value::as_str)
            .and_then(|ip| ip.parse::<IpAddr>().ok())
            != Some(address.ip())
        || address.port() != expected.port
    {
        return Err("kubernetes_service_changed");
    }
    let ports = service
        .pointer("/spec/ports")
        .and_then(Value::as_array)
        .ok_or("kubernetes_response_invalid")?;
    if ports.len() != 1
        || ports[0]["name"] != "inference"
        || ports[0]["protocol"] != "TCP"
        || ports[0]["port"].as_u64() != Some(expected.port as u64)
        || ports[0]["targetPort"] != "inference"
    {
        return Err("kubernetes_service_changed");
    }
    Ok(())
}

impl ClusterClient {
    /// Report Kubernetes controller progress for the original Deployment UID.
    pub async fn deployment_state(
        &self,
        deployment: &CreatedDeployment,
    ) -> Result<DeploymentState, &'static str> {
        if deployment.origin != self.origin
            || deployment.namespace != self.namespace
            || !label(&deployment.name)
        {
            return Err("invalid_kubernetes_capability");
        }
        let value = self.deployment(&deployment.name).await?;
        deployment_state(value.as_ref(), deployment)
    }

    /// Request foreground deletion of a Deployment created by this client.
    /// UID preconditions prevent deleting a replacement bearing the same name.
    /// An accepted deletion is not proof that its Pods have terminated.
    pub async fn delete_created(&self, deployment: &CreatedDeployment) -> Result<(), &'static str> {
        if deployment.origin != self.origin
            || deployment.namespace != self.namespace
            || !label(&deployment.name)
        {
            return Err("invalid_kubernetes_capability");
        }
        let path = format!(
            "/apis/apps/v1/namespaces/{}/deployments/{}",
            self.namespace, deployment.name
        );
        let options = json!({"apiVersion":"v1","kind":"DeleteOptions","propagationPolicy":"Foreground","preconditions":{"uid":deployment.uid}});
        let (status, _) = self.request(Method::DELETE, path, Some(options)).await?;
        match status {
            StatusCode::OK | StatusCode::ACCEPTED => Ok(()),
            StatusCode::CONFLICT => Err("kubernetes_conflict"),
            _ => Err("kubernetes_request_failed"),
        }
    }

    /// Record dependent ReplicaSet UIDs before requesting deletion. The caller
    /// must serialize workload operations and independently enforce immutable
    /// managed labels and ownership through cluster admission.
    pub async fn prepare_deletion(
        &self,
        deployment: &CreatedDeployment,
        installation: &str,
    ) -> Result<DeletionFence, &'static str> {
        if deployment.origin != self.origin
            || deployment.namespace != self.namespace
            || !label(installation)
            || deployment.name != format!("strix-{installation}")
        {
            return Err("invalid_kubernetes_capability");
        }
        let value = self
            .deployment(&deployment.name)
            .await?
            .ok_or("kubernetes_deployment_missing")?;
        if object_uid(&value, &deployment.name, &self.namespace)? != deployment.uid {
            return Err("kubernetes_deployment_changed");
        }
        let replicasets = self.list_replicasets().await?;
        let replica_uids = owned_replicasets(
            &replicasets,
            &self.namespace,
            &deployment.name,
            &deployment.uid,
        )?;
        Ok(DeletionFence {
            origin: self.origin.clone(),
            namespace: self.namespace.clone(),
            deployment_name: deployment.name.clone(),
            deployment_uid: deployment.uid.clone(),
            installation: installation.into(),
            replica_uids,
        })
    }

    /// Save the deletion fence before any delete request. The caller must keep
    /// exclusive ownership of the journal across all lifecycle operations.
    pub async fn prepare_recorded_deletion(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
        deployment: &CreatedDeployment,
    ) -> Result<(), &'static str> {
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        for name in [DEPLOYMENT_INTENT, DEPLOYMENT_DELETION] {
            match rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("kubernetes_pending_unresolved"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("kubernetes_journal_failed"),
            }
        }
        let owner: DeploymentRecord =
            crate::podman::read_private_record(directory, DEPLOYMENT_OWNER)
                .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected, _) =
            self.deployment_intent(policy, plan, config, owner.intent.operation.clone())?;
        if owner.intent != expected
            || owner.uid != deployment.uid
            || owner.generation != deployment.generation
            || deployment.origin != self.origin
            || deployment.namespace != self.namespace
            || deployment.name != format!("strix-{}", config.installation)
            || deployment.plan_digest != plan_digest(plan)?
        {
            return Err("kubernetes_journal_mismatch");
        }
        let fence = self
            .prepare_deletion(deployment, &config.installation)
            .await?;
        let record = DeletionRecord { owner, fence };
        crate::podman::write_private_record(directory, DEPLOYMENT_DELETION, &record)
            .map_err(|_| "kubernetes_journal_failed")
    }

    /// Resume a recorded deletion after a response loss or console restart.
    /// Returns true only after the Deployment and observed dependents are gone
    /// and both journal records have been durably retired.
    pub async fn resume_recorded_deletion(
        &self,
        directory: &Path,
        policy: &ApprovalPolicy,
        plan: &ApprovedPlan,
        config: &WorkloadConfig,
    ) -> Result<bool, &'static str> {
        let record: DeletionRecord =
            crate::podman::read_private_record(directory, DEPLOYMENT_DELETION)
                .map_err(|_| "invalid_kubernetes_journal")?;
        let (expected, template) =
            self.deployment_intent(policy, plan, config, record.owner.intent.operation.clone())?;
        let fence = &record.fence;
        if record.owner.intent != expected
            || fence.origin != self.origin
            || fence.namespace != self.namespace
            || fence.installation != config.installation
            || fence.deployment_name != format!("strix-{}", config.installation)
            || fence.deployment_uid != record.owner.uid
            || record.owner.uid.is_empty()
            || record.owner.uid.len() > 128
            || !record
                .owner
                .uid
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || record.owner.generation == 0
            || fence.replica_uids.len() > 128
            || fence.replica_uids.iter().any(|uid| {
                uid.is_empty()
                    || uid.len() > 128
                    || !uid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
        {
            return Err("kubernetes_journal_mismatch");
        }
        let unique: std::collections::BTreeSet<_> = fence.replica_uids.iter().collect();
        if unique.len() != fence.replica_uids.len() {
            return Err("kubernetes_journal_mismatch");
        }
        let dir =
            crate::podman::journal_dir(directory).map_err(|_| "invalid_kubernetes_journal")?;
        match rustix::fs::statat(
            &dir,
            DEPLOYMENT_INTENT,
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => return Err("kubernetes_pending_unresolved"),
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err("kubernetes_journal_failed"),
        }
        let owner_exists = match rustix::fs::statat(
            &dir,
            DEPLOYMENT_OWNER,
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => {
                let current: DeploymentRecord =
                    crate::podman::read_private_record(directory, DEPLOYMENT_OWNER)
                        .map_err(|_| "invalid_kubernetes_journal")?;
                if current != record.owner {
                    return Err("kubernetes_journal_mismatch");
                }
                true
            }
            Err(rustix::io::Errno::NOENT) => false,
            Err(_) => return Err("kubernetes_journal_failed"),
        };
        if let Some(actual) = self.deployment(&fence.deployment_name).await? {
            if object_uid(&actual, &fence.deployment_name, &self.namespace)? != record.owner.uid
                || actual
                    .pointer("/metadata/generation")
                    .and_then(Value::as_u64)
                    != Some(record.owner.generation)
                || !crate::kube_admission::matches_object(
                    &actual,
                    &template,
                    config
                        .service_cluster_ip
                        .ok_or("invalid_kubernetes_configuration")?,
                    true,
                )
            {
                return Err("kubernetes_deployment_changed");
            }
            if actual
                .pointer("/metadata/deletionTimestamp")
                .is_none_or(Value::is_null)
            {
                let capability = CreatedDeployment {
                    origin: self.origin.clone(),
                    namespace: self.namespace.clone(),
                    name: fence.deployment_name.clone(),
                    uid: record.owner.uid.clone(),
                    generation: record.owner.generation,
                    plan_digest: plan_digest(plan)?,
                };
                self.delete_created(&capability).await?;
            }
            return Ok(false);
        }
        if !self.deletion_settled(fence).await? {
            return Ok(false);
        }
        let current: DeletionRecord =
            crate::podman::read_private_record(directory, DEPLOYMENT_DELETION)
                .map_err(|_| "invalid_kubernetes_journal")?;
        if current != record {
            return Err("kubernetes_journal_mismatch");
        }
        if owner_exists {
            let current_owner: DeploymentRecord =
                crate::podman::read_private_record(directory, DEPLOYMENT_OWNER)
                    .map_err(|_| "invalid_kubernetes_journal")?;
            if current_owner != record.owner {
                return Err("kubernetes_journal_mismatch");
            }
            rustix::fs::unlinkat(&dir, DEPLOYMENT_OWNER, rustix::fs::AtFlags::empty())
                .map_err(|_| "kubernetes_journal_failed")?;
            dir.sync_all().map_err(|_| "kubernetes_journal_failed")?;
        }
        rustix::fs::unlinkat(&dir, DEPLOYMENT_DELETION, rustix::fs::AtFlags::empty())
            .map_err(|_| "kubernetes_journal_failed")?;
        dir.sync_all().map_err(|_| "kubernetes_journal_failed")?;
        Ok(true)
    }

    /// Check that the original Deployment, its captured ReplicaSets and any
    /// identified Pods are gone. A true result is an API observation, not proof
    /// of GPU memory release or a substitute for independent admission policy.
    pub async fn deletion_settled(&self, fence: &DeletionFence) -> Result<bool, &'static str> {
        if fence.origin != self.origin
            || fence.namespace != self.namespace
            || !label(&fence.installation)
            || fence.deployment_name != format!("strix-{}", fence.installation)
        {
            return Err("invalid_kubernetes_capability");
        }
        if let Some(value) = self.deployment(&fence.deployment_name).await? {
            if object_uid(&value, &fence.deployment_name, &self.namespace)? != fence.deployment_uid
            {
                return Err("kubernetes_deployment_changed");
            }
            return Ok(false);
        }
        let replicasets = self.list_replicasets().await?;
        let pods = self
            .get(format!(
                "/api/v1/namespaces/{}/pods?limit=500",
                self.namespace
            ))
            .await?
            .ok_or("kubernetes_response_invalid")?;
        if !dependents_absent(&replicasets, &pods, fence)? {
            return Ok(false);
        }
        // Detect a replacement or newly observed controller after the lists.
        if self.deployment(&fence.deployment_name).await?.is_some() {
            return Err("kubernetes_deployment_changed");
        }
        let replicasets = self.list_replicasets().await?;
        let pods = self
            .get(format!(
                "/api/v1/namespaces/{}/pods?limit=500",
                self.namespace
            ))
            .await?
            .ok_or("kubernetes_response_invalid")?;
        if !dependents_absent(&replicasets, &pods, fence)? {
            return Ok(false);
        }
        if self.deployment(&fence.deployment_name).await?.is_some() {
            return Err("kubernetes_deployment_changed");
        }
        Ok(true)
    }

    /// Observe installation-labeled inference dependents before starting a
    /// worker or replacement. This is not an atomic snapshot or storage lock.
    pub async fn inference_dependents_absent(
        &self,
        config: &WorkloadConfig,
        import_uid: Option<&str>,
    ) -> Result<bool, &'static str> {
        if config.namespace != self.namespace || !label(&config.installation) {
            return Err("invalid_kubernetes_configuration");
        }
        let name = format!("strix-{}", config.installation);
        let claim = match &config.storage {
            crate::orchestration::KubernetesStorage::Existing { claim }
            | crate::orchestration::KubernetesStorage::Provision { claim, .. } => claim,
        };
        for _ in 0..2 {
            if self.deployment(&name).await?.is_some() {
                return Ok(false);
            }
            let replicasets = self.list_replicasets().await?;
            let pods = self
                .get(format!(
                    "/api/v1/namespaces/{}/pods?limit=500",
                    self.namespace
                ))
                .await?
                .ok_or("kubernetes_response_invalid")?;
            if !unrecorded_dependents_absent(
                &replicasets,
                &pods,
                &self.namespace,
                &config.installation,
                claim,
                import_uid,
            )? {
                return Ok(false);
            }
        }
        Ok(self.deployment(&name).await?.is_none())
    }

    async fn list_replicasets(&self) -> Result<Value, &'static str> {
        self.get(format!(
            "/apis/apps/v1/namespaces/{}/replicasets?limit=500",
            self.namespace
        ))
        .await?
        .ok_or("kubernetes_response_invalid")
    }

    async fn get(&self, path: String) -> Result<Option<Value>, &'static str> {
        let (status, body) = self.request(Method::GET, path, None).await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status != StatusCode::OK {
            return Err("kubernetes_request_failed");
        }
        Ok(Some(body))
    }

    async fn request(
        &self,
        method: Method,
        path: String,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value), &'static str> {
        tokio::time::timeout(Duration::from_secs(10), async {
            let token = read_token(&self.token_path).await?;
            let mut request = Request::builder()
                .method(method)
                .uri(format!("{}{path}", self.origin))
                .header("authorization", format!("Bearer {token}"))
                .header("accept", "application/json");
            let bytes = if let Some(body) = body {
                request = request.header("content-type", "application/json");
                serde_json::to_vec(&body).map_err(|_| "kubernetes_request_failed")?
            } else {
                Vec::new()
            };
            let request = request
                .body(Body::from(bytes))
                .map_err(|_| "kubernetes_request_failed")?;
            let response = self
                .client
                .request(request)
                .await
                .map_err(|_| "kubernetes_unavailable")?;
            let status = response.status();
            let bytes = to_bytes(Body::new(response.into_body()), 2 * 1024 * 1024)
                .await
                .map_err(|_| "kubernetes_response_invalid")?;
            let value = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).map_err(|_| "kubernetes_response_invalid")?
            };
            Ok((status, value))
        })
        .await
        .map_err(|_| "kubernetes_deadline")?
    }
}

fn list_items(value: &Value) -> Result<&[Value], &'static str> {
    if value
        .pointer("/metadata/continue")
        .is_some_and(|v| v.as_str().is_none_or(|s| !s.is_empty()))
    {
        return Err("kubernetes_incomplete_list");
    }
    value
        .get("items")
        .and_then(Value::as_array)
        .filter(|items| items.len() <= 500)
        .map(Vec::as_slice)
        .ok_or("kubernetes_response_invalid")
}

fn unrecorded_dependents_absent(
    replicasets: &Value,
    pods: &Value,
    namespace: &str,
    installation: &str,
    claim: &str,
    import_uid: Option<&str>,
) -> Result<bool, &'static str> {
    for (list, is_pod) in [(replicasets, false), (pods, true)] {
        for item in list_items(list)? {
            if item.pointer("/metadata/namespace").and_then(Value::as_str) != Some(namespace) {
                return Err("kubernetes_response_invalid");
            }
            let labels = item.pointer("/metadata/labels");
            let instance = labels
                .and_then(|v| v.get("app.kubernetes.io/instance"))
                .and_then(Value::as_str);
            let name = labels
                .and_then(|v| v.get("app.kubernetes.io/name"))
                .and_then(Value::as_str);
            let import_pod = is_pod
                && instance == Some(installation)
                && name == Some("strix-import")
                && import_uid.is_some_and(|uid| {
                    controller_owner(item, "batch/v1", "Job").is_ok_and(|(name, owner_uid)| {
                        name == format!("strix-{installation}-import") && owner_uid == uid
                    })
                });
            if instance == Some(installation) && !import_pod {
                return Ok(false);
            }
            if is_pod
                && !import_pod
                && let Some(volumes) = item.pointer("/spec/volumes")
            {
                let volumes = volumes.as_array().ok_or("kubernetes_response_invalid")?;
                for volume in volumes {
                    if let Some(pvc) = volume.get("persistentVolumeClaim") {
                        let mounted = pvc
                            .get("claimName")
                            .and_then(Value::as_str)
                            .ok_or("kubernetes_response_invalid")?;
                        if mounted == claim {
                            return Ok(false);
                        }
                    }
                }
            }
        }
    }
    Ok(true)
}

/// Remove only controller-owned PVC binding fields before comparison with the
/// originally submitted template. Any unrecognized metadata fails closed.
fn normalize_bound_claim(value: &mut Value) -> Result<(), &'static str> {
    let metadata = value
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .ok_or("kubernetes_response_invalid")?;
    if let Some(annotations) = metadata.get("annotations").filter(|value| !value.is_null()) {
        let annotations = annotations
            .as_object()
            .ok_or("kubernetes_resource_changed")?;
        for (key, value) in annotations {
            let value = value.as_str().ok_or("kubernetes_resource_changed")?;
            let valid = match key.as_str() {
                "pv.kubernetes.io/bind-completed" | "pv.kubernetes.io/bound-by-controller" => {
                    value == "yes"
                }
                "volume.kubernetes.io/storage-provisioner"
                | "volume.beta.kubernetes.io/storage-provisioner"
                | "volume.kubernetes.io/selected-node" => {
                    !value.is_empty()
                        && value.len() <= 253
                        && value.bytes().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || b"-._/".contains(&c)
                        })
                }
                _ => false,
            };
            if !valid {
                return Err("kubernetes_resource_changed");
            }
        }
    }
    metadata.remove("annotations");
    if let Some(finalizers) = metadata.get("finalizers").filter(|value| !value.is_null()) {
        let finalizers = finalizers.as_array().ok_or("kubernetes_resource_changed")?;
        if finalizers.len() > 1
            || finalizers
                .iter()
                .any(|value| value.as_str() != Some("kubernetes.io/pvc-protection"))
        {
            return Err("kubernetes_resource_changed");
        }
    }
    metadata.remove("finalizers");
    let spec = value
        .get_mut("spec")
        .and_then(Value::as_object_mut)
        .ok_or("kubernetes_response_invalid")?;
    if let Some(volume) = spec.get("volumeName")
        && volume
            .as_str()
            .is_none_or(|name| !name.is_empty() && !dns_subdomain(name))
    {
        return Err("kubernetes_resource_changed");
    }
    spec.remove("volumeName");
    Ok(())
}

fn owned_replicasets(
    value: &Value,
    namespace: &str,
    deployment_name: &str,
    deployment_uid: &str,
) -> Result<Vec<String>, &'static str> {
    let mut uids = Vec::new();
    for item in list_items(value)? {
        if item.pointer("/metadata/namespace").and_then(Value::as_str) != Some(namespace) {
            return Err("kubernetes_response_invalid");
        }
        let Some(owners) = item
            .pointer("/metadata/ownerReferences")
            .and_then(Value::as_array)
        else {
            continue;
        };
        if !owners
            .iter()
            .any(|owner| owner.get("uid").and_then(Value::as_str) == Some(deployment_uid))
        {
            continue;
        }
        if controller_owner(item, "apps/v1", "Deployment")?
            != (deployment_name.to_owned(), deployment_uid.to_owned())
        {
            return Err("kubernetes_backend_changed");
        }
        let name = item
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .filter(|name| dns_subdomain(name))
            .ok_or("kubernetes_response_invalid")?;
        let uid = object_uid(item, name, namespace)?;
        if uids.contains(&uid) || uids.len() >= 128 {
            return Err("kubernetes_response_invalid");
        }
        uids.push(uid);
    }
    Ok(uids)
}

fn dependents_absent(
    replicasets: &Value,
    pods: &Value,
    fence: &DeletionFence,
) -> Result<bool, &'static str> {
    let owned = owned_replicasets(
        replicasets,
        &fence.namespace,
        &fence.deployment_name,
        &fence.deployment_uid,
    )?;
    if !owned.is_empty() {
        return Ok(false);
    }
    for item in list_items(replicasets)? {
        if item
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .is_some_and(|uid| fence.replica_uids.iter().any(|known| known == uid))
        {
            return Ok(false);
        }
    }
    for pod in list_items(pods)? {
        if pod.pointer("/metadata/namespace").and_then(Value::as_str)
            != Some(fence.namespace.as_str())
        {
            return Err("kubernetes_response_invalid");
        }
        if pod
            .pointer("/metadata/labels/app.kubernetes.io~1instance")
            .and_then(Value::as_str)
            == Some(fence.installation.as_str())
        {
            return Ok(false);
        }
        if pod
            .pointer("/metadata/ownerReferences")
            .and_then(Value::as_array)
            .is_some_and(|owners| {
                owners.iter().any(|owner| {
                    owner
                        .get("uid")
                        .and_then(Value::as_str)
                        .is_some_and(|uid| fence.replica_uids.iter().any(|known| known == uid))
                })
            })
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn plan_digest(plan: &ApprovedPlan) -> Result<[u8; 32], &'static str> {
    let bytes = serde_json::to_vec(plan).map_err(|_| "invalid_kubernetes_configuration")?;
    Ok(Sha256::digest(bytes).into())
}

fn import_pods(
    list: &Value,
    namespace: &str,
    installation: &str,
    job_uid: &str,
    captured: &[String],
) -> Result<Vec<String>, &'static str> {
    let mut matches = std::collections::BTreeSet::new();
    for pod in list_items(list)? {
        if pod.pointer("/metadata/namespace").and_then(Value::as_str) != Some(namespace) {
            return Err("kubernetes_response_invalid");
        }
        let uid = pod.pointer("/metadata/uid").and_then(Value::as_str);
        let owned = pod
            .pointer("/metadata/ownerReferences")
            .and_then(Value::as_array)
            .is_some_and(|owners| {
                owners
                    .iter()
                    .any(|owner| owner.get("uid").and_then(Value::as_str) == Some(job_uid))
            });
        let labeled = pod
            .pointer("/metadata/labels/app.kubernetes.io~1name")
            .and_then(Value::as_str)
            == Some("strix-import")
            && pod
                .pointer("/metadata/labels/app.kubernetes.io~1instance")
                .and_then(Value::as_str)
                == Some(installation);
        if owned || labeled || uid.is_some_and(|uid| captured.iter().any(|item| item == uid)) {
            let uid = uid
                .filter(|uid| {
                    !uid.is_empty()
                        && uid.len() <= 128
                        && uid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                })
                .ok_or("kubernetes_response_invalid")?;
            if !matches.insert(uid.to_owned()) || matches.len() > 128 {
                return Err("kubernetes_response_invalid");
            }
        }
    }
    Ok(matches.into_iter().collect())
}

fn import_state(value: &Value) -> Result<ImportState, &'static str> {
    let Some(status) = value.get("status").filter(|value| !value.is_null()) else {
        return Ok(ImportState::Running);
    };
    if !status.is_object() {
        return Err("kubernetes_response_invalid");
    }
    let count = |name| -> Result<u64, &'static str> {
        match status.get(name) {
            None | Some(Value::Null) => Ok(0),
            Some(value) => value.as_u64().ok_or("kubernetes_response_invalid"),
        }
    };
    let active = count("active")?;
    let succeeded = count("succeeded")?;
    let failed = count("failed")?;
    if active > 1 || succeeded > 1 {
        return Err("kubernetes_response_invalid");
    }
    let mut complete = false;
    let mut failure = false;
    let mut failure_target = false;
    let mut seen = std::collections::BTreeSet::new();
    if let Some(conditions) = status.get("conditions").filter(|value| !value.is_null()) {
        for condition in conditions
            .as_array()
            .filter(|items| items.len() <= 16)
            .ok_or("kubernetes_response_invalid")?
        {
            let state = condition
                .get("status")
                .and_then(Value::as_str)
                .filter(|value| matches!(*value, "True" | "False" | "Unknown"))
                .ok_or("kubernetes_response_invalid")?;
            let kind = condition
                .get("type")
                .and_then(Value::as_str)
                .ok_or("kubernetes_response_invalid")?;
            if !seen.insert(kind) {
                return Err("kubernetes_response_invalid");
            }
            match (Some(kind), state) {
                (Some("Complete"), "True") if !complete => complete = true,
                (Some("Failed"), "True") if !failure => failure = true,
                (
                    Some(
                        "Complete" | "Failed" | "Suspended" | "FailureTarget"
                        | "SuccessCriteriaMet",
                    ),
                    "False" | "Unknown",
                ) => {}
                (Some("FailureTarget"), "True") => failure_target = true,
                (Some("Suspended" | "SuccessCriteriaMet"), "True") => {}
                _ => return Err("kubernetes_response_invalid"),
            }
        }
    }
    if complete && !failure && !failure_target && succeeded == 1 && failed == 0 && active == 0 {
        Ok(ImportState::Complete)
    } else if failure && !complete && failed > 0 && active == 0 {
        Ok(ImportState::Failed)
    } else if !complete && !failure && succeeded == 0 {
        Ok(ImportState::Running)
    } else {
        Err("kubernetes_response_invalid")
    }
}

fn deployment_state(
    value: Option<&Value>,
    expected: &CreatedDeployment,
) -> Result<DeploymentState, &'static str> {
    let Some(value) = value else {
        return Ok(DeploymentState::Missing);
    };
    let uid = object_uid(value, &expected.name, &expected.namespace)?;
    if uid != expected.uid {
        return Ok(DeploymentState::Changed);
    }
    let generation = value
        .pointer("/metadata/generation")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or("kubernetes_response_invalid")?;
    if generation != expected.generation
        || value.pointer("/spec/replicas").and_then(Value::as_u64) != Some(1)
    {
        return Ok(DeploymentState::Changed);
    }
    if value
        .pointer("/metadata/deletionTimestamp")
        .is_some_and(|v| !v.is_null())
    {
        return Ok(DeploymentState::Terminating);
    }
    let Some(status_value) = value.get("status") else {
        return Ok(DeploymentState::Progressing);
    };
    let status = status_value
        .as_object()
        .ok_or("kubernetes_response_invalid")?;
    let observed = status
        .get("observedGeneration")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let count = |name: &str| status.get(name).and_then(Value::as_u64).unwrap_or(0);
    if observed == expected.generation
        && [
            "replicas",
            "updatedReplicas",
            "readyReplicas",
            "availableReplicas",
        ]
        .iter()
        .all(|name| count(name) == 1)
    {
        Ok(DeploymentState::Available)
    } else {
        Ok(DeploymentState::Progressing)
    }
}

fn storage_state(
    value: Option<&Value>,
    name: &str,
    namespace: &str,
    storage: &KubernetesStorage,
    expected_uid: Option<&str>,
) -> Result<StorageState, &'static str> {
    let Some(value) = value else {
        return Ok(StorageState::Missing);
    };
    let uid = object_uid(value, name, namespace)?;
    if expected_uid.is_some_and(|expected| expected != uid) {
        return Ok(StorageState::Changed);
    }
    if let KubernetesStorage::Provision {
        storage_class: Some(class),
        ..
    } = storage
        && value
            .pointer("/spec/storageClassName")
            .and_then(Value::as_str)
            != Some(class.as_str())
    {
        return Ok(StorageState::Changed);
    }
    if value
        .pointer("/metadata/deletionTimestamp")
        .is_some_and(|v| !v.is_null())
    {
        return Ok(StorageState::Changed);
    }
    match value.pointer("/status/phase").and_then(Value::as_str) {
        Some("Bound") => Ok(StorageState::Bound),
        Some("Pending") | None => Ok(StorageState::Pending),
        _ => Ok(StorageState::Changed),
    }
}

fn object_uid(value: &Value, name: &str, namespace: &str) -> Result<String, &'static str> {
    let metadata = value
        .get("metadata")
        .and_then(Value::as_object)
        .ok_or("kubernetes_response_invalid")?;
    let uid = metadata
        .get("uid")
        .and_then(Value::as_str)
        .filter(|uid| {
            !uid.is_empty()
                && uid.len() <= 128
                && uid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .ok_or("kubernetes_response_invalid")?;
    if metadata.get("name").and_then(Value::as_str) != Some(name)
        || metadata.get("namespace").and_then(Value::as_str) != Some(namespace)
    {
        return Err("kubernetes_response_invalid");
    }
    Ok(uid.into())
}

async fn read_token(path: &Path) -> Result<String, &'static str> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "kubernetes_token_unavailable")?;
    let mut bytes = Vec::new();
    file.take(8193)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "kubernetes_token_unavailable")?;
    if bytes.is_empty()
        || bytes.len() > 8192
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
    {
        return Err("invalid_kubernetes_token");
    }
    String::from_utf8(bytes).map_err(|_| "invalid_kubernetes_token")
}

fn dns_subdomain(value: &str) -> bool {
    value.len() <= 253 && value.split('.').all(label)
}

/// Administrator configuration, never browser-provided Pod fields.
#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadConfig {
    pub namespace: String,
    pub installation: String,
    pub storage: KubernetesStorage,
    pub gpu_resource: String,
    pub credential_secret: String,
    pub run_as_uid: u32,
    pub run_as_gid: u32,
    pub service_port: u16,
    #[serde(default)]
    pub node_placement: Option<String>,
    #[serde(default)]
    pub service_cluster_ip: Option<IpAddr>,
}

impl WorkloadConfig {
    pub(crate) fn apply_node_placement(&self, pod: &mut Value) {
        if let Some(node) = &self.node_placement {
            pod["nodeSelector"] =
                json!({"strix-halo.node-restriction.kubernetes.io/installation": node});
        }
    }
}

pub struct WorkloadObjects {
    pub deployment: Value,
    pub service: Value,
    pub config_map: Option<Value>,
    pub pvc: Option<Value>,
}

pub(crate) fn label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && lowercase_or_digit(value.as_bytes()[0])
        && lowercase_or_digit(value.as_bytes()[value.len() - 1])
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn lowercase_or_digit(value: u8) -> bool {
    value.is_ascii_lowercase() || value.is_ascii_digit()
}

fn gpu_resource(value: &str) -> bool {
    value.split_once('/').is_some_and(|(domain, name)| {
        domain.len() <= 253
            && domain.contains('.')
            && domain.split('.').all(label)
            && !name.is_empty()
            && name.len() <= 63
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name.as_bytes()[name.len() - 1].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    })
}

/// Construct fixed workload objects for an exactly approved plan. This does not
/// authorize cluster writes, verify model bytes, detect GPU support, protect PVC
/// contents, or establish readiness. Installation must enforce those separately.
pub fn workload(
    policy: &ApprovalPolicy,
    plan: &ApprovedPlan,
    config: &WorkloadConfig,
) -> Result<WorkloadObjects, &'static str> {
    let command = runtime_command(policy, plan)?;
    if !label(&config.namespace)
        || !label(&config.installation)
        || config.installation.len() > 40
        || !label(&config.credential_secret)
        || !gpu_resource(&config.gpu_resource)
        || config.run_as_uid == 0
        || config.run_as_gid == 0
        || config.service_port == 0
        || config
            .node_placement
            .as_deref()
            .is_some_and(|node| !label(node))
        || config
            .service_cluster_ip
            .is_some_and(|ip| ip.is_unspecified() || ip.is_loopback() || ip.is_multicast())
    {
        return Err("invalid_kubernetes_configuration");
    }
    let mut pvc = config.storage.pvc()?;
    if let Some(pvc) = pvc.as_mut() {
        pvc["metadata"]["namespace"] = json!(config.namespace);
    }
    let claim = match &config.storage {
        KubernetesStorage::Existing { claim } | KubernetesStorage::Provision { claim, .. } => claim,
    };
    let name = format!("strix-{}", config.installation);
    let model_path = format!(
        "models/{}/{}",
        plan.model.reference.id, plan.model.reference.revision
    );
    let labels = json!({"app.kubernetes.io/name":"strix-inference", "app.kubernetes.io/instance": config.installation});
    let mut mounts = vec![
        json!({"name":"model", "mountPath":"/models", "subPath": model_path, "readOnly":true}),
        json!({"name":"credential", "mountPath":"/run/secrets", "readOnly":true}),
        json!({"name":"tmp", "mountPath":"/tmp"}),
        json!({"name":"shm", "mountPath":"/dev/shm"}),
    ];
    let mut volumes = vec![
        json!({"name":"model", "persistentVolumeClaim":{"claimName":claim,"readOnly":true}}),
        json!({"name":"credential", "secret":{"secretName":config.credential_secret,"defaultMode":288,"items":[{"key":"api-key","path":"ai-box-api-key"}]}}),
        json!({"name":"tmp","emptyDir":{"sizeLimit":"2Gi"}}),
        json!({"name":"shm","emptyDir":{"medium":"Memory","sizeLimit":"1Gi"}}),
    ];
    let config_map = if let Some(strata) = command.strata_config {
        let value =
            serde_json::to_string(&strata).map_err(|_| "invalid_kubernetes_configuration")?;
        let config_name = format!("{name}-runtime");
        volumes.push(json!({"name":"runtime-config","configMap":{"name":config_name,"items":[{"key":"strata.json","path":"ai-box-strata.json"}]}}));
        mounts.push(json!({"name":"runtime-config","mountPath":"/run/ai-box-strata.json","subPath":"ai-box-strata.json","readOnly":true}));
        Some(
            json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":config_name,"namespace":config.namespace,"labels":labels},"data":{"strata.json":value}}),
        )
    } else {
        None
    };
    let mut limits = serde_json::Map::new();
    limits.insert(config.gpu_resource.clone(), json!(1));
    let mut resources = json!({"limits": limits});
    if let Some(memory_gib) = plan.profile.settings.get("memory_gib") {
        if *memory_gib <= 0 {
            return Err("invalid_kubernetes_configuration");
        }
        let mut requests = serde_json::Map::new();
        requests.insert(config.gpu_resource.clone(), json!(1));
        requests.insert("memory".into(), json!(format!("{memory_gib}Gi")));
        resources["requests"] = Value::Object(requests);
        if matches!(
            plan.runtime.adapter,
            crate::domain::Adapter::StrataQwen4HipV1
                | crate::domain::Adapter::StrataInklingHipV1
                | crate::domain::Adapter::StrataFlashNextHipV1
        ) {
            resources["limits"]["memory"] = json!(format!("{memory_gib}Gi"));
        }
    }
    let container = json!({"name":"inference","image":plan.runtime.image,"imagePullPolicy":"IfNotPresent","command":command.entrypoint,"args":command.args,
        "ports":[{"name":"inference","containerPort":8080,"protocol":"TCP"}],"resources":resources,"volumeMounts":mounts,
        "env":[{"name":"HOME","value":"/tmp"},{"name":"HF_HUB_OFFLINE","value":"1"},{"name":"TRANSFORMERS_OFFLINE","value":"1"},{"name":"PYTHONNOUSERSITE","value":"1"}],
        "securityContext":{"runAsNonRoot":true,"runAsUser":config.run_as_uid,"runAsGroup":config.run_as_gid,"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]},"seccompProfile":{"type":"RuntimeDefault"}}});
    let mut deployment = json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":name,"namespace":config.namespace,"labels":labels},
        "spec":{"replicas":1,"strategy":{"type":"Recreate"},"selector":{"matchLabels":labels},"template":{"metadata":{"labels":labels},"spec":{"automountServiceAccountToken":false,"enableServiceLinks":false,"serviceAccountName":"strix-inference","securityContext":{"fsGroup":config.run_as_gid,"seccompProfile":{"type":"RuntimeDefault"}},"containers":[container],"volumes":volumes}}}});
    config.apply_node_placement(&mut deployment["spec"]["template"]["spec"]);
    let mut service = json!({"apiVersion":"v1","kind":"Service","metadata":{"name":name,"namespace":config.namespace,"labels":labels},"spec":{"type":"ClusterIP","selector":labels,"ports":[{"name":"inference","port":config.service_port,"targetPort":"inference","protocol":"TCP"}]}});
    if let Some(ip) = config.service_cluster_ip {
        service["spec"]["clusterIP"] = json!(ip.to_string());
    }
    Ok(WorkloadObjects {
        deployment,
        service,
        config_map,
        pvc,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ClusterClient, CreatedDeployment, CreatedService, DeletionFence, DeploymentState,
        StorageState, WorkloadConfig, check_service, dependents_absent, deployment_state,
        endpoint_target, owned_replicasets, pod_has_addresses, read_token, storage_state, workload,
    };

    #[test]
    fn unrecorded_dependents_block_import_or_replacement() {
        use serde_json::json;
        let empty = json!({"metadata":{},"items":[]});
        let pod = json!({"metadata":{},"items":[{"metadata":{"namespace":"strix","labels":{"app.kubernetes.io/instance":"node-1","app.kubernetes.io/name":"strix-inference"}}}]});
        let replica = json!({"metadata":{},"items":[{"metadata":{"namespace":"strix","labels":{"app.kubernetes.io/instance":"node-1"}}}]});
        let importer = json!({"metadata":{},"items":[{"metadata":{"namespace":"strix","labels":{"app.kubernetes.io/instance":"node-1","app.kubernetes.io/name":"strix-import"},"ownerReferences":[{"apiVersion":"batch/v1","kind":"Job","name":"strix-node-1-import","uid":"job-1","controller":true}]}}]});
        let foreign_mount = json!({"metadata":{},"items":[{"metadata":{"namespace":"strix"},"spec":{"volumes":[{"name":"data","persistentVolumeClaim":{"claimName":"models"}}]}}]});
        let paginated = json!({"metadata":{"continue":"next"},"items":[]});
        assert_eq!(
            super::unrecorded_dependents_absent(&empty, &empty, "strix", "node-1", "models", None),
            Ok(true)
        );
        assert_eq!(
            super::unrecorded_dependents_absent(&empty, &pod, "strix", "node-1", "models", None),
            Ok(false)
        );
        assert_eq!(
            super::unrecorded_dependents_absent(
                &replica, &empty, "strix", "node-1", "models", None
            ),
            Ok(false)
        );
        assert_eq!(
            super::unrecorded_dependents_absent(
                &empty,
                &importer,
                "strix",
                "node-1",
                "models",
                Some("job-1")
            ),
            Ok(true)
        );
        assert_eq!(
            super::unrecorded_dependents_absent(
                &empty, &importer, "strix", "node-1", "models", None
            ),
            Ok(false)
        );
        assert_eq!(
            super::unrecorded_dependents_absent(
                &empty,
                &importer,
                "strix",
                "node-1",
                "models",
                Some("other")
            ),
            Ok(false)
        );
        assert_eq!(
            super::unrecorded_dependents_absent(
                &empty,
                &foreign_mount,
                "strix",
                "node-1",
                "models",
                None
            ),
            Ok(false)
        );
        assert_eq!(
            super::unrecorded_dependents_absent(
                &empty, &paginated, "strix", "node-1", "models", None
            ),
            Err("kubernetes_incomplete_list")
        );
    }

    #[test]
    fn termination_requires_complete_lists_and_no_owned_or_labeled_pods() {
        use serde_json::json;
        let fence = DeletionFence {
            origin: "https://127.0.0.1:443".into(),
            namespace: "strix".into(),
            deployment_name: "strix-node-1".into(),
            deployment_uid: "deployment-1".into(),
            installation: "node-1".into(),
            replica_uids: vec!["rs-1".into()],
        };
        let empty = json!({"metadata":{},"items":[]});
        let replicas = json!({"metadata":{},"items":[{"metadata":{"name":"strix-node-1-abc", "namespace":"strix", "uid":"rs-1", "ownerReferences":[{"apiVersion":"apps/v1", "kind":"Deployment", "name":"strix-node-1", "uid":"deployment-1", "controller":true}]}}]});
        assert_eq!(
            owned_replicasets(&replicas, "strix", "strix-node-1", "deployment-1").unwrap(),
            vec!["rs-1"]
        );
        assert_eq!(dependents_absent(&replicas, &empty, &fence), Ok(false));
        let unlabeled_owned_pod = json!({"metadata":{},"items":[{"metadata":{"namespace":"strix", "ownerReferences":[{"uid":"rs-1"}]}}]});
        assert_eq!(
            dependents_absent(&empty, &unlabeled_owned_pod, &fence),
            Ok(false)
        );
        let labeled_pod = json!({"metadata":{},"items":[{"metadata":{"namespace":"strix", "labels":{"app.kubernetes.io/instance":"node-1"}}}]});
        assert_eq!(dependents_absent(&empty, &labeled_pod, &fence), Ok(false));
        let unrelated = json!({"metadata":{},"items":[{"metadata":{"namespace":"strix", "labels":{"app.kubernetes.io/instance":"other"}}}]});
        assert_eq!(dependents_absent(&empty, &unrelated, &fence), Ok(true));
        let paginated = json!({"metadata":{"continue":"next-page"},"items":[]});
        assert_eq!(
            dependents_absent(&empty, &paginated, &fence),
            Err("kubernetes_incomplete_list")
        );
        let other_namespace = json!({"metadata":{},"items":[{"metadata":{"namespace":"other"}}]});
        assert_eq!(
            dependents_absent(&empty, &other_namespace, &fence),
            Err("kubernetes_response_invalid")
        );
    }

    #[tokio::test]
    async fn deletion_fence_observes_remaining_pod_over_tls() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        use tokio_rustls::TlsAcceptor;
        let certificate = rustls_pemfile::certs(
            &mut &include_bytes!("../fixtures/kubernetes-tls/server.pem")[..],
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../fixtures/kubernetes-tls/server-key.der").to_vec(),
        )
        .into();
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certificate, key)
            .unwrap();
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let deployment_path = "/apis/apps/v1/namespaces/strix/deployments/strix-node-1";
        let rs_path = "/apis/apps/v1/namespaces/strix/replicasets?limit=500";
        let pods_path = "/api/v1/namespaces/strix/pods?limit=500";
        let deployment =
            r#"{"metadata":{"name":"strix-node-1","namespace":"strix","uid":"deployment-1"}}"#;
        let replicas = r#"{"metadata":{},"items":[{"metadata":{"name":"strix-node-1-abc","namespace":"strix","uid":"rs-1","ownerReferences":[{"apiVersion":"apps/v1","kind":"Deployment","name":"strix-node-1","uid":"deployment-1","controller":true}]}}]}"#;
        let pod = r#"{"metadata":{},"items":[{"metadata":{"namespace":"strix","ownerReferences":[{"uid":"rs-1"}]}}]}"#;
        let empty = r#"{"metadata":{},"items":[]}"#;
        let server = tokio::spawn(async move {
            for (path, status, body) in [
                (deployment_path, "200 OK", deployment),
                (rs_path, "200 OK", replicas),
                (deployment_path, "404 Not Found", "{}"),
                (rs_path, "200 OK", empty),
                (pods_path, "200 OK", pod),
                (deployment_path, "404 Not Found", "{}"),
                (rs_path, "200 OK", empty),
                (pods_path, "200 OK", empty),
                (deployment_path, "404 Not Found", "{}"),
                (rs_path, "200 OK", empty),
                (pods_path, "200 OK", empty),
                (deployment_path, "404 Not Found", "{}"),
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.starts_with(&format!("GET {path} HTTP/1.1\r\n")));
                assert!(header.contains("authorization: Bearer fixture.token\r\n"));
                stream.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let token =
            std::env::temp_dir().join(format!("strix-delete-token-{}", crate::random().unwrap()));
        std::fs::write(&token, "fixture.token").unwrap();
        let client = ClusterClient::new(
            "127.0.0.1".parse().unwrap(),
            port,
            "strix".into(),
            include_bytes!("../fixtures/kubernetes-tls/ca.pem"),
            token.clone(),
        )
        .unwrap();
        let deployment = CreatedDeployment {
            origin: format!("https://127.0.0.1:{port}"),
            namespace: "strix".into(),
            name: "strix-node-1".into(),
            uid: "deployment-1".into(),
            generation: 1,
            plan_digest: [0; 32],
        };
        let fence = client
            .prepare_deletion(&deployment, "node-1")
            .await
            .unwrap();
        assert!(!client.deletion_settled(&fence).await.unwrap());
        assert!(client.deletion_settled(&fence).await.unwrap());
        server.await.unwrap();
        std::fs::remove_file(token).unwrap();
    }

    #[tokio::test]
    async fn lost_create_response_recovers_only_exact_recorded_deployment() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        use tokio_rustls::TlsAcceptor;
        let certificate = rustls_pemfile::certs(
            &mut &include_bytes!("../fixtures/kubernetes-tls/server.pem")[..],
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../fixtures/kubernetes-tls/server-key.der").to_vec(),
        )
        .into();
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certificate, key)
            .unwrap();
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut submitted: Option<serde_json::Value> = None;
            for attempt in 0..23 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.contains("authorization: Bearer fixture.token\r\n"));
                if attempt == 0 {
                    assert!(header.starts_with(
                        "POST /apis/apps/v1/namespaces/strix/deployments HTTP/1.1\r\n"
                    ));
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let object: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(
                        object["metadata"]["labels"]["strix-manager.io/operation"]
                            .as_str()
                            .unwrap()
                            .len(),
                        32
                    );
                    submitted = Some(object);
                    continue; // Simulate a committed create with a lost response.
                }
                if attempt == 8 {
                    assert!(header.starts_with("DELETE /apis/apps/v1/namespaces/strix/deployments/strix-node-1 HTTP/1.1\r\n"));
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let options: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(options["preconditions"]["uid"], "deployment-1");
                    assert_eq!(options["propagationPolicy"], "Foreground");
                    stream.write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await.unwrap();
                    continue;
                }
                if [6, 11, 15, 18].contains(&attempt) {
                    assert!(header.starts_with(
                        "GET /apis/apps/v1/namespaces/strix/replicasets?limit=500 HTTP/1.1\r\n"
                    ));
                    let body = if attempt == 6 {
                        r#"{"metadata":{},"items":[{"metadata":{"name":"strix-node-1-abc","namespace":"strix","uid":"rs-1","ownerReferences":[{"apiVersion":"apps/v1","kind":"Deployment","name":"strix-node-1","uid":"deployment-1","controller":true}]}}]}"#
                    } else {
                        r#"{"metadata":{},"items":[]}"#
                    };
                    stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                    continue;
                }
                if [12, 16, 19].contains(&attempt) {
                    assert!(
                        header.starts_with(
                            "GET /api/v1/namespaces/strix/pods?limit=500 HTTP/1.1\r\n"
                        )
                    );
                    let body = if attempt == 12 {
                        r#"{"metadata":{},"items":[{"metadata":{"namespace":"strix","ownerReferences":[{"uid":"rs-1"}]}}]}"#
                    } else {
                        r#"{"metadata":{},"items":[]}"#
                    };
                    stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                    continue;
                }
                assert!(header.starts_with(
                    "GET /apis/apps/v1/namespaces/strix/deployments/strix-node-1 HTTP/1.1\r\n"
                ));
                let (status, body) = if [1, 9, 10, 13, 14, 17, 20, 22].contains(&attempt) {
                    ("404 Not Found", "{}".to_string())
                } else {
                    let mut object = submitted.clone().unwrap();
                    object["metadata"]["uid"] = serde_json::json!(if attempt == 4 {
                        "replacement"
                    } else {
                        "deployment-1"
                    });
                    object["metadata"]["generation"] = serde_json::json!(1);
                    object["status"] = serde_json::json!({"replicas":1});
                    ("200 OK", object.to_string())
                };
                stream.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let root =
            std::env::temp_dir().join(format!("strix-kube-journal-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let token = root.join("token");
        std::fs::write(&token, "fixture.token").unwrap();
        let client = ClusterClient::new(
            "127.0.0.1".parse().unwrap(),
            port,
            "strix".into(),
            include_bytes!("../fixtures/kubernetes-tls/ca.pem"),
            token,
        )
        .unwrap();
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
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let config = WorkloadConfig {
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
        assert!(matches!(
            client
                .create_recorded_deployment(&root, &policy, &plan, &config)
                .await,
            Err("kubernetes_unavailable")
        ));
        assert!(root.join(super::DEPLOYMENT_INTENT).is_file());
        assert!(matches!(
            client.reconcile_deployment(&root, &policy, &config).await,
            Err("kubernetes_pending_unresolved")
        ));
        let super::ReconciledDeployment::Owned {
            plan: recovered_plan,
            deployment: recovered,
        } = client
            .reconcile_deployment(&root, &policy, &config)
            .await
            .unwrap()
        else {
            panic!("expected recovered Deployment")
        };
        assert_eq!(*recovered_plan, plan);
        assert_eq!(recovered.uid, "deployment-1");
        assert!(!root.join(super::DEPLOYMENT_INTENT).exists());
        assert!(root.join(super::DEPLOYMENT_OWNER).is_file());
        let super::ReconciledDeployment::Owned {
            plan: recovered_plan,
            deployment: recovered,
        } = client
            .reconcile_deployment(&root, &policy, &config)
            .await
            .unwrap()
        else {
            panic!("expected recorded Deployment")
        };
        assert_eq!(*recovered_plan, plan);
        assert_eq!(recovered.uid, "deployment-1");
        assert!(matches!(
            client
                .recover_recorded_deployment(&root, &policy, &plan, &config)
                .await,
            Err("kubernetes_deployment_changed")
        ));
        client
            .prepare_recorded_deletion(&root, &policy, &plan, &config, &recovered)
            .await
            .unwrap();
        assert!(root.join(super::DEPLOYMENT_DELETION).is_file());
        assert!(matches!(
            client
                .create_recorded_deployment(&root, &policy, &plan, &config)
                .await,
            Err("kubernetes_journal_exists")
        ));
        assert!(matches!(
            client
                .reconcile_deployment(&root, &policy, &config)
                .await
                .unwrap(),
            super::ReconciledDeployment::Deleting { .. }
        ));
        // Simulate a restart after the owner file was retired but before the
        // deletion marker was cleared; the marker still blocks new creates.
        std::fs::remove_file(root.join(super::DEPLOYMENT_OWNER)).unwrap();
        assert!(matches!(
            client
                .create_recorded_deployment(&root, &policy, &plan, &config)
                .await,
            Err("kubernetes_journal_exists")
        ));
        assert!(matches!(
            client
                .reconcile_deployment(&root, &policy, &config)
                .await
                .unwrap(),
            super::ReconciledDeployment::Deleting { .. }
        ));
        assert!(matches!(
            client
                .reconcile_deployment(&root, &policy, &config)
                .await
                .unwrap(),
            super::ReconciledDeployment::Inactive
        ));
        assert!(!root.join(super::DEPLOYMENT_DELETION).exists());
        assert!(matches!(
            client.reconcile_deployment(&root, &policy, &config).await,
            Err("kubernetes_unrecorded_deployment")
        ));
        assert!(matches!(
            client
                .reconcile_deployment(&root, &policy, &config)
                .await
                .unwrap(),
            super::ReconciledDeployment::Inactive
        ));
        server.await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn recorded_service_and_claim_recover_only_matching_objects() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        use tokio_rustls::TlsAcceptor;
        let certificate = rustls_pemfile::certs(
            &mut &include_bytes!("../fixtures/kubernetes-tls/server.pem")[..],
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../fixtures/kubernetes-tls/server-key.der").to_vec(),
        )
        .into();
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(certificate, key)
                .unwrap(),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut service: Option<serde_json::Value> = None;
            let mut claim: Option<serde_json::Value> = None;
            let mut runtime_config: Option<serde_json::Value> = None;
            for attempt in 0..44 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.contains("authorization: Bearer fixture.token\r\n"));
                if attempt == 34 {
                    assert!(header.starts_with("DELETE /api/v1/namespaces/strix/configmaps/strix-node-1-runtime HTTP/1.1\r\n"));
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let options: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(options["preconditions"]["uid"], "config-1");
                    assert_eq!(options["propagationPolicy"], "Foreground");
                    continue; // The delete was accepted but the response was lost.
                }
                if attempt == 0 || attempt == 5 || attempt == 9 {
                    let expected = match attempt {
                        0 => "services",
                        5 => "persistentvolumeclaims",
                        _ => "configmaps",
                    };
                    assert!(header.starts_with(&format!(
                        "POST /api/v1/namespaces/strix/{expected} HTTP/1.1\r\n"
                    )));
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let object: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(
                        object["metadata"]["labels"]["strix-manager.io/operation"]
                            .as_str()
                            .unwrap()
                            .len(),
                        32
                    );
                    if attempt == 0 {
                        service = Some(object);
                        continue;
                    }
                    let body = if attempt == 5 {
                        claim = Some(object);
                        r#"{"metadata":{"name":"models","namespace":"strix","uid":"claim-1"}}"#
                    } else {
                        runtime_config = Some(object);
                        r#"{"metadata":{"name":"strix-node-1-runtime","namespace":"strix","uid":"config-1"}}"#
                    };
                    stream.write_all(format!("HTTP/1.1 201 Created\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
                    continue;
                }
                let (status, body) = if attempt == 1 {
                    assert!(header.starts_with(
                        "GET /api/v1/namespaces/strix/services/strix-node-1 HTTP/1.1\r\n"
                    ));
                    ("404 Not Found", "{}".to_string())
                } else if attempt <= 4 {
                    assert!(header.starts_with(
                        "GET /api/v1/namespaces/strix/services/strix-node-1 HTTP/1.1\r\n"
                    ));
                    let mut object = service.clone().unwrap();
                    object["metadata"]["uid"] = serde_json::json!(if attempt == 4 {
                        "service-replaced"
                    } else {
                        "service-1"
                    });
                    object["spec"]["clusterIPs"] = serde_json::json!(["10.0.0.20"]);
                    object["spec"]["ipFamilies"] = serde_json::json!(["IPv4"]);
                    object["spec"]["ipFamilyPolicy"] = serde_json::json!("SingleStack");
                    ("200 OK", object.to_string())
                } else if attempt <= 8 {
                    assert!(header.starts_with(
                        "GET /api/v1/namespaces/strix/persistentvolumeclaims/models HTTP/1.1\r\n"
                    ));
                    let mut object = claim.clone().unwrap();
                    object["metadata"]["uid"] = serde_json::json!("claim-1");
                    object["metadata"]["annotations"] = serde_json::json!({"pv.kubernetes.io/bind-completed":"yes", "volume.kubernetes.io/storage-provisioner":"example.csi.io"});
                    if attempt == 8 {
                        object["metadata"]["annotations"]["unapproved"] =
                            serde_json::json!("value");
                    }
                    object["metadata"]["finalizers"] =
                        serde_json::json!(["kubernetes.io/pvc-protection"]);
                    object["spec"]["volumeName"] = serde_json::json!("pvc-123");
                    object["status"] = serde_json::json!({"phase":"Bound"});
                    ("200 OK", object.to_string())
                } else if (14..=25).contains(&attempt)
                    || (27..=32).contains(&attempt)
                    || (35..=40).contains(&attempt)
                {
                    if header
                        .starts_with("GET /apis/apps/v1/namespaces/strix/deployments/strix-node-1 ")
                    {
                        ("404 Not Found", "{}".to_string())
                    } else {
                        assert!(
                            header.starts_with(
                                "GET /apis/apps/v1/namespaces/strix/replicasets?limit=500 "
                            ) || header.starts_with("GET /api/v1/namespaces/strix/pods?limit=500 ")
                        );
                        ("200 OK", r#"{"metadata":{},"items":[]}"#.to_string())
                    }
                } else if attempt == 41 || attempt == 42 {
                    assert!(header.starts_with(
                        "GET /api/v1/namespaces/strix/configmaps/strix-node-1-runtime "
                    ));
                    ("404 Not Found", "{}".to_string())
                } else {
                    assert!(header.starts_with(
                        "GET /api/v1/namespaces/strix/configmaps/strix-node-1-runtime HTTP/1.1\r\n"
                    ));
                    let mut object = runtime_config.clone().unwrap();
                    object["metadata"]["uid"] = serde_json::json!(if attempt == 26 {
                        "replacement"
                    } else {
                        "config-1"
                    });
                    if attempt == 12 {
                        object["data"]["strata.json"] = serde_json::json!("{}");
                    }
                    ("200 OK", object.to_string())
                };
                stream.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
        });
        let root =
            std::env::temp_dir().join(format!("strix-kube-named-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let token = root.join("token");
        std::fs::write(&token, "fixture.token").unwrap();
        let client = ClusterClient::new(
            "127.0.0.1".parse().unwrap(),
            port,
            "strix".into(),
            include_bytes!("../fixtures/kubernetes-tls/ca.pem"),
            token,
        )
        .unwrap();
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
        let mut strata = plan.clone();
        strata.model.reference.revision = "b".repeat(64);
        strata.model.format = Format::StrataPack;
        strata.runtime.reference.revision = "c".repeat(64);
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
        strata.profile.id = "strata".into();
        strata.profile.alias = "strata".into();
        strata.profile.model = strata.model.reference.clone();
        strata.profile.runtime = strata.runtime.reference.clone();
        strata.profile.settings.insert("parallel".into(), 1);
        let policy = ApprovalPolicy::new(vec![plan.clone(), strata.clone()]).unwrap();
        let config = WorkloadConfig {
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
        assert!(matches!(
            client
                .create_recorded_resource(
                    &root,
                    &policy,
                    &plan,
                    &config,
                    super::RecordedKind::Service
                )
                .await,
            Err("kubernetes_unavailable")
        ));
        assert!(matches!(
            client
                .reconcile_resource(&root, &policy, &config, super::RecordedKind::Service)
                .await,
            Err("kubernetes_pending_unresolved")
        ));
        let super::ReconciledResource::Owned {
            resource: service, ..
        } = client
            .reconcile_resource(&root, &policy, &config, super::RecordedKind::Service)
            .await
            .unwrap()
        else {
            panic!("expected Service")
        };
        assert_eq!(
            client
                .service_from_record(&service, &policy, &plan, &config)
                .unwrap()
                .uid,
            "service-1"
        );
        assert_eq!(
            client
                .service_from_record(&service, &policy, &strata, &config)
                .unwrap()
                .uid,
            "service-1"
        );
        let super::ReconciledResource::Owned { resource, .. } = client
            .reconcile_resource(&root, &policy, &config, super::RecordedKind::Service)
            .await
            .unwrap()
        else {
            panic!("expected recorded Service")
        };
        assert_eq!(resource.uid(), "service-1");
        assert!(matches!(
            client
                .recover_recorded_resource(
                    &root,
                    &policy,
                    &plan,
                    &config,
                    super::RecordedKind::Service
                )
                .await,
            Err("kubernetes_resource_changed")
        ));
        assert_eq!(
            client
                .create_recorded_resource(
                    &root,
                    &policy,
                    &plan,
                    &config,
                    super::RecordedKind::ProvisionedClaim
                )
                .await
                .unwrap()
                .uid(),
            "claim-1"
        );
        assert_eq!(
            client
                .recover_recorded_resource(
                    &root,
                    &policy,
                    &plan,
                    &config,
                    super::RecordedKind::ProvisionedClaim
                )
                .await
                .unwrap()
                .uid(),
            "claim-1"
        );
        assert!(matches!(
            client
                .recover_recorded_resource(
                    &root,
                    &policy,
                    &plan,
                    &config,
                    super::RecordedKind::ProvisionedClaim
                )
                .await,
            Err("kubernetes_resource_changed")
        ));
        assert_eq!(
            client
                .create_recorded_resource(
                    &root,
                    &policy,
                    &strata,
                    &config,
                    super::RecordedKind::RuntimeConfig
                )
                .await
                .unwrap()
                .uid(),
            "config-1"
        );
        let super::ReconciledResource::Owned {
            plan: recovered_plan,
            resource,
        } = client
            .reconcile_resource(&root, &policy, &config, super::RecordedKind::RuntimeConfig)
            .await
            .unwrap()
        else {
            panic!("expected recorded ConfigMap")
        };
        assert_eq!(*recovered_plan, strata);
        assert_eq!(resource.uid(), "config-1");
        assert!(matches!(
            client
                .recover_recorded_resource(
                    &root,
                    &policy,
                    &strata,
                    &config,
                    super::RecordedKind::RuntimeConfig
                )
                .await,
            Err("kubernetes_resource_changed")
        ));
        std::fs::write(root.join(super::DEPLOYMENT_OWNER), "active").unwrap();
        assert!(matches!(
            client
                .prepare_runtime_config_deletion(&root, &policy, &strata, &config)
                .await,
            Err("kubernetes_pending_unresolved")
        ));
        std::fs::remove_file(root.join(super::DEPLOYMENT_OWNER)).unwrap();
        client
            .prepare_runtime_config_deletion(&root, &policy, &strata, &config)
            .await
            .unwrap();
        assert!(matches!(
            client
                .create_recorded_deployment(&root, &policy, &strata, &config)
                .await,
            Err("kubernetes_journal_exists")
        ));
        assert!(matches!(
            client
                .recover_pending_deployment(&root, &policy, &strata, &config)
                .await,
            Err("kubernetes_deletion_pending")
        ));
        assert!(matches!(
            client
                .recover_pending_resource(
                    &root,
                    &policy,
                    &strata,
                    &config,
                    super::RecordedKind::RuntimeConfig
                )
                .await,
            Err("kubernetes_deletion_pending")
        ));
        assert!(matches!(
            client
                .create_recorded_resource(
                    &root,
                    &policy,
                    &strata,
                    &config,
                    super::RecordedKind::RuntimeConfig
                )
                .await,
            Err("kubernetes_deletion_pending")
        ));
        assert!(matches!(
            client
                .reconcile_runtime_config_deletion(&root, &policy, &config)
                .await,
            Err("kubernetes_resource_changed")
        ));
        assert!(matches!(
            client
                .reconcile_runtime_config_deletion(&root, &policy, &config)
                .await,
            Err("kubernetes_unavailable")
        ));
        assert!(
            client
                .reconcile_runtime_config_deletion(&root, &policy, &config)
                .await
                .unwrap()
        );
        assert!(!root.join(super::CONFIG_DELETION).exists());
        assert!(
            !root
                .join(super::RecordedKind::RuntimeConfig.names().2)
                .exists()
        );
        assert!(matches!(
            client
                .reconcile_resource(&root, &policy, &config, super::RecordedKind::RuntimeConfig)
                .await
                .unwrap(),
            super::ReconciledResource::Absent
        ));
        assert!(matches!(
            client
                .reconcile_resource(&root, &policy, &config, super::RecordedKind::RuntimeConfig)
                .await,
            Err("kubernetes_unrecorded_resource")
        ));
        let mut existing = config.clone();
        existing.storage = KubernetesStorage::Existing {
            claim: "models".into(),
        };
        assert!(matches!(
            client.named_intent(
                &policy,
                &plan,
                &existing,
                super::RecordedKind::ProvisionedClaim,
                "a".repeat(32)
            ),
            Err("kubernetes_existing_claim_not_createable")
        ));
        server.await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn import_job_lost_create_is_recovered_only_by_recorded_identity() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let certs = rustls_pemfile::certs(
            &mut &include_bytes!("../fixtures/kubernetes-tls/server.pem")[..],
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../fixtures/kubernetes-tls/server-key.der").to_vec(),
        )
        .into();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap(),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut submitted: Option<serde_json::Value> = None;
            for attempt in 0..24 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.contains("authorization: Bearer fixture.token\r\n"));
                if attempt == 6 {
                    assert!(
                        header
                            .starts_with("POST /apis/batch/v1/namespaces/strix/jobs HTTP/1.1\r\n")
                    );
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    submitted = Some(serde_json::from_slice(&body).unwrap());
                    continue;
                }
                if attempt == 14 {
                    assert!(header.starts_with("DELETE /apis/batch/v1/namespaces/strix/jobs/strix-node-1-import HTTP/1.1\r\n"));
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let options: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(options["preconditions"]["uid"], "job-1");
                    assert_eq!(options["propagationPolicy"], "Foreground");
                    continue;
                }
                let (status, body) = if attempt < 6
                    && header.starts_with("GET /apis/apps/v1/namespaces/strix/deployments/")
                    || [7, 15, 17, 19, 21, 23].contains(&attempt)
                {
                    ("404 Not Found", "{}".to_string())
                } else if attempt < 6 {
                    assert!(
                        header.contains("/replicasets?limit=500 ")
                            || header.contains("/pods?limit=500 ")
                    );
                    ("200 OK", r#"{"metadata":{},"items":[]}"#.to_string())
                } else if [12, 16, 18, 20].contains(&attempt) {
                    assert!(header.starts_with("GET /api/v1/namespaces/strix/pods?limit=500 "));
                    let item = if attempt == 12 {
                        serde_json::json!([{"metadata":{"namespace":"strix","uid":"pod-1","ownerReferences":[{"uid":"job-1"}]}}])
                    } else if attempt == 16 {
                        serde_json::json!([{"metadata":{"namespace":"strix","uid":"pod-1"}}])
                    } else {
                        serde_json::json!([])
                    };
                    (
                        "200 OK",
                        serde_json::json!({"metadata":{},"items":item}).to_string(),
                    )
                } else {
                    assert!(header.starts_with(
                        "GET /apis/batch/v1/namespaces/strix/jobs/strix-node-1-import HTTP/1.1\r\n"
                    ));
                    let mut object = submitted.clone().unwrap();
                    object["metadata"]["uid"] = serde_json::json!(if attempt == 10 {
                        "replacement"
                    } else {
                        "job-1"
                    });
                    object["metadata"]["generation"] = serde_json::json!(1);
                    if attempt == 9 {
                        object["status"] = serde_json::json!({"succeeded":1,"conditions":[{"type":"Complete","status":"True"}]});
                    }
                    ("200 OK", object.to_string())
                };
                stream.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let root =
            std::env::temp_dir().join(format!("strix-import-journal-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let token = root.join("token");
        std::fs::write(&token, "fixture.token").unwrap();
        let client = ClusterClient::new(
            "127.0.0.1".parse().unwrap(),
            port,
            "strix".into(),
            include_bytes!("../fixtures/kubernetes-tls/ca.pem"),
            token,
        )
        .unwrap();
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
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let config = WorkloadConfig {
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
        let import = crate::kube_import::ImportJobConfig {
            image: format!("example.org/strix@sha256:{}", "a".repeat(64)),
            approval_config_map: "import-approval".into(),
            offline_source_claim: Some("offline-source".into()),
            action: crate::kube_import::WorkerAction::Verify,
        };
        assert!(matches!(
            client
                .create_recorded_import(&root, &policy, &plan, &config, &import)
                .await,
            Err("kubernetes_unavailable")
        ));
        assert!(matches!(
            client
                .create_recorded_deployment(&root, &policy, &plan, &config)
                .await,
            Err("kubernetes_journal_exists")
        ));
        let mut restart_import = import.clone();
        restart_import.action = crate::kube_import::WorkerAction::Import;
        assert!(matches!(
            client
                .reconcile_import(&root, &policy, &config, &restart_import)
                .await,
            Err("kubernetes_pending_unresolved")
        ));
        let super::ReconciledImport::Owned {
            plan: recovered_plan,
            action: crate::kube_import::WorkerAction::Verify,
            job,
        } = client
            .reconcile_import(&root, &policy, &config, &restart_import)
            .await
            .unwrap()
        else {
            panic!("expected verified worker Job")
        };
        assert_eq!(*recovered_plan, plan);
        assert_eq!(
            client
                .import_state(&job, &policy, &plan, &config, &import)
                .await
                .unwrap(),
            super::ImportState::Complete
        );
        assert!(matches!(
            client
                .import_state(&job, &policy, &plan, &config, &import)
                .await,
            Err("kubernetes_import_changed")
        ));
        client
            .prepare_import_deletion(&root, &policy, &plan, &config, &import, &job)
            .await
            .unwrap();
        assert!(matches!(
            client
                .reconcile_import(&root, &policy, &config, &restart_import)
                .await,
            Err("kubernetes_unavailable")
        ));
        std::fs::remove_file(root.join(super::IMPORT_OWNER)).unwrap();
        assert!(matches!(
            client
                .create_recorded_deployment(&root, &policy, &plan, &config)
                .await,
            Err("kubernetes_journal_exists")
        ));
        assert!(matches!(
            client
                .reconcile_import(&root, &policy, &config, &restart_import)
                .await
                .unwrap(),
            super::ReconciledImport::Deleting {
                action: crate::kube_import::WorkerAction::Verify,
                ..
            }
        ));
        assert!(matches!(
            client
                .reconcile_import(&root, &policy, &config, &restart_import)
                .await
                .unwrap(),
            super::ReconciledImport::Inactive
        ));
        assert!(!root.join(super::IMPORT_DELETION).exists());
        assert!(matches!(
            client
                .reconcile_import(&root, &policy, &config, &restart_import)
                .await,
            Err("kubernetes_unrecorded_import")
        ));
        assert!(matches!(
            client
                .reconcile_import(&root, &policy, &config, &restart_import)
                .await
                .unwrap(),
            super::ReconciledImport::Inactive
        ));
        server.await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn import_status_rejects_contradictory_or_duplicate_conditions() {
        let complete = serde_json::json!({"status":{"succeeded":1,"conditions":[{"type":"Complete","status":"True"}]}});
        assert_eq!(
            super::import_state(&complete).unwrap(),
            super::ImportState::Complete
        );
        let mut duplicate = complete.clone();
        duplicate["status"]["conditions"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type":"Complete","status":"False"}));
        assert!(super::import_state(&duplicate).is_err());
        let mut conflict = complete;
        conflict["status"]["conditions"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type":"FailureTarget","status":"True"}));
        assert!(super::import_state(&conflict).is_err());
    }

    #[test]
    fn endpoint_target_rejects_replacement_and_unready_backends() {
        use serde_json::json;
        let service = CreatedService {
            origin: "https://127.0.0.1:443".into(),
            namespace: "strix".into(),
            name: "strix-node-1".into(),
            uid: "svc-1".into(),
            selector: json!({}),
            port: 8080,
            plan_digest: [0; 32],
        };
        let mut slices = json!({"items":[{"addressType":"IPv4","metadata":{"namespace":"strix","labels":{"kubernetes.io/service-name":"strix-node-1"},"ownerReferences":[{"apiVersion":"v1","kind":"Service","name":"strix-node-1","uid":"svc-1","controller":true}]},"ports":[{"name":"inference","protocol":"TCP","port":8080}],"endpoints":[{"addresses":["10.2.0.1"],"conditions":{"ready":true},"targetRef":{"kind":"Pod","namespace":"strix","name":"pod-1","uid":"pod-uid"}}]}]});
        assert_eq!(endpoint_target(&slices, &service).unwrap().0, "pod-1");
        let mut ipv6 = slices["items"][0].clone();
        ipv6["addressType"] = json!("IPv6");
        ipv6["endpoints"][0]["addresses"] = json!(["fd00::1"]);
        slices["items"].as_array_mut().unwrap().push(ipv6);
        let (_, _, addresses) = endpoint_target(&slices, &service).unwrap();
        let pod =
            json!({"status":{"podIP":"10.2.0.1","podIPs":[{"ip":"10.2.0.1"},{"ip":"fd00::1"}]}});
        assert!(pod_has_addresses(&pod, &addresses));
        assert!(!pod_has_addresses(
            &json!({"status":{"podIP":"10.2.0.1"}}),
            &addresses
        ));
        slices["items"][1]["endpoints"][0]["targetRef"]["uid"] = json!("other-pod");
        assert_eq!(
            endpoint_target(&slices, &service),
            Err("kubernetes_backend_changed")
        );
        slices["items"].as_array_mut().unwrap().pop();
        slices["items"][0]["endpoints"][0]["conditions"]["ready"] = json!(false);
        assert_eq!(
            endpoint_target(&slices, &service),
            Err("kubernetes_backend_changed")
        );
        slices["items"][0]["endpoints"][0]["conditions"]["ready"] = json!(true);
        slices["items"][0]["metadata"]["ownerReferences"][0]["uid"] = json!("other");
        assert_eq!(
            endpoint_target(&slices, &service),
            Err("kubernetes_backend_changed")
        );
    }

    #[test]
    fn service_identity_rejects_changed_endpoint_and_selector() {
        use serde_json::json;
        let selector = json!({"app":"approved"});
        let expected = CreatedService {
            origin: "https://127.0.0.1:443".into(),
            namespace: "strix".into(),
            name: "strix-node-1".into(),
            uid: "svc-1".into(),
            selector: selector.clone(),
            port: 8080,
            plan_digest: [0; 32],
        };
        let mut service = json!({"metadata":{"name":"strix-node-1","namespace":"strix","uid":"svc-1"},"spec":{"type":"ClusterIP","clusterIP":"10.0.0.1","selector":selector,"ports":[{"name":"inference","port":8080,"protocol":"TCP","targetPort":"inference"}]}});
        assert_eq!(
            check_service(&service, &expected, "10.0.0.1:8080".parse().unwrap()),
            Ok(())
        );
        assert_eq!(
            check_service(&service, &expected, "10.0.0.2:8080".parse().unwrap()),
            Err("kubernetes_service_changed")
        );
        service["spec"]["selector"] = json!({"app":"other"});
        assert_eq!(
            check_service(&service, &expected, "10.0.0.1:8080".parse().unwrap()),
            Err("kubernetes_service_changed")
        );
        service["spec"]["selector"] = json!({"app":"approved"});
        service["metadata"]["uid"] = json!("replacement");
        assert_eq!(
            check_service(&service, &expected, "10.0.0.1:8080".parse().unwrap()),
            Err("kubernetes_service_changed")
        );
    }
    use crate::{
        domain::{Adapter, Format, Profile},
        engine::Catalog,
        orchestration::{ApprovalPolicy, ApprovedPlan, KubernetesStorage},
    };

    #[test]
    fn observed_controller_and_storage_state_fail_closed_on_changes() {
        use serde_json::json;
        let expected = CreatedDeployment {
            origin: "https://127.0.0.1:443".into(),
            namespace: "strix".into(),
            name: "strix-node-1".into(),
            uid: "uid-1".into(),
            generation: 2,
            plan_digest: [0; 32],
        };
        let mut value = json!({"metadata":{"name":"strix-node-1","namespace":"strix","uid":"uid-1","generation":2},"spec":{"replicas":1},"status":{"observedGeneration":1,"replicas":1,"updatedReplicas":1,"readyReplicas":1,"availableReplicas":1}});
        assert_eq!(
            deployment_state(None, &expected),
            Ok(DeploymentState::Missing)
        );
        assert_eq!(
            deployment_state(Some(&value), &expected),
            Ok(DeploymentState::Progressing)
        );
        value["status"]["observedGeneration"] = json!(2);
        assert_eq!(
            deployment_state(Some(&value), &expected),
            Ok(DeploymentState::Available)
        );
        value["metadata"]["generation"] = json!(3);
        assert_eq!(
            deployment_state(Some(&value), &expected),
            Ok(DeploymentState::Changed)
        );
        value["metadata"]["generation"] = json!(2);
        value["metadata"]["uid"] = json!("replaced");
        assert_eq!(
            deployment_state(Some(&value), &expected),
            Ok(DeploymentState::Changed)
        );
        value["metadata"]["uid"] = json!("uid-1");
        value["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
        assert_eq!(
            deployment_state(Some(&value), &expected),
            Ok(DeploymentState::Terminating)
        );

        let storage = KubernetesStorage::Provision {
            claim: "models".into(),
            size_gib: 50,
            storage_class: Some("fast".into()),
        };
        let mut pvc = json!({"metadata":{"name":"models","namespace":"strix","uid":"claim-1"},"spec":{"storageClassName":"fast"},"status":{"phase":"Pending"}});
        assert_eq!(
            storage_state(Some(&pvc), "models", "strix", &storage, Some("claim-1")),
            Ok(StorageState::Pending)
        );
        pvc["status"]["phase"] = json!("Bound");
        assert_eq!(
            storage_state(Some(&pvc), "models", "strix", &storage, Some("claim-1")),
            Ok(StorageState::Bound)
        );
        assert_eq!(
            storage_state(Some(&pvc), "models", "strix", &storage, Some("other")),
            Ok(StorageState::Changed)
        );
        pvc["spec"]["storageClassName"] = json!("unapproved");
        assert_eq!(
            storage_state(Some(&pvc), "models", "strix", &storage, None),
            Ok(StorageState::Changed)
        );
    }

    #[tokio::test]
    async fn token_is_read_each_time_and_malformed_input_is_rejected() {
        let path =
            std::env::temp_dir().join(format!("strix-kube-token-{}", crate::random().unwrap()));
        std::fs::write(&path, "first.token").unwrap();
        assert_eq!(read_token(&path).await.unwrap(), "first.token");
        std::fs::write(&path, "rotated.token").unwrap();
        assert_eq!(read_token(&path).await.unwrap(), "rotated.token");
        std::fs::write(&path, "bad\r\nheader").unwrap();
        assert_eq!(read_token(&path).await, Err("invalid_kubernetes_token"));
        std::fs::write(&path, vec![b'a'; 8193]).unwrap();
        assert_eq!(read_token(&path).await, Err("invalid_kubernetes_token"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn tls_client_validates_ca_paths_and_rotated_token() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        use tokio_rustls::TlsAcceptor;
        let certificate = rustls_pemfile::certs(
            &mut &include_bytes!("../fixtures/kubernetes-tls/server.pem")[..],
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../fixtures/kubernetes-tls/server-key.der").to_vec(),
        )
        .into();
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certificate, key)
            .unwrap();
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let provider_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider_address = provider_listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for (path, token) in [
                (
                    "/apis/apps/v1/namespaces/strix/deployments/inference",
                    "first.token",
                ),
                (
                    "/api/v1/namespaces/strix/persistentvolumeclaims/models",
                    "second.token",
                ),
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 8192);
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.starts_with(&format!("GET {path} HTTP/1.1\r\n")));
                assert!(header.contains(&format!("authorization: Bearer {token}\r\n")));
                stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}").await.unwrap();
            }
            {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 8192);
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.starts_with(
                    "POST /api/v1/namespaces/strix/persistentvolumeclaims HTTP/1.1\r\n"
                ));
                let length: usize = header
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["spec"]["storageClassName"], "fast");
                assert_eq!(body["spec"]["resources"]["requests"]["storage"], "50Gi");
                let reply = r#"{"metadata":{"name":"models","namespace":"strix","uid":"pvc-123"}}"#;
                stream.write_all(format!("HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await.unwrap();
            }
            for attempt in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 8192);
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.starts_with("POST /api/v1/namespaces/strix/services HTTP/1.1\r\n"));
                let length: usize = header
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["kind"], "Service");
                assert_eq!(body["spec"]["type"], "ClusterIP");
                let (status, reply) = if attempt == 0 {
                    (
                        "201 Created",
                        r#"{"metadata":{"name":"strix-node-1","namespace":"strix","uid":"svc-123"}}"#,
                    )
                } else {
                    ("409 Conflict", r#"{"status":"Failure"}"#)
                };
                stream.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await.unwrap();
            }
            for method in ["POST", "DELETE"] {
                if method == "DELETE" {
                    for _ in 0..2 {
                        let (socket, _) = listener.accept().await.unwrap();
                        let mut stream = acceptor.accept(socket).await.unwrap();
                        let mut header = Vec::new();
                        while !header.ends_with(b"\r\n\r\n") {
                            assert!(header.len() < 8192);
                            header.push(stream.read_u8().await.unwrap());
                        }
                        let header = String::from_utf8(header).unwrap();
                        assert!(header.starts_with("GET /apis/apps/v1/namespaces/strix/deployments/strix-node-1 HTTP/1.1\r\n"));
                        let reply = r#"{"metadata":{"name":"strix-node-1","namespace":"strix","uid":"1234-abcd","generation":1},"spec":{"replicas":1},"status":{"observedGeneration":1,"replicas":1,"updatedReplicas":1,"readyReplicas":1,"availableReplicas":1}}"#;
                        stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await.unwrap();
                        let (socket, _) = listener.accept().await.unwrap();
                        let mut stream = acceptor.accept(socket).await.unwrap();
                        let mut header = Vec::new();
                        while !header.ends_with(b"\r\n\r\n") {
                            assert!(header.len() < 8192);
                            header.push(stream.read_u8().await.unwrap());
                        }
                        let header = String::from_utf8(header).unwrap();
                        assert!(header.starts_with(
                            "GET /api/v1/namespaces/strix/services/strix-node-1 HTTP/1.1\r\n"
                        ));
                        let reply = serde_json::json!({"metadata":{"name":"strix-node-1","namespace":"strix","uid":"svc-123"},"spec":{"type":"ClusterIP","clusterIP":"127.0.0.1","selector":{"app.kubernetes.io/name":"strix-inference","app.kubernetes.io/instance":"node-1"},"ports":[{"name":"inference","port":provider_address.port(),"protocol":"TCP","targetPort":"inference"}]}}).to_string();
                        stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await.unwrap();
                        for (path, reply) in [
                            (
                                "/apis/discovery.k8s.io/v1/namespaces/strix/endpointslices?labelSelector=kubernetes.io%2Fservice-name%3Dstrix-node-1",
                                r#"{"items":[{"addressType":"IPv4","metadata":{"namespace":"strix","labels":{"kubernetes.io/service-name":"strix-node-1"},"ownerReferences":[{"apiVersion":"v1","kind":"Service","name":"strix-node-1","uid":"svc-123","controller":true}]},"ports":[{"name":"inference","protocol":"TCP","port":8080}],"endpoints":[{"addresses":["10.2.0.1"],"conditions":{"ready":true},"targetRef":{"kind":"Pod","namespace":"strix","name":"pod-1","uid":"pod-uid"}}]}]}"#,
                            ),
                            (
                                "/api/v1/namespaces/strix/pods/pod-1",
                                r#"{"metadata":{"name":"pod-1","namespace":"strix","uid":"pod-uid","ownerReferences":[{"apiVersion":"apps/v1","kind":"ReplicaSet","name":"rs-1","uid":"rs-uid","controller":true}]},"status":{"phase":"Running","podIP":"10.2.0.1"}}"#,
                            ),
                            (
                                "/apis/apps/v1/namespaces/strix/replicasets/rs-1",
                                r#"{"metadata":{"name":"rs-1","namespace":"strix","uid":"rs-uid","ownerReferences":[{"apiVersion":"apps/v1","kind":"Deployment","name":"strix-node-1","uid":"1234-abcd","controller":true}]}}"#,
                            ),
                        ] {
                            let (socket, _) = listener.accept().await.unwrap();
                            let mut stream = acceptor.accept(socket).await.unwrap();
                            let mut header = Vec::new();
                            while !header.ends_with(b"\r\n\r\n") {
                                assert!(header.len() < 8192);
                                header.push(stream.read_u8().await.unwrap());
                            }
                            assert!(
                                String::from_utf8(header)
                                    .unwrap()
                                    .starts_with(&format!("GET {path} HTTP/1.1\r\n"))
                            );
                            stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await.unwrap();
                        }
                    }
                }
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 8192);
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                let suffix = if method == "POST" {
                    ""
                } else {
                    "/strix-node-1"
                };
                assert!(header.starts_with(&format!(
                    "{method} /apis/apps/v1/namespaces/strix/deployments{suffix} HTTP/1.1\r\n"
                )));
                assert!(header.contains("authorization: Bearer second.token\r\n"));
                let length: usize = header
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let (status, reply) = if method == "POST" {
                    assert_eq!(body["kind"], "Deployment");
                    assert_eq!(
                        body["spec"]["template"]["spec"]["containers"][0]["resources"]["limits"]["amd.com/gpu"],
                        1
                    );
                    (
                        "201 Created",
                        r#"{"metadata":{"name":"strix-node-1","namespace":"strix","uid":"1234-abcd","generation":1}}"#,
                    )
                } else {
                    assert_eq!(body["preconditions"]["uid"], "1234-abcd");
                    assert_eq!(body["propagationPolicy"], "Foreground");
                    ("202 Accepted", r#"{"status":"Success"}"#)
                };
                stream.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await.unwrap();
            }
            let (socket, _) = listener.accept().await.unwrap();
            assert!(acceptor.accept(socket).await.is_err());
        });
        let token_path =
            std::env::temp_dir().join(format!("strix-kube-tls-{}", crate::random().unwrap()));
        std::fs::write(&token_path, "first.token").unwrap();
        let client = ClusterClient::new(
            "127.0.0.1".parse().unwrap(),
            port,
            "strix".into(),
            include_bytes!("../fixtures/kubernetes-tls/ca.pem"),
            token_path.clone(),
        )
        .unwrap();
        assert_eq!(
            client.deployment("inference").await.unwrap().unwrap()["ok"],
            true
        );
        std::fs::write(&token_path, "second.token").unwrap();
        assert_eq!(client.pvc("models").await.unwrap().unwrap()["ok"], true);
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
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut config = WorkloadConfig {
            namespace: "strix".into(),
            installation: "node-1".into(),
            storage: KubernetesStorage::Existing {
                claim: "models".into(),
            },
            gpu_resource: "amd.com/gpu".into(),
            credential_secret: "runtime-key".into(),
            run_as_uid: 1000,
            run_as_gid: 1000,
            service_port: provider_address.port(),
            node_placement: None,
            service_cluster_ip: None,
        };
        let mut changed = plan.clone();
        changed.profile.alias = "unapproved".into();
        assert_eq!(
            client.create_storage(&policy, &plan, &config).await,
            Ok(None)
        );
        config.storage = KubernetesStorage::Provision {
            claim: "models".into(),
            size_gib: 50,
            storage_class: None,
        };
        assert_eq!(
            client.create_storage(&policy, &plan, &config).await,
            Err("invalid_kubernetes_storage")
        );
        config.storage = KubernetesStorage::Provision {
            claim: "models".into(),
            size_gib: 50,
            storage_class: Some("fast".into()),
        };
        assert_eq!(
            client.create_storage(&policy, &plan, &config).await,
            Ok(Some("pvc-123".into()))
        );
        assert_eq!(
            client.create_runtime_config(&policy, &plan, &config).await,
            Ok(None)
        );
        let service = client
            .create_gateway_service(&policy, &plan, &config)
            .await
            .unwrap();
        assert!(matches!(
            client.create_gateway_service(&policy, &plan, &config).await,
            Err("kubernetes_conflict")
        ));
        assert!(matches!(
            client.create_deployment(&policy, &changed, &config).await,
            Err("unapproved_plan")
        ));
        let created = client
            .create_deployment(&policy, &plan, &config)
            .await
            .unwrap();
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
        let key_path = token_path.with_extension("provider-key");
        std::fs::write(&key_path, "x".repeat(32)).unwrap();
        let probe = crate::provider::ProviderProbe::new(
            provider_address,
            key_path.clone(),
            crate::provider::ProviderNetwork::HostLoopback,
        )
        .unwrap();
        let mut other_plan = plan.clone();
        other_plan.profile.id = "other-profile".into();
        let policy_with_other =
            ApprovalPolicy::new(vec![plan.clone(), other_plan.clone()]).unwrap();
        assert_eq!(
            client
                .verify_available_identity(
                    &created,
                    &service,
                    &policy_with_other,
                    &other_plan,
                    &probe
                )
                .await,
            Err("kubernetes_plan_changed")
        );
        assert_eq!(
            client
                .verify_available_identity(&created, &service, &policy, &plan, &probe)
                .await,
            Ok(())
        );
        provider_server.await.unwrap();
        std::fs::remove_file(key_path).unwrap();
        client.delete_created(&created).await.unwrap();
        assert_eq!(
            client.deployment("../bad").await,
            Err("invalid_kubernetes_name")
        );
        let untrusted = ClusterClient::new(
            "127.0.0.1".parse().unwrap(),
            port,
            "strix".into(),
            include_bytes!("../fixtures/kubernetes-tls/untrusted-ca.pem"),
            token_path.clone(),
        )
        .unwrap();
        assert_eq!(
            untrusted.deployment("inference").await,
            Err("kubernetes_unavailable")
        );
        server.await.unwrap();
        std::fs::remove_file(token_path).unwrap();
    }

    #[test]
    fn cluster_client_rejects_missing_or_invalid_ca() {
        assert!(matches!(
            ClusterClient::new(
                "127.0.0.1".parse().unwrap(),
                443,
                "strix".into(),
                b"not a CA",
                "/tmp/token".into()
            ),
            Err("invalid_kubernetes_ca")
        ));
        assert!(matches!(
            ClusterClient::new(
                "127.0.0.1".parse().unwrap(),
                443,
                "bad/name".into(),
                b"ca",
                "/tmp/token".into()
            ),
            Err("invalid_kubernetes_configuration")
        ));
    }

    #[test]
    fn approved_workload_uses_one_gpu_and_narrow_fixed_mounts() {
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
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut config = WorkloadConfig {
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
            service_cluster_ip: None,
        };
        let objects = workload(&policy, &plan, &config).unwrap();
        let spec = &objects.deployment["spec"];
        assert_eq!(spec["replicas"], 1);
        assert_eq!(spec["strategy"]["type"], "Recreate");
        let pod = &spec["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(
            pod["containers"][0]["resources"]["limits"]["amd.com/gpu"],
            1
        );
        assert_eq!(
            pod["containers"][0]["securityContext"]["allowPrivilegeEscalation"],
            false
        );
        assert_eq!(
            pod["volumes"][0]["persistentVolumeClaim"]["claimName"],
            "models"
        );
        assert_eq!(objects.service["spec"]["type"], "ClusterIP");
        assert!(objects.pvc.is_none());
        let mut changed = plan.clone();
        changed.profile.alias = "unapproved".into();
        assert!(matches!(
            workload(&policy, &changed, &config),
            Err("unapproved_plan")
        ));
        config.storage = KubernetesStorage::Provision {
            claim: "models".into(),
            size_gib: 50,
            storage_class: Some("fast".into()),
        };
        assert_eq!(
            workload(&policy, &plan, &config).unwrap().pvc.unwrap()["metadata"]["namespace"],
            "strix"
        );
        config.gpu_resource = "../../bad".into();
        assert!(matches!(
            workload(&policy, &plan, &config),
            Err("invalid_kubernetes_configuration")
        ));
    }
}
