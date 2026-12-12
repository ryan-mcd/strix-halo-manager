//! Authenticated client for the versioned platform driver protocol.

use crate::{domain, hub, orchestration::ApprovedPlan, store};
use hyper::Uri;
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime};
use tonic::{
    Request, Status,
    metadata::AsciiMetadataValue,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};

pub mod v1 {
    tonic::include_proto!("strix.driver.v1");
}

const OBSERVE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub enum DriverStep {
    Check(v1::ProfileRef),
    Activate(v1::ProfileRef),
    Stop(v1::WorkloadIdentity),
    Import(v1::RevisionRef, String),
    Verify(v1::RevisionRef, String),
    DeleteModel(v1::RevisionRef, String),
    Cancel(String, v1::RevisionRef, String),
}

pub fn profile_ref(plan: &ApprovedPlan) -> Result<v1::ProfileRef, &'static str> {
    Ok(v1::ProfileRef {
        id: plan.profile.id.clone(),
        plan_sha256: fingerprint(plan)?,
    })
}

pub fn fingerprint(value: &impl serde::Serialize) -> Result<String, &'static str> {
    // Approved plans use integral numbers and schema keys or ASCII IDs.
    // serde_json's sorted Value map and string encoding match RFC 8785 for
    // this subset. Serialize the Value, rather than the source struct order.
    let mut value = serde_json::to_value(value).map_err(|_| "invalid_approved_plan")?;
    value.sort_all_objects();
    let canonical = serde_json::to_vec(&value).map_err(|_| "invalid_approved_plan")?;
    Ok(hex::encode(Sha256::digest(canonical)))
}

#[derive(Clone)]
pub struct DriverClient {
    client: v1::platform_driver_client::PlatformDriverClient<Channel>,
    authorization: AsciiMetadataValue,
}

impl DriverClient {
    pub fn new(origin: &str, ca: Vec<u8>, credential: &str) -> store::Result<Self> {
        Self::connect(origin, Some(ca), credential)
    }

    pub fn new_mesh(origin: &str, credential: &str) -> store::Result<Self> {
        Self::connect(origin, None, credential)
    }

    fn connect(origin: &str, ca: Option<Vec<u8>>, credential: &str) -> store::Result<Self> {
        let uri: Uri = origin.parse()?;
        let scheme = if ca.is_some() { "https" } else { "http" };
        if uri.scheme_str() != Some(scheme)
            || !uri
                .authority()
                .is_some_and(|name| !name.host().is_empty() && !name.as_str().contains('@'))
            || uri
                .path_and_query()
                .is_some_and(|path| path.as_str() != "/")
        {
            return Err(format!("driver endpoint must be a {scheme} origin").into());
        }
        if ca.as_ref().is_some_and(Vec::is_empty) || !domain::hex_len(credential, 64) {
            return Err("invalid driver trust material".into());
        }
        let mut authorization: AsciiMetadataValue = format!("Bearer {credential}").parse()?;
        authorization.set_sensitive(true);
        let endpoint = Endpoint::from(uri).connect_timeout(OBSERVE_TIMEOUT);
        let endpoint = match ca {
            Some(ca) => endpoint
                .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))?,
            None => endpoint,
        };
        Ok(Self {
            client: v1::platform_driver_client::PlatformDriverClient::new(endpoint.connect_lazy())
                .max_decoding_message_size(4 * 1024 * 1024),
            authorization,
        })
    }

    pub async fn observe(&self, installation: &str) -> Result<v1::Observation, Status> {
        self.observe_for(installation, OBSERVE_TIMEOUT).await
    }

    pub async fn is_profile_approved(
        &self,
        installation: &str,
        profile: v1::ProfileRef,
    ) -> Result<bool, Status> {
        let request = self.request(
            v1::ProfileApprovalRequest {
                installation_id: installation.into(),
                profile: Some(profile),
            },
            OBSERVE_TIMEOUT,
        );
        Ok(self
            .client
            .clone()
            .is_profile_approved(request)
            .await?
            .into_inner()
            .approved)
    }

    pub async fn read_profile_memory(
        &self,
        installation: &str,
        profile: v1::ProfileRef,
    ) -> Result<v1::ProfileMemory, Status> {
        let request = self.request(
            v1::ProfileApprovalRequest {
                installation_id: installation.into(),
                profile: Some(profile.clone()),
            },
            OBSERVE_TIMEOUT,
        );
        let memory = self
            .client
            .clone()
            .read_profile_memory(request)
            .await?
            .into_inner();
        if memory.profile.as_ref() != Some(&profile) {
            return Err(Status::data_loss(
                "driver reported memory for another profile",
            ));
        }
        Ok(memory)
    }

    pub async fn observe_for(
        &self,
        installation: &str,
        timeout: Duration,
    ) -> Result<v1::Observation, Status> {
        if !domain::id(installation) {
            return Err(Status::invalid_argument("invalid installation ID"));
        }
        let request = self.request(
            v1::ObserveRequest {
                installation_id: installation.into(),
            },
            timeout,
        );
        let observation = self.client.clone().observe(request).await?.into_inner();
        if observation.installation_id != installation {
            return Err(Status::data_loss("driver replied for another installation"));
        }
        Ok(observation)
    }

    fn request<T>(&self, message: T, timeout: Duration) -> Request<T> {
        let mut request = Request::new(message);
        request.set_timeout(timeout);
        request
            .metadata_mut()
            .insert("authorization", self.authorization.clone());
        request
    }

    pub async fn perform(
        &self,
        installation: &str,
        id: &str,
        step: DriverStep,
        timeout: Duration,
    ) -> Result<v1::OperationResult, Status> {
        let deadline = SystemTime::now() + timeout;
        let deadline = deadline
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|_| Status::internal("invalid system clock"))?;
        let operation = Some(v1::Operation {
            installation_id: installation.into(),
            id: id.into(),
            deadline_unix_millis: i64::try_from(deadline.as_millis())
                .map_err(|_| Status::invalid_argument("invalid deadline"))?,
        });
        let mut client = self.client.clone();
        let response = match step {
            DriverStep::Check(profile) => {
                client
                    .check_profile(self.request(
                        v1::ProfileRequest {
                            operation,
                            profile: Some(profile),
                        },
                        timeout,
                    ))
                    .await
            }
            DriverStep::Activate(profile) => {
                client
                    .activate(self.request(
                        v1::ProfileRequest {
                            operation,
                            profile: Some(profile),
                        },
                        timeout,
                    ))
                    .await
            }
            DriverStep::Stop(workload) => {
                client
                    .stop(self.request(
                        v1::StopRequest {
                            operation,
                            expected_workload: Some(workload),
                        },
                        timeout,
                    ))
                    .await
            }
            DriverStep::Import(model, model_sha256) => {
                client
                    .import(self.request(
                        v1::ArtifactRequest {
                            operation,
                            model: Some(model),
                            model_sha256,
                        },
                        timeout,
                    ))
                    .await
            }
            DriverStep::Verify(model, model_sha256) => {
                client
                    .verify(self.request(
                        v1::ArtifactRequest {
                            operation,
                            model: Some(model),
                            model_sha256,
                        },
                        timeout,
                    ))
                    .await
            }
            DriverStep::DeleteModel(model, model_sha256) => {
                client
                    .delete_model(self.request(
                        v1::ArtifactRequest {
                            operation,
                            model: Some(model),
                            model_sha256,
                        },
                        timeout,
                    ))
                    .await
            }
            DriverStep::Cancel(import_operation_id, model, model_sha256) => {
                client
                    .cancel_import(self.request(
                        v1::CancelImportRequest {
                            operation,
                            import_operation_id,
                            model: Some(model),
                            model_sha256,
                        },
                        timeout,
                    ))
                    .await
            }
        }?
        .into_inner();
        if response.operation_id != id
            || response
                .observed
                .as_ref()
                .is_some_and(|view| view.installation_id != installation)
        {
            return Err(Status::data_loss(
                "unexpected driver operation or installation identity",
            ));
        }
        Ok(response)
    }

    pub async fn search_hub(
        &self,
        installation: &str,
        repository: String,
    ) -> Result<hub::GgufRepository, Status> {
        let request = self.request(
            v1::HubSearchRequest {
                installation_id: installation.into(),
                repository,
            },
            Duration::from_secs(65),
        );
        let view = self.client.clone().search_hub(request).await?.into_inner();
        Ok(hub::GgufRepository {
            repo: view.repo,
            commit: view.commit,
            files: view
                .files
                .into_iter()
                .map(|file| hub::GgufFile {
                    path: file.path,
                    bytes: file.bytes,
                    digest: file.digest,
                    shards: file
                        .shards
                        .into_iter()
                        .map(|shard| hub::GgufShard {
                            path: shard.path,
                            bytes: shard.bytes,
                            digest: shard.digest,
                        })
                        .collect(),
                })
                .collect(),
        })
    }

    pub async fn approve_hub(
        &self,
        installation: &str,
        repository: String,
        commit: String,
        path: String,
    ) -> Result<ApprovedPlan, Status> {
        let request = self.request(
            v1::HubApprovalRequest {
                installation_id: installation.into(),
                repository,
                commit,
                path,
            },
            Duration::from_secs(65),
        );
        let result = self.client.clone().approve_hub(request).await?.into_inner();
        let plan: ApprovedPlan = serde_json::from_slice(&result.approved_plan_json)
            .map_err(|_| Status::data_loss("invalid approved plan"))?;
        domain::preview(&plan.model, &plan.runtime, &plan.profile, true)
            .map_err(Status::data_loss)?;
        Ok(plan)
    }

    pub async fn register_runtime_plan(
        &self,
        installation: &str,
        plan: &ApprovedPlan,
        preview_only: bool,
    ) -> Result<(), Status> {
        let plan_json = serde_json::to_vec(plan)
            .map_err(|_| Status::invalid_argument("invalid_runtime_plan"))?;
        let request = self.request(
            v1::RuntimePlanRequest {
                installation_id: installation.into(),
                plan_json,
                preview_only,
            },
            Duration::from_secs(20),
        );
        if !self
            .client
            .clone()
            .register_runtime_plan(request)
            .await?
            .into_inner()
            .approved
        {
            return Err(Status::failed_precondition("runtime_plan_rejected"));
        }
        Ok(())
    }
}
