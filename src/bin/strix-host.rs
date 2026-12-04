#![forbid(unsafe_code)]

use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use strix_manager::{
    domain::{self, Adapter, Model, Profile, Runtime, Source},
    host::{self, Command, Request, Response},
    now,
    telemetry::{RequestCounts, RuntimeTimings, Sample, Timing},
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, Semaphore},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    serving_account: String,
    console_uid: u32,
    render_device: String,
    reserve_gib: u64,
    approved: Vec<Approved>,
    power_device: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approved {
    profile: Profile,
    model: Model,
    runtime: Runtime,
    model_directory: String,
}

impl Config {
    fn valid(&self) -> bool {
        domain::id(&self.serving_account)
            && self.serving_account != "root"
            && self.console_uid != 0
            && self
                .render_device
                .strip_prefix("/dev/dri/renderD")
                .is_some_and(|suffix| {
                    !suffix.is_empty()
                        && suffix.len() <= 6
                        && suffix.bytes().all(|byte| byte.is_ascii_digit())
                })
            && (4..=32).contains(&self.reserve_gib)
            && self.approved.len() <= 64
            && self.approved.iter().all(|entry| {
                entry.valid_adapter()
                    && Path::new(&entry.model_directory).is_absolute()
                    && domain::relative(&entry.model_directory[1..])
                    && entry.wire_config(self).is_some()
                    && domain::preview(&entry.model, &entry.runtime, &entry.profile, true).is_ok()
                    && self
                        .approved
                        .iter()
                        .filter(|other| {
                            other.profile.id == entry.profile.id
                                || other.wire_config(self) == entry.wire_config(self)
                        })
                        .count()
                        == 1
                    && self.approved.iter().all(|other| {
                        other.model.reference != entry.model.reference
                            || (other.model == entry.model
                                && other.model_directory == entry.model_directory)
                    })
            })
            && self.power_device.as_deref().is_none_or(pci_address)
    }
}

impl Approved {
    fn valid_adapter(&self) -> bool {
        let adapter = self.runtime.adapter;
        if adapter.host_format() != Some(self.model.format) {
            return false;
        }
        let values = &self.profile.settings;
        let in_range = |key, low, high| values.get(key).is_some_and(|v| (low..=high).contains(v));
        if !in_range("context", 512, 131_072) || !in_range("memory_gib", 4, 124) {
            return false;
        }
        match adapter {
            Adapter::AiBoxGgufV1 => values.len() == 2,
            Adapter::VllmRocmV1 => {
                self.runtime.target == "gfx1151"
                    && values.len() == 4
                    && in_range("parallel", 1, 16)
                    && in_range("gpu_memory_percent", 5, 95)
            }
            Adapter::StrataHipV1 => {
                self.runtime.target == "gfx1151"
                    && values.len() == 3
                    && in_range("parallel", 1, 8)
                    && self.model.source == Source::Offline
            }
            _ => false,
        }
    }

    fn wire_config(&self, config: &Config) -> Option<Value> {
        let first = match &self.model.source {
            Source::HuggingFace { first, .. } => first,
            Source::Offline => {
                &self
                    .model
                    .files
                    .iter()
                    .find(|file| file.role == domain::FileRole::Weights)?
                    .path
            }
        };
        let files: serde_json::Map<String, Value> = self
            .model
            .files
            .iter()
            .map(|file| (file.path.clone(), json!(file.digest)))
            .collect();
        let mut wire = json!({
            "image": self.runtime.image, "model_dir": self.model_directory, "model_file": first, "model_files": files,
            "render_device": config.render_device, "port": 8080, "context": self.profile.settings.get("context")?,
            "memory_gib": self.profile.settings.get("memory_gib")?, "reserve_gib": config.reserve_gib, "model_alias": self.profile.alias
        });
        if self.runtime.adapter != Adapter::AiBoxGgufV1 {
            wire["adapter"] = json!(self.runtime.adapter);
            wire["model_roles"] = json!(
                self.model
                    .files
                    .iter()
                    .map(|f| (&f.path, &f.role))
                    .collect::<std::collections::BTreeMap<_, _>>()
            );
            wire["parallel"] = json!(self.profile.settings.get("parallel")?);
            if self.runtime.adapter == Adapter::VllmRocmV1 {
                wire["gpu_memory_percent"] =
                    json!(self.profile.settings.get("gpu_memory_percent")?);
            }
        } else {
            for (role, setting) in [
                (domain::FileRole::Draft, "draft_file"),
                (domain::FileRole::Vision, "vision_file"),
            ] {
                if let Some(file) = self.model.files.iter().find(|file| file.role == role) {
                    wire[setting] = json!(file.path);
                }
            }
        }
        if self.runtime.adapter != Adapter::AiBoxGgufV1
            || wire.get("draft_file").is_some()
            || wire.get("vision_file").is_some()
        {
            wire["model_sizes"] = json!(
                self.model
                    .files
                    .iter()
                    .map(|f| (&f.path, f.bytes))
                    .collect::<std::collections::BTreeMap<_, _>>()
            );
        }
        Some(wire)
    }
}

struct Broker {
    config: Config,
    secret: String,
    ssh_config: String,
    mutation: Mutex<()>,
}

impl Broker {
    async fn invoke(&self, operation: &str, args: Value, seconds: u64) -> Option<Value> {
        self.invoke_rpc(operation, args, seconds, None).await
    }

    async fn invoke_rpc(
        &self,
        operation: &str,
        args: Value,
        seconds: u64,
        cancel_stream: Option<&mut UnixStream>,
    ) -> Option<Value> {
        let timeout = Duration::from_secs(seconds);
        tokio::time::timeout(timeout, async {
            let mut process = tokio::process::Command::new("/usr/bin/ssh")
                .args([
                    "-T",
                    "-F",
                    &self.ssh_config,
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "ConnectTimeout=5",
                    "-o",
                    "HostName=localhost",
                    "-o",
                    "Port=22",
                    "-o",
                    "StrictHostKeyChecking=yes",
                    "-o",
                    "ClearAllForwardings=yes",
                    "-o",
                    "ForwardAgent=no",
                    "-o",
                    "PermitLocalCommand=no",
                    "-o",
                    "ProxyCommand=none",
                    "-o",
                    "ProxyJump=none",
                    &format!("{}@localhost", self.config.serving_account),
                    "/usr/lib/ai-toolbox-cockpit/bin/python",
                    "-I",
                    "/usr/share/ai-box/service.py",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .ok()?;
            let mut stdin = process.stdin.take()?;
            let mut stdout = process.stdout.take()?;
            if cancel_stream.is_some() {
                stdin.write_all(host::IMPORT_PRELUDE).await.ok()?;
            }
            stdin
                .write_all(
                    &serde_json::to_vec(&json!({"operation": operation, "args": args})).ok()?,
                )
                .await
                .ok()?;
            let mut stdin = Some(stdin);
            if cancel_stream.is_some() {
                stdin.as_mut()?.write_u8(b'\n').await.ok()?;
                let ack = tokio::time::timeout(Duration::from_secs(10), stdout.read_u8())
                    .await
                    .ok()?
                    .ok()?;
                if ack != 1 {
                    return None;
                }
            } else {
                drop(stdin.take());
            }
            let mut payload = Vec::new();
            {
                let mut stdout = stdout.take((host::LIMIT + 1) as u64);
                let mut output = std::pin::pin!(stdout.read_to_end(&mut payload));
                if let Some(stream) = cancel_stream {
                    tokio::select! {
                        result = &mut output => { result.ok()?; },
                        control = stream.read_u8() => {
                            if matches!(control, Ok(host::CANCEL_IMPORT)) {
                                let _ = stdin.as_mut()?.write_u8(host::CANCEL_IMPORT).await;
                            }
                            // Losing the console connection is not a cancellation request.
                            output.await.ok()?;
                        }
                    }
                } else {
                    output.await.ok()?;
                }
            }
            drop(stdin);
            if payload.len() > host::LIMIT || !process.wait().await.ok()?.success() {
                return None;
            }
            let data: Value = serde_json::from_slice(&payload).ok()?;
            data.get("ok")?.as_bool()?.then(|| data["result"].clone())
        })
        .await
        .ok()
        .flatten()
    }

    async fn observe(&self) -> Sample {
        let mut sample = Sample {
            timestamp: now(),
            backend_status: "unavailable".into(),
            host_available_bytes: mem_available(),
            host_memory_pressure_percent: memory_pressure(),
            ..Sample::default()
        };
        if let Some(pci) = &self.config.power_device {
            read_amd_sensors(pci, &mut sample);
        }
        let Some(value) = self.invoke("console_observe", json!({}), 5).await else {
            return sample;
        };
        sample.observed = true;
        sample.gateway_available = value.get("gateway_available").and_then(Value::as_bool);
        sample.backend_status = match value["state"].as_str() {
            Some("ready") => "external_or_unapproved",
            Some("inactive") => "inactive",
            Some("failed") => "failed",
            Some("loading") => "loading",
            Some("identity_mismatch") => "external_or_unapproved",
            _ => "unavailable",
        }
        .into();
        if value["state"] == "ready" {
            for entry in &self.config.approved {
                if entry.wire_config(&self.config).as_ref() == value.get("config") {
                    sample.active_profile = Some(entry.profile.id.clone());
                    sample.backend_status = "ready".into();
                    break;
                }
            }
        }
        sample.uptime_seconds = value.get("uptime_seconds").and_then(Value::as_u64);
        sample.active_requests = value.get("active_requests").and_then(Value::as_u64);
        sample.queued_requests = value.get("queued_requests").and_then(Value::as_u64);
        sample.runtime_epoch = value.get("runtime_epoch").and_then(Value::as_u64);
        sample.prompt_counter = value.get("prompt_counter").and_then(Value::as_u64);
        sample.decode_counter = value.get("decode_counter").and_then(Value::as_u64);
        sample.runtime_memory_bytes = value.get("runtime_memory_bytes").and_then(Value::as_u64);
        sample.disk_available_bytes = value.get("disk_available_bytes").and_then(Value::as_u64);
        if sample.backend_status == "ready" {
            sample.request_counts = value
                .get("request_counts")
                .and_then(|counts| serde_json::from_value::<RequestCounts>(counts.clone()).ok());
            sample.service_oom_kills = value["service_oom_kills"].as_u64();
            sample.kv_cache_fraction = value["kv_cache_fraction"]
                .as_f64()
                .filter(|number| (0.0..=1.0).contains(number));
            let timing = |key: &str, count: &str| {
                Some(Timing {
                    total_seconds: value[key].as_f64().filter(|number| *number >= 0.0)?,
                    count: value[count].as_u64()?,
                    recent: None,
                })
            };
            sample.timings = Some(RuntimeTimings {
                first_token: timing("ttft_seconds_sum", "ttft_seconds_count"),
                inter_token: timing("itl_seconds_sum", "itl_seconds_count"),
                end_to_end: timing("e2e_seconds_sum", "e2e_seconds_count"),
            });
        }
        sample
    }

    async fn dispatch(&self, command: Command, stream: &mut UnixStream) -> Response {
        if matches!(command, Command::Observe) {
            return Response {
                error: None,
                sample: Some(self.observe().await),
                benchmark: None,
            };
        }
        let Ok(_operation) = self.mutation.try_lock() else {
            return Response::error("host_busy");
        };
        let load = matches!(command, Command::Load { .. });
        match command {
            Command::Observe => unreachable!(),
            Command::Import { model, cancellable } => {
                let Some(entry) = self
                    .config
                    .approved
                    .iter()
                    .find(|entry| entry.model == *model)
                else {
                    return Response::error("host_manifest_unapproved");
                };
                let Some(c) = entry.wire_config(&self.config) else {
                    return Response::error("host_manifest_unapproved");
                };
                let selection = match &entry.model.source {
                    Source::Offline => Value::Null,
                    Source::HuggingFace {
                        repo,
                        commit,
                        first,
                    } => json!({"repo":repo,"revision":commit,"first":first}),
                };
                match self
                    .invoke_rpc(
                        "console_import",
                        json!({"model":selection, "config":c, "bytes":entry.model.bytes()}),
                        7200,
                        cancellable.then_some(stream),
                    )
                    .await
                {
                    Some(value) if value["cancelled"] == true => {
                        return Response::error("host_import_cancelled");
                    }
                    Some(value) if value["verified"] == true => {}
                    _ => return Response::error("host_import_failed"),
                }
            }
            Command::Preflight {
                profile,
                model,
                runtime,
            }
            | Command::Load {
                profile,
                model,
                runtime,
            } => {
                let Some(entry) = self.config.approved.iter().find(|entry| {
                    entry.profile == profile && entry.model == *model && entry.runtime == *runtime
                }) else {
                    return Response::error("host_profile_unapproved");
                };
                let Some(c) = entry.wire_config(&self.config) else {
                    return Response::error("host_profile_unapproved");
                };
                let operation = if load {
                    "console_load"
                } else {
                    "console_preflight"
                };
                if self
                    .invoke(operation, json!({"config":c}), 1200)
                    .await
                    .is_none()
                {
                    return Response::error(if load {
                        "host_load_failed"
                    } else {
                        "host_preflight_failed"
                    });
                }
            }
            Command::Benchmark { profile } => {
                let Some(entry) = self
                    .config
                    .approved
                    .iter()
                    .find(|entry| entry.profile.id == profile)
                else {
                    return Response::error("host_profile_unapproved");
                };
                let reading = self.invoke("console_benchmark", json!({"config":entry.wire_config(&self.config), "pci":self.config.power_device}), 130).await
                    .and_then(|value| serde_json::from_value(value).ok());
                return match reading {
                    Some(benchmark) => Response {
                        error: None,
                        sample: None,
                        benchmark: Some(benchmark),
                    },
                    None => Response::error("benchmark_failed_or_busy"),
                };
            }
            Command::Unload { profile } => {
                let Some(entry) = self
                    .config
                    .approved
                    .iter()
                    .find(|entry| entry.profile.id == profile)
                else {
                    return Response::error("host_profile_unapproved");
                };
                if self
                    .invoke(
                        "console_stop",
                        json!({"config":entry.wire_config(&self.config)}),
                        65,
                    )
                    .await
                    .is_none()
                {
                    return Response::error("host_drain_failed_or_external_change");
                }
            }
        }
        Response::ok()
    }
}

fn mem_available() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemAvailable:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
}

fn pci_address(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 12
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b':',
            10 => *byte == b'.',
            11 => (b'0'..=b'7').contains(byte),
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(byte),
        })
}

fn memory_pressure() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/pressure/memory").ok()?;
    let number = text
        .lines()
        .find_map(|line| line.strip_prefix("some "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse::<f64>()
        .ok()?;
    (0.0..=100.0).contains(&number).then_some(number)
}

fn read_amd_sensors(pci: &str, sample: &mut Sample) {
    let device = Path::new("/sys/bus/pci/devices").join(pci);
    let Ok(driver) = std::fs::read_link(device.join("driver")) else {
        return;
    };
    if driver.file_name().is_none_or(|driver| driver != "amdgpu") {
        return;
    }
    let read = |path| {
        std::fs::read_to_string(path)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    sample.gpu_busy_percent = read(device.join("gpu_busy_percent")).filter(|number| *number <= 100);
    let Ok(hwmon) = std::fs::read_dir(device.join("hwmon")) else {
        return;
    };
    for node in hwmon.flatten() {
        if std::fs::read_to_string(node.path().join("name"))
            .ok()
            .is_some_and(|value| value.trim() == "amdgpu")
        {
            sample.soc_watts = read(node.path().join("power1_average"))
                .filter(|number| *number <= 1_000_000_000)
                .map(|micro| micro as f64 / 1_000_000.0);
            if sample.soc_watts.is_some() {
                sample.power_sensor = Some(format!("amdgpu {pci} power1_average"));
            }
            sample.gpu_temperature_celsius = read(node.path().join("temp1_input"))
                .filter(|number| *number <= 200_000)
                .map(|milli| milli as f64 / 1000.0);
            break;
        }
    }
}

async fn connection(mut stream: UnixStream, broker: Arc<Broker>) -> io::Result<()> {
    if stream.peer_cred()?.uid() != broker.config.console_uid {
        return Ok(());
    }
    let request: Request =
        tokio::time::timeout(Duration::from_secs(3), host::receive(&mut stream)).await??;
    if request.protocol != 1
        || !bool::from(request.token.as_bytes().ct_eq(broker.secret.as_bytes()))
    {
        return Ok(());
    }
    let reply = broker.dispatch(request.command, &mut stream).await;
    tokio::time::timeout(Duration::from_secs(5), host::send(&mut stream, &reply)).await?
}

fn checked_config(path: &Path) -> io::Result<Config> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o022 != 0
        || metadata.len() > 1_048_576
    {
        return Err(io::Error::other(
            "broker config must be a root-owned regular file within the size limit",
        ));
    }
    let config: Config = serde_json::from_slice(&std::fs::read(path)?).map_err(io::Error::other)?;
    if !config.valid() {
        return Err(io::Error::other("invalid broker config"));
    }
    Ok(config)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if !cfg!(target_os = "linux") || nix::unistd::geteuid().is_root() {
        return Err("run broker unprivileged on Linux".into());
    }
    let args: Vec<String> = std::env::args().collect();
    let [_, socket, config, secret_path, ssh_config] = args.as_slice() else {
        return Err("usage: strix-host SOCKET ROOT_OWNED_CONFIG TOKEN_FILE SSH_CONFIG".into());
    };
    let socket = Path::new(socket);
    let parent = socket
        .parent()
        .ok_or("socket parent required")?
        .symlink_metadata()?;
    if !parent.is_dir()
        || parent.uid() != nix::unistd::geteuid().as_raw()
        || parent.mode() & 0o077 != 0
    {
        return Err("socket directory must be owned by the broker user and mode 0700".into());
    }
    let broker = Arc::new(Broker {
        config: checked_config(Path::new(config))?,
        secret: host::secret(Path::new(secret_path))?,
        ssh_config: ssh_config.clone(),
        mutation: Mutex::new(()),
    });
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    let slots = Arc::new(Semaphore::new(8));
    loop {
        let (stream, _) = listener.accept().await?;
        if let Ok(permit) = slots.clone().try_acquire_owned() {
            let broker = broker.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = connection(stream, broker).await;
            });
        }
    }
}
