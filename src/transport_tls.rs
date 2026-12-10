use crate::store::Result;
use rustls::{
    crypto::CryptoProvider,
    pki_types::CertificateDer,
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio_rustls::TlsAcceptor;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum InternalTransport {
    Tls,
    Mesh,
}

impl InternalTransport {
    pub fn from_env(name: &str) -> Result<Self> {
        match std::env::var(name) {
            Err(std::env::VarError::NotPresent) => Ok(Self::Tls),
            Ok(mode) if mode == "tls" => Ok(Self::Tls),
            Ok(mode) if mode == "mesh" => Ok(Self::Mesh),
            _ => Err(format!("{name} must be tls or mesh").into()),
        }
    }
}

fn read_pem(path: &Path) -> Result<Vec<u8>> {
    const LIMIT: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > LIMIT {
        return Err("invalid TLS file size".into());
    }
    Ok(bytes)
}

pub fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let pem = read_pem(path)?;
    let certs = rustls_pemfile::certs(&mut pem.as_slice()).collect::<io::Result<Vec<_>>>()?;
    if certs.is_empty() || certs.len() > 64 {
        return Err("invalid TLS certificate count".into());
    }
    Ok(certs)
}

fn key_pair(cert: &Path, key: &Path, provider: &CryptoProvider) -> Result<CertifiedKey> {
    let key = rustls_pemfile::private_key(&mut read_pem(key)?.as_slice())?
        .ok_or("missing TLS private key")?;
    let pair = CertifiedKey::from_der(certificates(cert)?, key, provider)?;
    pair.keys_match()?;
    Ok(pair)
}

#[derive(Debug)]
struct ServerCertificate(RwLock<Arc<CertifiedKey>>);

impl ResolvesServerCert for ServerCertificate {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.0.read().ok().map(|key| key.clone())
    }
}

pub fn server_acceptor(cert: PathBuf, key: PathBuf) -> Result<TlsAcceptor> {
    let builder = rustls::ServerConfig::builder();
    let provider = builder.crypto_provider().clone();
    let resolver = Arc::new(ServerCertificate(RwLock::new(Arc::new(key_pair(
        &cert, &key, &provider,
    )?))));
    let current = Arc::downgrade(&resolver);
    tokio::spawn(async move {
        let mut failed = false;
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let Some(current) = current.upgrade() else {
                break;
            };
            // A projected Secret can change between the two reads. Publish only a matching pair.
            match key_pair(&cert, &key, &provider) {
                Ok(pair) => {
                    if let Ok(mut previous) = current.0.write()
                        && previous.cert != pair.cert
                    {
                        *previous = Arc::new(pair);
                    }
                    failed = false;
                }
                Err(error) if !failed => {
                    eprintln!("TLS certificate reload deferred: {error}");
                    failed = true;
                }
                Err(_) => {}
            }
        }
    });
    let config = builder.with_no_client_auth().with_cert_resolver(resolver);
    Ok(TlsAcceptor::from(Arc::new(config)))
}
