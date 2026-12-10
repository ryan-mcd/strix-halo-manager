//! Adapt the private platform-driver protocol to the controller's job engine.

use crate::controller::optional_path;
use std::{fs::File, io::Read, time::Duration};
use strix_manager::{
    domain::{self, Model},
    driver::{
        DriverClient,
        v1::{InstallationState, Observation},
    },
    engine::{BackendFuture, Orchestrator},
    host::{self, Command},
    now, store,
    telemetry::{BenchmarkReading, Sample},
    transport_tls::InternalTransport,
};

mod platform;
pub(super) use platform::{Platform, PlatformDriver};

pub(super) struct DriverFixture {
    client: DriverClient,
    installation: String,
}

impl DriverFixture {
    pub(super) fn from_env(controller_credential: &str) -> store::Result<Self> {
        let (client, installation, _) = driver_settings(controller_credential)?;
        Ok(Self {
            client,
            installation,
        })
    }
}

fn driver_settings(controller_credential: &str) -> store::Result<(DriverClient, String, String)> {
    let installation = std::env::var("STRIX_DRIVER_INSTALLATION")?;
    if !domain::id(&installation) {
        return Err("invalid STRIX_DRIVER_INSTALLATION".into());
    }
    let credential = host::secret(
        &optional_path("STRIX_DRIVER_TOKEN_FILE").ok_or("STRIX_DRIVER_TOKEN_FILE missing")?,
    )?;
    if credential == controller_credential {
        return Err("driver credential must differ from console-to-controller credential".into());
    }
    let origin = std::env::var("STRIX_DRIVER_URL")?;
    let ca_path = optional_path("STRIX_DRIVER_CA_FILE");
    let client = match InternalTransport::from_env("STRIX_DRIVER_TRANSPORT")? {
        InternalTransport::Tls => {
            let mut ca = Vec::new();
            File::open(ca_path.ok_or("STRIX_DRIVER_CA_FILE missing")?)?
                .take(1_048_577)
                .read_to_end(&mut ca)?;
            if ca.len() > 1_048_576 {
                return Err("driver CA exceeds size limit".into());
            }
            DriverClient::new(&origin, ca, &credential)?
        }
        InternalTransport::Mesh if ca_path.is_some() => {
            return Err("STRIX_DRIVER_CA_FILE is incompatible with mesh transport".into());
        }
        InternalTransport::Mesh => DriverClient::new_mesh(&origin, &credential)?,
    };
    Ok((client, installation, credential))
}

impl Orchestrator for DriverFixture {
    fn simulated(&self) -> bool {
        true
    }

    fn observe(&self) -> BackendFuture<'_, Sample> {
        Box::pin(async move {
            match self.client.observe(&self.installation).await {
                Ok(observation) => match sample(observation) {
                    Some(sample) => return sample,
                    None => eprintln!("driver fixture returned an invalid observation"),
                },
                Err(error) => eprintln!("driver fixture observation failed: {:?}", error.code()),
            }
            Sample {
                timestamp: now(),
                simulated: true,
                backend_status: "unavailable".into(),
                ..Sample::default()
            }
        })
    }

    fn import<'a>(
        &'a self,
        _model: Model,
        _cancelled: BackendFuture<'a, ()>,
    ) -> BackendFuture<'a, Result<(), &'static str>> {
        Box::pin(async { Err("driver_fixture_read_only") })
    }

    fn call(
        &self,
        _command: Command,
        _timeout: Duration,
    ) -> BackendFuture<'_, Result<(), &'static str>> {
        Box::pin(async { Err("driver_fixture_read_only") })
    }

    fn benchmark(
        &self,
        _profile: String,
    ) -> BackendFuture<'_, Result<BenchmarkReading, &'static str>> {
        Box::pin(async { Err("driver_fixture_read_only") })
    }
}

fn sample(observation: Observation) -> Option<Sample> {
    let state = installation_state(&observation)?;
    let workload = observation
        .workload
        .map(|identity| identity.profile.unwrap().id);
    let (observed, state) = match state {
        InstallationState::Ready => (true, "ready"),
        InstallationState::Inactive => (true, "inactive"),
        InstallationState::Starting => (true, "loading"),
        InstallationState::Stopping => (true, "draining"),
        InstallationState::Failed => (true, "failed"),
        InstallationState::OwnershipUncertain => (false, "external_or_unapproved"),
        InstallationState::Unavailable => (false, "unavailable"),
        _ => return None,
    };
    Some(Sample {
        timestamp: now(),
        simulated: true,
        observed,
        active_profile: workload,
        backend_status: state.into(),
        host_available_bytes: observation.host_available_bytes,
        active_requests: observation.active_requests,
        queued_requests: observation.queued_requests,
        prompt_counter: observation.prompt_tokens,
        decode_counter: observation.decoded_tokens,
        ..Sample::default()
    })
}

fn installation_state(observation: &Observation) -> Option<InstallationState> {
    let workload = match &observation.workload {
        Some(workload) => {
            let profile = workload.profile.as_ref()?;
            if workload.id.is_empty()
                || workload.id.len() > 256
                || workload.activation_operation_id.is_empty()
                || workload.activation_operation_id.len() > 256
                || !domain::id(&profile.id)
                || !domain::hex_len(&profile.plan_sha256, 64)
            {
                return None;
            }
            true
        }
        None => false,
    };
    let state = InstallationState::try_from(observation.state).ok()?;
    match state {
        InstallationState::Ready
        | InstallationState::Starting
        | InstallationState::Stopping
        | InstallationState::Failed
            if workload =>
        {
            Some(state)
        }
        InstallationState::Inactive
        | InstallationState::OwnershipUncertain
        | InstallationState::Unavailable
            if !workload =>
        {
            Some(state)
        }
        _ => None,
    }
}
