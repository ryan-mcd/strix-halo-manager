use crate::{
    domain::{Model, Profile, Runtime},
    telemetry::{BenchmarkReading, Sample},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
};

pub const LIMIT: usize = 65_536;
pub const IMPORT_PRELUDE: &[u8] = b"STRIX-IMPORT/1\n";
pub const CANCEL_IMPORT: u8 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub protocol: u8,
    pub token: String,
    pub command: Command,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Observe,
    Import {
        model: Box<Model>,
        #[serde(default)]
        cancellable: bool,
    },
    Preflight {
        profile: Profile,
        model: Box<Model>,
        runtime: Box<Runtime>,
    },
    Load {
        profile: Profile,
        model: Box<Model>,
        runtime: Box<Runtime>,
    },
    Unload {
        profile: String,
    },
    Benchmark {
        profile: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub error: Option<String>,
    pub sample: Option<Sample>,
    pub benchmark: Option<BenchmarkReading>,
}

impl Response {
    pub fn ok() -> Self {
        Self {
            error: None,
            sample: None,
            benchmark: None,
        }
    }
    pub fn error(code: &str) -> Self {
        Self {
            error: Some(code.into()),
            sample: None,
            benchmark: None,
        }
    }
}

pub async fn receive<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    let size = stream.read_u32().await? as usize;
    if size == 0 || size > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid frame length",
        ));
    }
    let mut buffer = vec![0; size];
    stream.read_exact(&mut buffer).await?;
    serde_json::from_slice(&buffer).map_err(io::Error::other)
}

pub async fn send<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}

pub struct Client {
    pub socket: PathBuf,
    pub secret: String,
}

impl Client {
    async fn connect(&self, command: Command) -> io::Result<UnixStream> {
        let mut connection = UnixStream::connect(&self.socket).await?;
        send(
            &mut connection,
            &Request {
                protocol: 1,
                token: self.secret.clone(),
                command,
            },
        )
        .await?;
        Ok(connection)
    }

    pub async fn call(
        &self,
        command: Command,
        timeout: Duration,
    ) -> Result<Response, &'static str> {
        let result = tokio::time::timeout(timeout, async {
            let mut connection = self.connect(command).await?;
            receive(&mut connection).await
        })
        .await;
        match result {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err("host_unavailable"),
            Err(_) => Err("host_deadline"),
        }
    }

    pub async fn import(
        &self,
        model: Model,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Response, &'static str> {
        let result = tokio::time::timeout(Duration::from_secs(7220), async {
            let mut connection = self
                .connect(Command::Import {
                    model: Box::new(model),
                    cancellable: true,
                })
                .await?;
            let (mut reader, mut writer) = connection.split();
            let mut reply = std::pin::pin!(receive(&mut reader));
            tokio::select! {
                biased;
                received = &mut reply => received,
                () = cancelled => {
                    let _ = writer.write_u8(CANCEL_IMPORT).await;
                    reply.await
                }
            }
        })
        .await;
        match result {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err("host_unavailable"),
            Err(_) => Err("host_deadline"),
        }
    }
}

pub fn secret(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut secret = String::new();
    std::fs::File::open(path)?
        .take(128)
        .read_to_string(&mut secret)?;
    if !crate::domain::hex_len(secret.trim(), 64) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a 32-byte hex credential",
        ));
    }
    Ok(secret.trim().into())
}
