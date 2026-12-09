use crate::controller::optional_path;
use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderValue, Uri, header, uri::Authority},
    response::Response,
    serve::Listener,
};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioTimer},
};
use std::{
    fs::File,
    io::{self, BufReader, Read},
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};
use strix_manager::{host, store::Result};
use tokio::{net::TcpListener, task::JoinSet, time::timeout};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tower_service::Service;

pub(crate) enum ControllerLink {
    Local(Router),
    Remote(Box<ControllerClient>),
}

impl ControllerLink {
    pub(crate) async fn send(&self, request: Request) -> Result<Response> {
        match self {
            Self::Local(router) => Ok(router.clone().call(request).await?),
            Self::Remote(client) => client.send(request).await,
        }
    }
}

pub(crate) struct ControllerClient {
    authority: Authority,
    authorization: HeaderValue,
    client: Client<HttpsConnector<HttpConnector>, Body>,
}

impl ControllerClient {
    pub(crate) fn from_env(credential: String) -> Result<Self> {
        let origin = std::env::var("STRIX_CONTROLLER_URL")?;
        let uri: Uri = origin.parse()?;
        let authority = uri
            .authority()
            .filter(|authority| !authority.as_str().contains('@') && !authority.host().is_empty())
            .filter(|_| {
                uri.scheme_str() == Some("https")
                    && uri.path_and_query().is_none_or(|path| path.as_str() == "/")
            })
            .ok_or("STRIX_CONTROLLER_URL must be an HTTPS origin")?
            .clone();
        let ca_path =
            optional_path("STRIX_CONTROLLER_CA_FILE").ok_or("STRIX_CONTROLLER_CA_FILE missing")?;
        let mut roots = rustls::RootCertStore::empty();
        for cert in certificates(&ca_path)? {
            roots.add(cert)?;
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {credential}"))?;
        authorization.set_sensitive(true);
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(Duration::from_secs(3)));
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_only()
            .enable_http1()
            .wrap_connector(http);
        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_max_idle_per_host(4)
            .build(connector);
        Ok(Self {
            authority,
            authorization,
            client,
        })
    }

    async fn send(&self, mut request: Request) -> Result<Response> {
        *request.uri_mut() = Uri::builder()
            .scheme("https")
            .authority(self.authority.clone())
            .path_and_query(request.uri().path())
            .build()?;
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, self.authorization.clone());
        let response = timeout(Duration::from_secs(70), self.client.request(request)).await??;
        Ok(response.map(Body::new))
    }
}

pub(crate) fn credential() -> Result<String> {
    Ok(host::secret(
        &optional_path("STRIX_CONTROLLER_TOKEN_FILE")
            .ok_or("STRIX_CONTROLLER_TOKEN_FILE missing")?,
    )?)
}

fn bounded_pem(path: &Path) -> Result<Vec<u8>> {
    const LIMIT: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > LIMIT {
        return Err("invalid controller TLS file size".into());
    }
    Ok(bytes)
}

fn certificates(path: &Path) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let pem = bounded_pem(path)?;
    let certs = rustls_pemfile::certs(&mut pem.as_slice()).collect::<io::Result<Vec<_>>>()?;
    if certs.is_empty() || certs.len() > 64 {
        return Err("invalid controller TLS certificate count".into());
    }
    Ok(certs)
}

pub(crate) fn server_tls() -> Result<Option<TlsAcceptor>> {
    let (cert, key) = match (
        optional_path("STRIX_CONTROLLER_TLS_CERT"),
        optional_path("STRIX_CONTROLLER_TLS_KEY"),
    ) {
        (Some(cert), Some(key)) => (cert, key),
        (None, None) => return Ok(None),
        _ => return Err("set both STRIX_CONTROLLER_TLS_CERT and STRIX_CONTROLLER_TLS_KEY".into()),
    };
    let pem = bounded_pem(&key)?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(pem.as_slice()))?
        .ok_or("missing controller TLS private key")?;
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates(&cert)?, key)?;
    Ok(Some(TlsAcceptor::from(Arc::new(config))))
}

type Connection = (TlsStream<tokio::net::TcpStream>, SocketAddr);

pub(crate) struct TlsListener {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    handshakes: JoinSet<Option<Connection>>,
}

impl TlsListener {
    pub(crate) fn new(listener: TcpListener, acceptor: TlsAcceptor) -> Self {
        Self {
            listener,
            acceptor,
            handshakes: JoinSet::new(),
        }
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<tokio::net::TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> Connection {
        loop {
            tokio::select! {
                biased;
                completed = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                    if let Some(Ok(Some(connection))) = completed {
                        return connection;
                    }
                }
                (socket, address) = Listener::accept(&mut self.listener), if self.handshakes.len() < 32 => {
                    let acceptor = self.acceptor.clone();
                    self.handshakes.spawn(async move {
                        let stream = timeout(Duration::from_secs(5), acceptor.accept(socket)).await.ok()?.ok()?;
                        Some((stream, address))
                    });
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}
