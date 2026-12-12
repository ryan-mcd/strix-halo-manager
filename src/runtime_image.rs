//! Resolve public runtime image tags to immutable registry manifest digests.
use crate::domain::{self, Adapter};
use axum::body::{Body, to_bytes};
use hyper::{Request, StatusCode, header};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{sync::LazyLock, time::Duration};

const PROJECT: &str = match option_env!("STRIX_IMAGE_REPOSITORY") {
    Some(repository) => repository,
    None => "ghcr.io/ryan-mcd/strix-halo-manager",
};
const MEDIA_TYPES: &[&str] = &[
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];
const LOOKUP_FAILED: &str = "provider_image_lookup_failed";
const INVALID_IMAGE: &str = "invalid_provider_image";
type RegistryClient = Client<HttpsConnector<HttpConnector>, Body>;

pub fn default_image(adapter: Adapter) -> Option<String> {
    let suffix = match adapter {
        Adapter::AiBoxGgufV1 => ":llama-cpp-test",
        Adapter::VllmRocmV1 => "-vllm:test",
        Adapter::StrataQwen4HipV1 | Adapter::StrataFlashNextHipV1 | Adapter::StrataInklingHipV1 => {
            "-strata:test"
        }
        _ => return None,
    };
    Some(format!("{PROJECT}{suffix}"))
}

pub(crate) fn project_image(runtime: &domain::Runtime) -> bool {
    let Some(default) = default_image(runtime.adapter) else {
        return false;
    };
    runtime.target == "gfx1151"
        && domain::image(&runtime.image)
        && runtime.image.split_once('@').map(|(repo, _)| repo)
            == default.rsplit_once(':').map(|(repo, _)| repo)
}

static CLIENT: LazyLock<Result<RegistryClient, &'static str>> = LazyLock::new(|| {
    let mut roots = rustls::RootCertStore::empty();
    let pem = std::fs::read("/etc/ssl/certs/ca-certificates.crt").map_err(|_| LOOKUP_FAILED)?;
    let mut reader = pem.as_slice();
    let certs = rustls_pemfile::certs(&mut reader).filter_map(Result::ok);
    if roots.add_parsable_certificates(certs).0 == 0 {
        return Err(LOOKUP_FAILED);
    }
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_secs(5)));
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_only()
        .enable_http1()
        .wrap_connector(http);
    Ok(Client::builder(TokioExecutor::new()).build(connector))
});

struct TaggedImage<'a> {
    repository: &'a str,
    tag: &'a str,
    registry: &'static str,
    token_endpoint: &'static str,
    service: &'static str,
    name: &'a str,
}

impl<'a> TaggedImage<'a> {
    fn parse(value: &'a str) -> Result<Self, &'static str> {
        let (name, tag) = value.rsplit_once(':').ok_or(INVALID_IMAGE)?;
        let (host, repository) = name.split_once('/').ok_or(INVALID_IMAGE)?;
        if name.len() > 256
            || !domain::relative(repository)
            || !repository.bytes().all(|byte| !byte.is_ascii_uppercase())
            || tag.len() > 128
            || !tag
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
            || !tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(INVALID_IMAGE);
        }
        let (registry, token_endpoint, service) = match host {
            "ghcr.io" => ("ghcr.io", "https://ghcr.io/token", "ghcr.io"),
            "docker.io" => (
                "registry-1.docker.io",
                "https://auth.docker.io/token",
                "registry.docker.io",
            ),
            _ if host.contains('.') => return Err("provider_image_registry_unsupported"),
            _ => return Err(INVALID_IMAGE),
        };
        // Require a namespace, including `library` for Docker official images.
        if !repository.contains('/')
            || repository.split('/').any(|part| {
                !part.starts_with(|c: char| c.is_ascii_alphanumeric())
                    || !part.ends_with(|c: char| c.is_ascii_alphanumeric())
            })
        {
            return Err(INVALID_IMAGE);
        }
        Ok(Self {
            repository,
            tag,
            registry,
            token_endpoint,
            service,
            name,
        })
    }

    async fn manifest(&self) -> Result<String, &'static str> {
        let client = CLIENT.as_ref().map_err(|error| *error)?;
        let uri = format!(
            "https://{}/v2/{}/manifests/{}",
            self.registry, self.repository, self.tag
        );
        let request = || Request::get(&uri).header(header::ACCEPT, MEDIA_TYPES.join(", "));
        let response = client
            .request(request().body(Body::empty()).map_err(|_| LOOKUP_FAILED)?)
            .await
            .map_err(|_| LOOKUP_FAILED)?;
        let response = if response.status() == StatusCode::UNAUTHORIZED {
            let uri = format!(
                "{}?service={}&scope=repository:{}:pull",
                self.token_endpoint, self.service, self.repository
            );
            let response = client
                .get(uri.parse().map_err(|_| LOOKUP_FAILED)?)
                .await
                .map_err(|_| LOOKUP_FAILED)?;
            if response.status() != StatusCode::OK {
                return Err(LOOKUP_FAILED);
            }
            #[derive(Deserialize)]
            struct Token {
                token: String,
            }
            let bytes = to_bytes(Body::new(response.into_body()), 32 * 1024)
                .await
                .map_err(|_| LOOKUP_FAILED)?;
            let token: Token = serde_json::from_slice(&bytes).map_err(|_| LOOKUP_FAILED)?;
            let request = request()
                .header(header::AUTHORIZATION, format!("Bearer {}", token.token))
                .body(Body::empty())
                .map_err(|_| LOOKUP_FAILED)?;
            client.request(request).await.map_err(|_| LOOKUP_FAILED)?
        } else {
            response
        };
        if response.status() != StatusCode::OK
            || response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_none_or(|value| {
                    !MEDIA_TYPES.contains(&value.split(';').next().unwrap_or_default().trim())
                })
        {
            return Err(LOOKUP_FAILED);
        }
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(Body::new(body), 4 * 1024 * 1024)
            .await
            .map_err(|_| LOOKUP_FAILED)?;
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
        if parts
            .headers
            .get("docker-content-digest")
            .is_some_and(|value| value != digest.as_str())
        {
            return Err(LOOKUP_FAILED);
        }
        Ok(format!("{}@{digest}", self.name))
    }
}

pub async fn resolve(value: &str) -> Result<String, &'static str> {
    if domain::image(value) {
        return Ok(value.to_owned());
    }
    if value.contains('@') {
        return Err(INVALID_IMAGE);
    }
    let image = TaggedImage::parse(value)?;
    tokio::time::timeout(Duration::from_secs(15), image.manifest())
        .await
        .map_err(|_| LOOKUP_FAILED)?
}
