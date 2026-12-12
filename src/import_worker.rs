//! Approved, bounded model import for an isolated Kubernetes worker.
//! All paths are supplied by its trusted administrator, never by web requests.
use crate::{
    artifacts,
    domain::{Model, Source},
    engine::BackendFuture,
    orchestration::{ApprovalPolicy, ApprovedPlan, MAX_OPERATOR_PLAN_BYTES, operator_plan_policy},
};
use serde::Deserialize;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerApproval {
    pub plans: Vec<ApprovedPlan>,
}

/// A browser-selected model is only an identifier: the administrator-owned
/// policy supplies the complete source, manifest and digest requirements.
pub fn select_model(
    bytes: &[u8],
    id: &str,
    revision: &str,
) -> Result<(ApprovalPolicy, Model), &'static str> {
    if bytes.len() > 4 * 1024 * 1024
        || !crate::domain::id(id)
        || !crate::domain::hex_len(revision, 64)
    {
        return Err("invalid_import_configuration");
    }
    let config: WorkerApproval =
        serde_json::from_slice(bytes).map_err(|_| "invalid_import_configuration")?;
    let policy = ApprovalPolicy::new(config.plans)?;
    let model = policy
        .plans()
        .iter()
        .find(|plan| plan.model.reference.id == id && plan.model.reference.revision == revision)
        .map(|plan| plan.model.clone())
        .ok_or("unapproved_model")?;
    Ok((policy, model))
}

pub fn select_operator_model(
    installed: &[u8],
    encoded: &str,
    id: &str,
    revision: &str,
) -> Result<(ApprovalPolicy, Model), &'static str> {
    if installed.len() > 4 * 1024 * 1024 || encoded.len() > MAX_OPERATOR_PLAN_BYTES {
        return Err("invalid_import_configuration");
    }
    let installed: WorkerApproval =
        serde_json::from_slice(installed).map_err(|_| "invalid_import_configuration")?;
    let plan: ApprovedPlan =
        serde_json::from_str(encoded).map_err(|_| "invalid_import_configuration")?;
    if plan.model.reference.id != id || plan.model.reference.revision != revision {
        return Err("unapproved_model");
    }
    let policy = operator_plan_policy(&plan, &installed.plans)?;
    Ok((policy, plan.model))
}

/// Copies or downloads only manifest-listed files, then verifies and atomically
/// publishes the approved revision. The store owner remains trusted afterwards.
pub async fn import<'a>(
    policy: ApprovalPolicy,
    model: Model,
    store: &Path,
    offline_root: &Path,
    owner_uid: u32,
    hub_ca: Option<&[u8]>,
    cancelled: BackendFuture<'a, ()>,
) -> Result<(), &'static str> {
    policy.authorize_model(&model)?;
    if matches!(model.source, Source::HuggingFace { .. }) {
        let target = store
            .join("models")
            .join(&model.reference.id)
            .join(&model.reference.revision);
        match std::fs::symlink_metadata(target) {
            Ok(_) => return verify(policy, model, store, owner_uid, cancelled).await,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("artifact_open_failed"),
        }
        let client = crate::hub::HubClient::new(hub_ca.ok_or("hub_ca_not_configured")?)?;
        return client
            .import(&policy, &model, store, owner_uid, cancelled)
            .await;
    }
    let source = offline_root
        .join(&model.reference.id)
        .join(&model.reference.revision);
    let store = store.to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_on_drop = artifacts::CancelOnDrop(stop.clone());
    let worker_stop = stop.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        artifacts::import_offline(&policy, &model, &source, &store, owner_uid, &worker_stop)
    });
    tokio::select! {
        biased;
        () = cancelled => {
            stop.store(true, Ordering::Release);
            let _ = worker.await;
            Err("host_import_cancelled")
        }
        result = &mut worker => result.map_err(|_| "artifact_import_failed")?.map(|_| ()),
    }
}

/// Verify the published revision without consulting the original source.
/// The trusted PVC owner must prevent changes after verification.
pub async fn verify<'a>(
    policy: ApprovalPolicy,
    model: Model,
    store: &Path,
    owner_uid: u32,
    cancelled: BackendFuture<'a, ()>,
) -> Result<(), &'static str> {
    policy.authorize_model(&model)?;
    let target = store
        .join("models")
        .join(&model.reference.id)
        .join(&model.reference.revision);
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_on_drop = artifacts::CancelOnDrop(stop.clone());
    let worker_stop = stop.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        artifacts::verify_with_cancel(&policy, &model, &target, owner_uid, &worker_stop)
    });
    tokio::select! {
        biased;
        () = cancelled => { stop.store(true, Ordering::Release); let _ = worker.await; Err("host_import_cancelled") }
        result = &mut worker => result.map_err(|_| "artifact_verification_failed")?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::Profile, engine::Catalog};

    #[tokio::test]
    async fn approved_worker_imports_only_selected_immutable_model() {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let model = catalog.models.remove(0);
        let runtime = catalog.runtimes.remove(0);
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
        let bytes = serde_json::to_vec(
            &serde_json::json!({"plans":[ApprovedPlan { profile, model: model.clone(), runtime }]}),
        )
        .unwrap();
        assert!(matches!(
            select_model(&bytes, "unapproved", &model.reference.revision),
            Err("unapproved_model")
        ));
        assert!(matches!(
            select_model(&bytes, "../models", &model.reference.revision),
            Err("invalid_import_configuration")
        ));
        let (policy, selected) =
            select_model(&bytes, &model.reference.id, &model.reference.revision).unwrap();
        let root = std::env::temp_dir().join(format!("strix-worker-{}", crate::random().unwrap()));
        let source = root.join("source");
        let store = root.join("store");
        let input = source
            .join(&model.reference.id)
            .join(&model.reference.revision);
        std::fs::create_dir_all(&input).unwrap();
        std::fs::create_dir(&store).unwrap();
        std::fs::write(
            input.join("model.bin"),
            include_bytes!("../fixtures/model.bin"),
        )
        .unwrap();
        import(
            policy.clone(),
            selected.clone(),
            &store,
            &source,
            nix::unistd::geteuid().as_raw(),
            None,
            Box::pin(std::future::pending()),
        )
        .await
        .unwrap();
        let target = store
            .join("models")
            .join(&model.reference.id)
            .join(&model.reference.revision)
            .join("model.bin");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            include_bytes!("../fixtures/model.bin")
        );
        std::fs::remove_dir_all(source).unwrap();
        verify(
            policy.clone(),
            selected.clone(),
            &store,
            nix::unistd::geteuid().as_raw(),
            Box::pin(std::future::pending()),
        )
        .await
        .unwrap();
        let mut hub_plan = policy.plans()[0].clone();
        hub_plan.model.source = Source::HuggingFace {
            repo: "publisher/staged-model".into(),
            commit: "a".repeat(40),
            first: "model.bin".into(),
        };
        let hub_model = hub_plan.model.clone();
        let hub_policy = ApprovalPolicy::new(vec![hub_plan]).unwrap();
        import(
            hub_policy.clone(),
            hub_model.clone(),
            &store,
            root.as_path(),
            nix::unistd::geteuid().as_raw(),
            None,
            Box::pin(std::future::pending()),
        )
        .await
        .unwrap();
        std::fs::write(&target, vec![b'x'; model.files[0].bytes as usize]).unwrap();
        assert_eq!(
            import(
                hub_policy,
                hub_model,
                &store,
                root.as_path(),
                nix::unistd::geteuid().as_raw(),
                None,
                Box::pin(std::future::pending()),
            )
            .await,
            Err("artifact_digest_or_metadata_mismatch")
        );
        assert!(
            verify(
                policy,
                selected,
                &store,
                nix::unistd::geteuid().as_raw(),
                Box::pin(std::future::pending())
            )
            .await
            .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
