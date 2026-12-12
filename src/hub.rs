//! Restricted pinned Hugging Face downloads into verified private staging.
//! Only public files are supported; no ambient credentials or proxies are used.
use crate::{
    artifacts::ImportStage,
    domain::{Model, Source},
    engine::BackendFuture,
    orchestration::{ApprovalPolicy, ApprovedPlan},
};
use axum::body::Body;
use hyper::{Request, StatusCode, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::io::AsyncWriteExt;
use tokio_stream::StreamExt;

/// Public immutable GGUF entries offered by the Hub metadata endpoint.
#[derive(Clone, Debug, serde::Serialize)]
pub struct GgufRepository {
    pub repo: String,
    pub commit: String,
    pub files: Vec<GgufFile>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GgufFile {
    pub path: String,
    pub bytes: u64,
    pub digest: String,
    pub shards: Vec<GgufShard>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GgufShard {
    pub path: String,
    pub bytes: u64,
    pub digest: String,
}

pub(crate) fn operator_plan(
    model: Model,
    runtime: &crate::domain::Runtime,
) -> Result<ApprovedPlan, &'static str> {
    use crate::domain::{Adapter, FileRole, Format, Profile};
    use sha2::{Digest, Sha256};
    if !model.valid()
        || model.format != Format::Gguf
        || !matches!(model.source, Source::HuggingFace { .. })
        || model
            .files
            .iter()
            .any(|file| file.role != FileRole::Weights)
        || !crate::hub::complete_gguf_paths(
            &model
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
        )
        || !matches!(&model.source, Source::HuggingFace { first, .. } if first == &model.files[0].path)
        || !matches!(
            runtime.adapter,
            Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1
        )
    {
        return Err("invalid_hub_model");
    }
    let mut digest = Sha256::new();
    digest.update(model.reference.key().as_bytes());
    let id = format!("hf-{}", &hex::encode(digest.finalize())[..24]);
    let profile = Profile {
        schema: 1,
        id: id.clone(),
        alias: id,
        model: model.reference.clone(),
        runtime: runtime.reference.clone(),
        settings: runtime
            .parameters
            .iter()
            .map(|(key, value)| (key.clone(), value.default))
            .collect(),
    };
    crate::domain::preview(&model, runtime, &profile, true)?;
    Ok(ApprovedPlan {
        model,
        runtime: runtime.clone(),
        profile,
    })
}

/// Parse llama.cpp's standard fixed-width shard suffix and retain the full prefix.
pub(crate) fn gguf_shard(path: &str) -> Option<(&str, usize, usize)> {
    let stem = path.strip_suffix(".gguf")?;
    let (before, total) = stem.rsplit_once("-of-")?;
    let (prefix, index) = before.rsplit_once('-')?;
    if prefix.is_empty()
        || index.len() != 5
        || total.len() != 5
        || !index.bytes().all(|b| b.is_ascii_digit())
        || !total.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let index = index.parse().ok()?;
    let total = total.parse().ok()?;
    if !(2..=128).contains(&total) || index == 0 || index > total {
        return None;
    }
    Some((prefix, index, total))
}

pub(crate) fn complete_gguf_paths(paths: &[&str]) -> bool {
    if paths.len() == 1 {
        return paths[0].ends_with(".gguf") && !paths[0].contains("-of-");
    }
    let Some((prefix, 1, total)) = paths.first().and_then(|path| gguf_shard(path)) else {
        return false;
    };
    paths.len() == total
        && paths
            .iter()
            .enumerate()
            .all(|(i, path)| gguf_shard(path) == Some((prefix, i + 1, total)))
}

const HOSTS: &[&str] = &[
    "huggingface.co",
    "us.aws.cdn.hf.co",
    "eu.aws.cdn.hf.co",
    "cas-bridge.xethub.hf.co",
    "cdn-lfs.hf.co",
    "cdn-lfs-us-1.hf.co",
    "cdn-lfs-eu-1.hf.co",
];

#[derive(Clone)]
pub struct HubClient {
    client: Client<HttpsConnector<HttpConnector>, Body>,
    #[cfg(test)]
    fixture_port: Option<u16>,
}

impl HubClient {
    pub fn new(ca_pem: &[u8]) -> Result<Self, &'static str> {
        if ca_pem.is_empty() || ca_pem.len() > 4 * 1024 * 1024 {
            return Err("invalid_hub_ca");
        }
        let certs = rustls_pemfile::certs(&mut std::io::Cursor::new(ca_pem))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "invalid_hub_ca")?;
        if certs.is_empty() || certs.len() > 512 {
            return Err("invalid_hub_ca");
        }
        let mut roots = rustls::RootCertStore::empty();
        for cert in certs {
            roots.add(cert).map_err(|_| "invalid_hub_ca")?;
        }
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_only()
            .enable_http1()
            .build();
        Ok(Self {
            client: Client::builder(TokioExecutor::new()).build(connector),
            #[cfg(test)]
            fixture_port: None,
        })
    }

    /// Fetch metadata directly from the public Hub; callers cannot choose URLs
    /// or supply checksums. Only complete immutable LFS GGUFs are offered.
    pub async fn gguf_repository(
        &self,
        repo: &str,
        revision: Option<&str>,
    ) -> Result<GgufRepository, &'static str> {
        if !crate::domain::relative(repo) || repo.split('/').count() != 2 {
            return Err("invalid_hub_repository");
        }
        if revision.is_some_and(|revision| !crate::domain::hex_len(revision, 40)) {
            return Err("invalid_hub_revision");
        }
        let path = match revision {
            Some(revision) => format!("/api/models/{repo}/revision/{revision}?blobs=true"),
            None => format!("/api/models/{repo}?blobs=true"),
        };
        let uri: Uri = format!("https://huggingface.co{path}")
            .parse()
            .map_err(|_| "invalid_hub_repository")?;
        let request = Request::get(uri)
            .header("accept-encoding", "identity")
            .body(Body::empty())
            .map_err(|_| "hub_metadata_failed")?;
        let response = tokio::time::timeout(Duration::from_secs(30), self.client.request(request))
            .await
            .map_err(|_| "hub_metadata_failed")?
            .map_err(|_| "hub_metadata_failed")?;
        if response.status() != StatusCode::OK {
            return Err("hub_metadata_failed");
        }
        let bytes = tokio::time::timeout(
            Duration::from_secs(30),
            axum::body::to_bytes(Body::new(response.into_body()), 4 * 1024 * 1024),
        )
        .await
        .map_err(|_| "hub_metadata_failed")?
        .map_err(|_| "hub_metadata_failed")?;
        parse_gguf_repository(repo, revision, &bytes)
    }

    /// Resolve an operator-selected complete GGUF against the immutable Hub commit.
    pub async fn approve_gguf(
        &self,
        repo: String,
        commit: String,
        path: String,
        runtime: &crate::domain::Runtime,
    ) -> Result<ApprovedPlan, &'static str> {
        use crate::domain::{ArtifactFile, FileRole, Format, Revision};
        use sha2::{Digest, Sha256};
        let repository = self.gguf_repository(&repo, Some(&commit)).await?;
        let file = repository
            .files
            .into_iter()
            .find(|file| file.path == path)
            .ok_or("hub_file_unavailable")?;
        let mut digest = Sha256::new();
        digest.update(repo.as_bytes());
        digest.update(b"\0");
        digest.update(path.as_bytes());
        let id = format!("hub-{}", &hex::encode(digest.finalize())[..24]);
        let name = path.rsplit('/').next().unwrap_or("GGUF");
        let name: String = name.chars().take(128).collect();
        let revision = if file.shards.len() == 1 {
            file.digest.clone()
        } else {
            let mut hash = Sha256::new();
            for shard in &file.shards {
                hash.update(shard.path.as_bytes());
                hash.update(b"\0");
                hash.update(shard.digest.as_bytes());
                hash.update(b"\0");
                hash.update(shard.bytes.to_be_bytes());
            }
            hex::encode(hash.finalize())
        };
        let model = Model {
            schema: 1,
            reference: Revision { id, revision },
            name,
            architecture: "GGUF".into(),
            format: Format::Gguf,
            quantization: "GGUF".into(),
            tokenizer: "gguf".into(),
            source: Source::HuggingFace {
                repo,
                commit,
                first: path.clone(),
            },
            files: file
                .shards
                .into_iter()
                .map(|shard| ArtifactFile {
                    path: shard.path,
                    digest: shard.digest,
                    bytes: shard.bytes,
                    role: FileRole::Weights,
                })
                .collect(),
            // Conservative planning allowance; this is not model metadata
            // and cannot guarantee that inference fits in memory.
            estimated_kv_bytes_per_token: Some(4_194_304),
            compatibility: Vec::new(),
        };
        operator_plan(model, runtime)
    }

    fn allowed(&self, uri: &Uri) -> bool {
        if uri.scheme_str() != Some("https")
            || uri
                .authority()
                .is_none_or(|authority| authority.as_str().contains('@'))
            || uri.to_string().contains('#')
            || uri.path().contains('\\')
        {
            return false;
        }
        #[cfg(test)]
        if let Some(port) = self.fixture_port {
            return uri.host() == Some("127.0.0.1") && uri.port_u16() == Some(port);
        }
        HOSTS.contains(&uri.host().unwrap_or("")) && uri.port_u16().is_none_or(|port| port == 443)
    }

    fn initial(&self, repo: &str, commit: &str, path: &str) -> Result<Uri, &'static str> {
        #[cfg(test)]
        if let Some(port) = self.fixture_port {
            return format!("https://127.0.0.1:{port}/{repo}/resolve/{commit}/{path}")
                .parse()
                .map_err(|_| "invalid_hub_url");
        }
        format!("https://huggingface.co/{repo}/resolve/{commit}/{path}")
            .parse()
            .map_err(|_| "invalid_hub_url")
    }

    fn redirect(&self, previous: &Uri, location: &str) -> Result<Uri, &'static str> {
        if location.len() > 16 * 1024 || location.contains('#') || location.contains('\\') {
            return Err("invalid_hub_redirect");
        }
        let value = if location.starts_with('/') && !location.starts_with("//") {
            format!(
                "https://{}{location}",
                previous.authority().ok_or("invalid_hub_redirect")?
            )
        } else {
            location.to_owned()
        };
        let uri: Uri = value.parse().map_err(|_| "invalid_hub_redirect")?;
        if !self.allowed(&uri) {
            return Err("invalid_hub_redirect");
        }
        Ok(uri)
    }

    async fn download_response(
        &self,
        mut uri: Uri,
        offset: u64,
        bytes: u64,
    ) -> Result<Body, &'static str> {
        for redirects in 0..=5 {
            if !self.allowed(&uri) {
                return Err("invalid_hub_url");
            }
            let mut request = Request::get(uri.clone()).header("accept-encoding", "identity");
            if offset > 0 {
                request = request.header("range", format!("bytes={offset}-"));
            }
            let request = request.body(Body::empty()).map_err(|_| "invalid_hub_url")?;
            let response =
                tokio::time::timeout(Duration::from_secs(60), self.client.request(request))
                    .await
                    .map_err(|_| "hub_download_deadline")?
                    .map_err(|_| "hub_download_failed")?;
            let status = response.status();
            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) && redirects < 5
            {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                    .ok_or("invalid_hub_redirect")?;
                uri = self.redirect(&uri, location)?;
                continue;
            }
            if status.is_server_error()
                || matches!(
                    status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                )
            {
                return Err("hub_download_failed");
            }
            let headers = response.headers();
            if offset == 0 {
                if status != StatusCode::OK {
                    return Err("hub_download_rejected");
                }
            } else {
                let expected = format!("bytes {offset}-{}/{bytes}", bytes - 1);
                if status != StatusCode::PARTIAL_CONTENT
                    || headers
                        .get("content-range")
                        .and_then(|value| value.to_str().ok())
                        != Some(expected.as_str())
                {
                    return Err("invalid_hub_download_range");
                }
            }
            if headers
                .get("content-encoding")
                .is_some_and(|value| value.as_bytes() != b"identity")
                || headers.get("content-length").is_some_and(|length| {
                    length.to_str().ok().and_then(|s| s.parse::<u64>().ok()) != Some(bytes - offset)
                })
            {
                return Err("artifact_size_or_type_mismatch");
            }
            return Ok(Body::new(response.into_body()));
        }
        Err("invalid_hub_redirect")
    }

    /// Download exactly the approved files at the approved immutable commit.
    /// Files are streamed, verified and published without overwriting a revision.
    pub async fn import<'a>(
        &self,
        policy: &ApprovalPolicy,
        model: &Model,
        store: &Path,
        owner_uid: u32,
        cancelled: BackendFuture<'a, ()>,
    ) -> Result<(), &'static str> {
        self.import_with_guard(policy, model, store, owner_uid, cancelled, None)
            .await
    }

    /// The optional operation guard remains held by the publication worker if
    /// its async caller is dropped while blocking verification is running.
    pub(crate) async fn import_with_guard<'a>(
        &self,
        policy: &ApprovalPolicy,
        model: &Model,
        store: &Path,
        owner_uid: u32,
        mut cancelled: BackendFuture<'a, ()>,
        operation: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<(), &'static str> {
        policy.authorize_model(model)?;
        if !model.valid() {
            return Err("invalid_model");
        }
        let Source::HuggingFace { repo, commit, .. } = &model.source else {
            return Err("unsupported_import_source");
        };
        let free = nix::sys::statvfs::statvfs(store).map_err(|_| "artifact_space_unavailable")?;
        let available = u128::from(free.blocks_available()) * u128::from(free.fragment_size());
        if available < u128::from(model.bytes()) + 512 * 1024 * 1024 {
            return Err("insufficient_artifact_space");
        }
        let stage = ImportStage::new(policy, model, store, owner_uid)?;
        macro_rules! until_cancelled {
            ($operation:expr) => {
                tokio::select! { biased; () = &mut cancelled => return Err("host_import_cancelled"), result = $operation => result }
            };
        }
        for expected in &model.files {
            let uri = self.initial(repo, commit, &expected.path)?;
            let mut output = tokio::fs::File::from_std(stage.file(&expected.path)?);
            let mut digest = Sha256::new();
            let mut total = 0u64;
            let mut progress = 0;
            let mut retries = 0;
            loop {
                let transfer = async {
                    let mut stream = self
                        .download_response(uri.clone(), total, expected.bytes)
                        .await?
                        .into_data_stream();
                    while let Some(chunk) =
                        tokio::time::timeout(Duration::from_secs(60), stream.next())
                            .await
                            .map_err(|_| "hub_download_deadline")?
                    {
                        let chunk = chunk.map_err(|error| {
                            eprintln!("Hugging Face response body interrupted: {error}");
                            "hub_download_failed"
                        })?;
                        let end = total
                            .checked_add(chunk.len() as u64)
                            .ok_or("artifact_size_or_type_mismatch")?;
                        if chunk.len() > 4 * 1024 * 1024 || end > expected.bytes {
                            return Err("artifact_size_or_type_mismatch");
                        }
                        output
                            .write_all(&chunk)
                            .await
                            .map_err(|_| "artifact_import_failed")?;
                        digest.update(&chunk);
                        total = end;
                    }
                    if total != expected.bytes {
                        return Err("hub_download_failed");
                    }
                    Ok(())
                };
                let error = match until_cancelled!(transfer) {
                    Ok(()) => break,
                    Err(error @ ("hub_download_failed" | "hub_download_deadline"))
                        if total < expected.bytes =>
                    {
                        error
                    }
                    Err(error) => return Err(error),
                };
                // Allow repeated recoveries on long transfers while bounding retries
                // on an endpoint that stalls or returns only a few bytes at a time.
                if total - progress >= 1024 * 1024 {
                    retries = 0;
                    progress = total;
                }
                if retries == 4 {
                    return Err(error);
                }
                eprintln!(
                    "Retrying Hugging Face download for {} at byte {total}: {error}",
                    expected.path
                );
                until_cancelled!(tokio::time::sleep(Duration::from_secs(1 << retries)));
                retries += 1;
            }
            if hex::encode(digest.finalize()) != expected.digest {
                return Err("artifact_digest_or_metadata_mismatch");
            }
            until_cancelled!(output.sync_all()).map_err(|_| "artifact_import_failed")?;
        }
        let policy = policy.clone();
        let model = model.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let _stop_on_drop = crate::artifacts::CancelOnDrop(stop.clone());
        let worker_stop = stop.clone();
        let mut worker = tokio::task::spawn_blocking(move || {
            let _operation = operation;
            stage.publish(&policy, &model, owner_uid, &worker_stop)
        });
        tokio::select! {
            biased;
            () = &mut cancelled => { stop.store(true, Ordering::Release); let _ = worker.await; Err("host_import_cancelled") }
            result = &mut worker => result.map_err(|_| "artifact_import_failed")?.map(|_| ()),
        }
    }
}

fn parse_gguf_repository(
    repo: &str,
    revision: Option<&str>,
    bytes: &[u8],
) -> Result<GgufRepository, &'static str> {
    let info: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| "hub_metadata_failed")?;
    let commit = info["sha"]
        .as_str()
        .filter(|s| crate::domain::hex_len(s, 40))
        .ok_or("hub_metadata_failed")?
        .to_owned();
    if revision.is_some_and(|revision| revision != commit) {
        return Err("hub_metadata_failed");
    }
    let siblings = info["siblings"].as_array().ok_or("hub_metadata_failed")?;
    let mut files = Vec::new();
    let mut groups: std::collections::BTreeMap<(String, usize), Vec<GgufShard>> =
        std::collections::BTreeMap::new();
    if siblings.len() > 4096 {
        return Err("hub_too_many_files");
    }
    for entry in siblings {
        let Some(path) = entry["rfilename"]
            .as_str()
            .filter(|s| crate::domain::relative(s) && s.ends_with(".gguf"))
        else {
            continue;
        };
        let Some(digest) = entry["lfs"]["sha256"]
            .as_str()
            .filter(|s| crate::domain::hex_len(s, 64))
        else {
            continue;
        };
        let Some(size) = entry["size"]
            .as_u64()
            .filter(|s| *s > 0 && *s <= crate::domain::MAX_ARTIFACT_BYTES)
        else {
            continue;
        };
        if entry["lfs"]["size"].as_u64() != Some(size) {
            continue;
        }
        let shard = GgufShard {
            path: path.to_owned(),
            bytes: size,
            digest: digest.to_owned(),
        };
        if let Some((prefix, _, total)) = gguf_shard(path) {
            groups
                .entry((prefix.to_owned(), total))
                .or_default()
                .push(shard);
        } else if !path.contains("-of-") {
            files.push(GgufFile {
                path: shard.path.clone(),
                bytes: size,
                digest: shard.digest.clone(),
                shards: vec![shard],
            });
        }
    }
    for (_, mut shards) in groups {
        shards.sort_by(|a, b| a.path.cmp(&b.path));
        let paths: Vec<_> = shards.iter().map(|file| file.path.as_str()).collect();
        if !complete_gguf_paths(&paths) {
            continue;
        }
        let Some(bytes) = shards
            .iter()
            .try_fold(0u64, |sum, file| sum.checked_add(file.bytes))
        else {
            continue;
        };
        if bytes > crate::domain::MAX_ARTIFACT_BYTES {
            continue;
        }
        files.push(GgufFile {
            path: shards[0].path.clone(),
            digest: shards[0].digest.clone(),
            bytes,
            shards,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    if files.len() > 128 {
        return Err("hub_too_many_files");
    }
    Ok(GgufRepository {
        repo: repo.to_owned(),
        commit,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{Adapter, Format, Profile},
        engine::Catalog,
        orchestration::ApprovedPlan,
    };
    use std::os::unix::fs::PermissionsExt;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tokio_rustls::TlsAcceptor;

    #[test]
    fn hub_metadata_offers_only_complete_verified_gguf_sets() {
        let sha = "a".repeat(40);
        let digest = "b".repeat(64);
        let metadata = serde_json::json!({"sha":sha,"siblings":[
            {"rfilename":"model.gguf","size":10,"lfs":{"sha256":digest,"size":10}},
            {"rfilename":"../../escape.gguf","size":10,"lfs":{"sha256":digest,"size":10}},
            {"rfilename":"split-00001-of-00002.gguf","size":10,"lfs":{"sha256":digest,"size":10}},
            {"rfilename":"split-00002-of-00002.gguf","size":12,"lfs":{"sha256":digest,"size":12}},
            {"rfilename":"missing-00001-of-00002.gguf","size":10,"lfs":{"sha256":digest,"size":10}},
            {"rfilename":"wrong-00001-of-00002.gguf","size":10,"lfs":{"sha256":digest,"size":10}},
            {"rfilename":"wrong-00002-of-00002.gguf","size":11,"lfs":{"sha256":digest,"size":10}},
            {"rfilename":"wrong.gguf","size":11,"lfs":{"sha256":digest,"size":10}},
            {"rfilename":"model.safetensors","size":10,"lfs":{"sha256":digest,"size":10}}
        ]});
        let bytes = serde_json::to_vec(&metadata).unwrap();
        let result = parse_gguf_repository("owner/model", Some(&sha), &bytes).unwrap();
        assert_eq!(result.files.len(), 2);
        assert_eq!(result.files[0].path, "model.gguf");
        assert_eq!(result.files[0].digest, digest);
        assert_eq!(result.files[1].path, "split-00001-of-00002.gguf");
        assert_eq!(result.files[1].bytes, 22);
        assert_eq!(result.files[1].shards.len(), 2);
        assert_eq!(result.files[1].shards[1].path, "split-00002-of-00002.gguf");
        assert!(!complete_gguf_paths(&[
            "x-00002-of-00002.gguf",
            "x-00001-of-00002.gguf"
        ]));
        assert!(!complete_gguf_paths(&[
            "x-00001-of-00003.gguf",
            "x-00002-of-00003.gguf"
        ]));
        assert!(parse_gguf_repository("owner/model", Some(&"c".repeat(40)), &bytes).is_err());
    }

    fn plan() -> ApprovedPlan {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let mut model = catalog.models.remove(0);
        let mut runtime = catalog.runtimes.remove(0);
        model.format = Format::Gguf;
        model.files[0].path = "model.gguf".into();
        model.source = Source::HuggingFace {
            repo: "org/repo".into(),
            commit: "a".repeat(40),
            first: "model.gguf".into(),
        };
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
        ApprovedPlan {
            profile,
            model,
            runtime,
        }
    }

    fn acceptor() -> TlsAcceptor {
        let certificate = rustls_pemfile::certs(
            &mut &include_bytes!("../fixtures/kubernetes-tls/server.pem")[..],
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../fixtures/kubernetes-tls/server-key.der").to_vec(),
        )
        .into();
        TlsAcceptor::from(Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(certificate, key)
                .unwrap(),
        ))
    }

    /// Explicit opt-in only: downloads one small public pinned file. It does
    /// not fetch weights and must run in a disposable network/test container.
    #[tokio::test]
    #[ignore = "requires explicit network access and a trusted CA bundle"]
    async fn live_public_hub_import_verifies_pinned_file() {
        live_public_hub_file(
            "config.json",
            861,
            "8eb740e8bbe4cff95ea7b4588d17a2432deb16e8075bc5828ff7ba9be94d982a",
        )
        .await;
    }

    /// Explicit opt-in only: downloads approximately 257 MiB of public weights.
    #[tokio::test]
    #[ignore = "downloads public model weights and requires network access"]
    async fn live_public_hub_import_verifies_pinned_weights() {
        live_public_hub_file(
            "model.safetensors",
            269_060_552,
            "5af571cbf074e6d21a03528d2330792e532ca608f24ac70a143f6b369968ab8c",
        )
        .await;
    }

    async fn live_public_hub_file(name: &str, size: u64, digest: &str) {
        use std::io::Read;
        let root =
            std::env::temp_dir().join(format!("strix-live-hub-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut approved = plan();
        approved.model.source = Source::HuggingFace {
            repo: "HuggingFaceTB/SmolLM2-135M-Instruct".into(),
            commit: "12fd25f77366fa6b3b4b768ec3050bf629380bac".into(),
            first: name.into(),
        };
        approved.model.files[0].path = name.into();
        approved.model.files[0].bytes = size;
        approved.model.files[0].digest = digest.into();
        // This test exercises the downloader and atomic publication, not a runtime.
        approved.runtime.adapter = Adapter::MockV1;
        let policy = ApprovalPolicy::new(vec![approved.clone()]).unwrap();
        let ca = std::fs::read(std::env::var_os("STRIX_TEST_HUB_CA").unwrap()).unwrap();
        let client = HubClient::new(&ca).unwrap();
        client
            .import(
                &policy,
                &approved.model,
                &root,
                nix::unistd::geteuid().as_raw(),
                Box::pin(std::future::pending()),
            )
            .await
            .unwrap();
        let published = root
            .join("models")
            .join(&approved.model.reference.id)
            .join(&approved.model.reference.revision)
            .join(name);
        let mut input = std::fs::File::open(published).unwrap();
        assert_eq!(input.metadata().unwrap().len(), size);
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 1024 * 1024];
        loop {
            let n = input.read(&mut buffer).unwrap();
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        assert_eq!(hex::encode(hash.finalize()), digest);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_redirects_outside_the_fixed_https_hosts() {
        let client = HubClient::new(include_bytes!("../fixtures/kubernetes-tls/ca.pem")).unwrap();
        let origin: Uri = "https://huggingface.co/org/repo/resolve/abc/file"
            .parse()
            .unwrap();
        assert!(client.allowed(&origin));
        assert!(client.redirect(&origin, "/same-host").is_ok());
        assert!(
            client
                .redirect(&origin, "https://cdn-lfs.hf.co/path?signature=example")
                .is_ok()
        );
        for location in [
            "http://huggingface.co/file",
            "https://huggingface.co.evil/file",
            "https://huggingface.co:444/file",
            "https://user@huggingface.co/file",
            "//evil.example/file",
            "https://127.0.0.1/file",
            "https://huggingface.co/file#fragment",
        ] {
            assert!(client.redirect(&origin, location).is_err(), "{location}");
        }
    }

    #[tokio::test]
    async fn downloads_all_shards_and_publishes_verified_revision() {
        let root = std::env::temp_dir().join(format!("strix-hub-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = acceptor();
        let server = tokio::spawn(async move {
            let first = format!(
                "/org/repo/resolve/{}/model-00001-of-00002.gguf",
                "a".repeat(40)
            );
            let second = format!(
                "/org/repo/resolve/{}/model-00002-of-00002.gguf",
                "a".repeat(40)
            );
            let weights = &include_bytes!("../fixtures/model.bin")[..];
            let (prefix, suffix) = weights.split_at(19);
            let range = format!(
                "Content-Range: bytes 19-{}/{}\r\n",
                weights.len() - 1,
                weights.len()
            );
            for (expected, request_range, status, extra, length, body) in [
                (
                    first.as_str(),
                    None,
                    "302 Found",
                    "Location: /blob\r\n",
                    0,
                    &b""[..],
                ),
                ("/blob", None, "200 OK", "", weights.len(), prefix),
                (
                    first.as_str(),
                    Some("range: bytes=19-"),
                    "302 Found",
                    "Location: /resumed\r\n",
                    0,
                    &b""[..],
                ),
                (
                    "/resumed",
                    Some("range: bytes=19-"),
                    "206 Partial Content",
                    &range,
                    suffix.len(),
                    suffix,
                ),
                (second.as_str(), None, "200 OK", "", weights.len(), weights),
                (first.as_str(), None, "200 OK", "", weights.len(), weights),
                (
                    second.as_str(),
                    None,
                    "200 OK",
                    "",
                    weights.len(),
                    &[b'x'; include_bytes!("../fixtures/model.bin").len()][..],
                ),
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.starts_with(&format!("GET {expected} HTTP/1.1\r\n")));
                let header = header.to_ascii_lowercase();
                assert_eq!(
                    header.lines().find(|line| line.starts_with("range:")),
                    request_range
                );
                assert!(!header.contains("authorization:"));
                stream.write_all(format!("HTTP/1.1 {status}\r\n{extra}Content-Length: {length}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                stream.write_all(body).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let mut plan = plan();
        plan.model.files[0].path = "model-00001-of-00002.gguf".into();
        let mut shard = plan.model.files[0].clone();
        shard.path = "model-00002-of-00002.gguf".into();
        plan.model.files.push(shard);
        if let Source::HuggingFace { first, .. } = &mut plan.model.source {
            *first = plan.model.files[0].path.clone();
        }
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut client =
            HubClient::new(include_bytes!("../fixtures/kubernetes-tls/ca.pem")).unwrap();
        client.fixture_port = Some(port);
        client
            .import(
                &policy,
                &plan.model,
                &root,
                nix::unistd::geteuid().as_raw(),
                Box::pin(std::future::pending()),
            )
            .await
            .unwrap();
        let target = root
            .join("models")
            .join(&plan.model.reference.id)
            .join(&plan.model.reference.revision);
        crate::artifacts::verify_approved_files(
            &policy,
            &plan.model,
            &target,
            nix::unistd::geteuid().as_raw(),
        )
        .unwrap();
        assert!(target.join("model-00001-of-00002.gguf").is_file());
        assert!(target.join("model-00002-of-00002.gguf").is_file());
        assert_eq!(
            client
                .import(
                    &policy,
                    &plan.model,
                    &root,
                    nix::unistd::geteuid().as_raw(),
                    Box::pin(std::future::pending())
                )
                .await,
            Err("artifact_digest_or_metadata_mismatch")
        );
        crate::artifacts::verify_approved_files(
            &policy,
            &plan.model,
            &target,
            nix::unistd::geteuid().as_raw(),
        )
        .unwrap();
        server.await.unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn cancellation_removes_unpublished_download() {
        let root =
            std::env::temp_dir().join(format!("strix-hub-cancel-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = acceptor();
        let (started, wait_started) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(socket).await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                header.push(stream.read_u8().await.unwrap());
            }
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\nx",
                        include_bytes!("../fixtures/model.bin").len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let plan = plan();
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let mut client =
            HubClient::new(include_bytes!("../fixtures/kubernetes-tls/ca.pem")).unwrap();
        client.fixture_port = Some(port);
        let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
        let operation = Arc::new(tokio::sync::Mutex::new(()));
        let guard = operation.clone().lock_owned().await;
        let import = client.import_with_guard(
            &policy,
            &plan.model,
            &root,
            nix::unistd::geteuid().as_raw(),
            Box::pin(async {
                let _ = cancelled.await;
            }),
            Some(guard),
        );
        tokio::pin!(import);
        tokio::select! { _ = wait_started => {}, result = &mut import => panic!("import ended early: {result:?}") }
        assert!(operation.try_lock().is_err());
        cancel.send(()).unwrap();
        assert_eq!(import.await, Err("host_import_cancelled"));
        assert!(operation.try_lock().is_ok());
        let parent = root.join("models").join(&plan.model.reference.id);
        assert_eq!(std::fs::read_dir(parent).unwrap().count(), 0);
        server.abort();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
