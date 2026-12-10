use crate::controller::optional_path;
use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{
        HeaderValue, Uri, header,
        uri::{Authority, Scheme},
    },
    response::Response,
    serve::Listener,
};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioTimer},
};
use std::{io, net::SocketAddr, time::Duration};
use strix_manager::{
    host,
    store::Result,
    transport_tls::{self, InternalTransport},
};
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
    scheme: Scheme,
    authority: Authority,
    authorization: HeaderValue,
    client: Client<HttpsConnector<HttpConnector>, Body>,
}

impl ControllerClient {
    pub(crate) fn from_env(credential: String) -> Result<Self> {
        let origin = std::env::var("STRIX_CONTROLLER_URL")?;
        let uri: Uri = origin.parse()?;
        let transport = InternalTransport::from_env("STRIX_CONTROLLER_TRANSPORT")?;
        let scheme = match transport {
            InternalTransport::Tls => Scheme::HTTPS,
            InternalTransport::Mesh => Scheme::HTTP,
        };
        let authority = uri
            .authority()
            .filter(|authority| !authority.as_str().contains('@') && !authority.host().is_empty())
            .filter(|_| {
                uri.scheme() == Some(&scheme)
                    && uri.path_and_query().is_none_or(|path| path.as_str() == "/")
            })
            .ok_or_else(|| format!("STRIX_CONTROLLER_URL must be a {scheme} origin"))?
            .clone();
        let mut roots = rustls::RootCertStore::empty();
        let ca_path = optional_path("STRIX_CONTROLLER_CA_FILE");
        if transport == InternalTransport::Tls {
            for cert in
                transport_tls::certificates(&ca_path.ok_or("STRIX_CONTROLLER_CA_FILE missing")?)?
            {
                roots.add(cert)?;
            }
        } else if ca_path.is_some() {
            return Err("STRIX_CONTROLLER_CA_FILE is incompatible with mesh transport".into());
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {credential}"))?;
        authorization.set_sensitive(true);
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(Duration::from_secs(3)));
        let builder = HttpsConnectorBuilder::new().with_tls_config(tls);
        let connector = match transport {
            InternalTransport::Tls => builder.https_only().enable_http1().wrap_connector(http),
            InternalTransport::Mesh => builder.https_or_http().enable_http1().wrap_connector(http),
        };
        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_max_idle_per_host(4)
            .build(connector);
        Ok(Self {
            scheme,
            authority,
            authorization,
            client,
        })
    }

    async fn send(&self, mut request: Request) -> Result<Response> {
        *request.uri_mut() = Uri::builder()
            .scheme(self.scheme.clone())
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

pub(crate) fn server_tls() -> Result<Option<TlsAcceptor>> {
    let (cert, key) = match (
        optional_path("STRIX_CONTROLLER_TLS_CERT"),
        optional_path("STRIX_CONTROLLER_TLS_KEY"),
    ) {
        (Some(cert), Some(key)) => (cert, key),
        (None, None) => return Ok(None),
        _ => return Err("set both STRIX_CONTROLLER_TLS_CERT and STRIX_CONTROLLER_TLS_KEY".into()),
    };
    Ok(Some(transport_tls::server_acceptor(cert, key)?))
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
