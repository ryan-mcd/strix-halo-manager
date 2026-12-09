//! File staging and pinned Hub metadata used inside the Podman driver's image.
//! The Go process owns request authorization, the operation journal and worker lifetime.

use std::{io::Read, path::Path};
use strix_manager::{
    domain::{Runtime, Source},
    hub::HubClient,
    import_worker, store,
};

fn read_ca(path: &Path) -> store::Result<Vec<u8>> {
    let mut pem = Vec::new();
    std::fs::File::open(path)?
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut pem)?;
    Ok(pem)
}

pub(super) async fn run(args: &[std::ffi::OsString]) -> store::Result<()> {
    match args {
        [command, ca, repo] if command == "search" => {
            let hub = HubClient::new(&read_ca(Path::new(ca))?)?;
            let metadata = hub
                .gguf_repository(repo.to_str().ok_or("invalid_hub_repository")?, None)
                .await?;
            serde_json::to_writer(std::io::stdout().lock(), &metadata)?;
        }
        [command, ca, repo, commit, file] if command == "approve" => {
            let runtime: Runtime =
                serde_json::from_reader(std::io::stdin().lock().take(64 * 1024 + 1))?;
            let hub = HubClient::new(&read_ca(Path::new(ca))?)?;
            let plan = hub
                .approve_gguf(
                    repo.to_str().ok_or("invalid_hub_repository")?.into(),
                    commit.to_str().ok_or("invalid_hub_revision")?.into(),
                    file.to_str().ok_or("invalid_hub_path")?.into(),
                    &runtime,
                )
                .await?;
            serde_json::to_writer(std::io::stdout().lock(), &plan)?;
        }
        [command, id, revision, root, source, ca] if command == "import" => {
            let id = id.to_str().ok_or("invalid_model_identifier")?;
            let revision = revision.to_str().ok_or("invalid_model_revision")?;
            let mut manifest = Vec::new();
            std::io::stdin()
                .lock()
                .take(4 * 1024 * 1024 + 1)
                .read_to_end(&mut manifest)?;
            let (policy, model) = import_worker::select_model(&manifest, id, revision)?;
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let ca = if matches!(model.source, Source::HuggingFace { .. }) {
                Some(read_ca(Path::new(ca))?)
            } else {
                None
            };
            import_worker::import(
                policy,
                model,
                Path::new(root),
                Path::new(source),
                nix::unistd::geteuid().as_raw(),
                ca.as_deref(),
                Box::pin(async move {
                    let _ = terminate.recv().await;
                }),
            )
            .await?;
        }
        _ => return Err("invalid Podman artifact worker invocation".into()),
    }
    Ok(())
}
