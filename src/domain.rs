use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub type Options = BTreeMap<String, i64>;

pub fn hex_len(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

fn text(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
}

pub fn relative(value: &str) -> bool {
    value.len() <= 256
        && value.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
}

pub(crate) fn image(value: &str) -> bool {
    value
        .split_once("@sha256:")
        .is_some_and(|(repo, digest)| relative(repo) && repo.contains('/') && hex_len(digest, 64))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub id: String,
    pub revision: String,
}

impl Revision {
    pub fn valid(&self) -> bool {
        id(&self.id) && hex_len(&self.revision, 64)
    }
    pub fn key(&self) -> String {
        format!("{}@{}", self.id, self.revision)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Gguf,
    HfSnapshot,
    StrataPack,
    StrataFlashNextPackV1,
    StrataQwen4PackV1,
    Fixture,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    Offline,
    HuggingFace {
        repo: String,
        commit: String,
        first: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRole {
    Weights,
    Config,
    Tokenizer,
    Vision,
    Draft,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactFile {
    pub path: String,
    pub digest: String,
    pub bytes: u64,
    pub role: FileRole,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    Unknown,
    Publisher,
    LocalHardware,
    Simulated,
    Incompatible,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pairing {
    pub runtime: Revision,
    pub evidence: Evidence,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub schema: u8,
    pub reference: Revision,
    pub name: String,
    pub architecture: String,
    pub format: Format,
    pub quantization: String,
    pub tokenizer: String,
    pub source: Source,
    pub files: Vec<ArtifactFile>,
    pub estimated_kv_bytes_per_token: Option<u64>,
    #[serde(default)]
    pub compatibility: Vec<Pairing>,
}

pub const MAX_ARTIFACT_BYTES: u64 = 160 * 1024 * 1024 * 1024;

impl Model {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|file| file.bytes).sum()
    }
    pub fn valid(&self) -> bool {
        let mut paths = BTreeSet::new();
        let mut runtimes = BTreeSet::new();
        self.schema == 1
            && self.reference.valid()
            && [
                &self.name,
                &self.architecture,
                &self.quantization,
                &self.tokenizer,
            ]
            .into_iter()
            .all(|value| text(value))
            && (1..=128).contains(&self.files.len())
            && self.files.iter().all(|file| {
                relative(&file.path)
                    && hex_len(&file.digest, 64)
                    && (1..=MAX_ARTIFACT_BYTES).contains(&file.bytes)
                    && paths.insert(&file.path)
            })
            && self.bytes() <= MAX_ARTIFACT_BYTES
            && self.files.iter().any(|file| file.role == FileRole::Weights)
            && self
                .estimated_kv_bytes_per_token
                .is_none_or(|value| (1..=4_194_304).contains(&value))
            && self.compatibility.len() <= 32
            && self.compatibility.iter().all(|pair| {
                pair.runtime.valid() && text(&pair.detail) && runtimes.insert(pair.runtime.key())
            })
            && match &self.source {
                Source::Offline => true,
                Source::HuggingFace {
                    repo,
                    commit,
                    first,
                } => {
                    relative(repo)
                        && repo.split('/').count() == 2
                        && hex_len(commit, 40)
                        && self
                            .files
                            .iter()
                            .any(|file| &file.path == first && file.role == FileRole::Weights)
                }
            }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Adapter {
    MockV1,
    AiBoxGgufV1,
    LlamaCppLocalV1,
    VllmRocmV1,
    StrataHipV1,
    StrataFlashNextHipV1,
    StrataQwen4HipV1,
    StrataInklingHipV1,
    OpenAiV1,
}

impl Adapter {
    pub fn host_format(self) -> Option<Format> {
        match self {
            Self::AiBoxGgufV1 | Self::LlamaCppLocalV1 | Self::StrataInklingHipV1 => {
                Some(Format::Gguf)
            }
            Self::VllmRocmV1 => Some(Format::HfSnapshot),
            Self::StrataHipV1 => Some(Format::StrataPack),
            Self::StrataFlashNextHipV1 => Some(Format::StrataFlashNextPackV1),
            Self::StrataQwen4HipV1 => Some(Format::StrataQwen4PackV1),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    pub label: String,
    pub min: i64,
    pub max: i64,
    pub default: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub schema: u8,
    pub reference: Revision,
    pub name: String,
    pub version: String,
    pub image: String,
    pub adapter: Adapter,
    pub target: String,
    pub formats: Vec<Format>,
    pub capabilities: Vec<String>,
    pub parameters: BTreeMap<String, Parameter>,
}

impl Runtime {
    pub fn valid(&self) -> bool {
        self.schema == 1
            && self.reference.valid()
            && text(&self.name)
            && text(&self.version)
            && image(&self.image)
            && id(&self.target)
            && (1..=4).contains(&self.formats.len())
            && self.capabilities.len() <= 16
            && self.capabilities.iter().all(|value| id(value))
            && (1..=24).contains(&self.parameters.len())
            && self
                .parameters
                .get("context")
                .is_some_and(|p| p.min >= 128 && p.max <= 262_144)
            && self.parameters.iter().all(|(key, p)| {
                id(key)
                    && text(&p.label)
                    && (0..=1_000_000).contains(&p.min)
                    && (p.min..=1_000_000).contains(&p.max)
                    && (p.min..=p.max).contains(&p.default)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub schema: u8,
    pub id: String,
    pub model: Revision,
    pub runtime: Revision,
    pub alias: String,
    pub settings: Options,
}

pub(crate) fn strata_mtp(settings: &Options, has_draft: bool) -> Result<bool, &'static str> {
    match settings.get("mtp") {
        None => Ok(has_draft),
        Some(0) => Ok(false),
        Some(1) if has_draft => Ok(true),
        Some(1) => Err("mtp_draft_required"),
        _ => Err("invalid_settings"),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub evidence: Evidence,
    pub detail: String,
    pub artifact_bytes: u64,
    pub kv_bytes: Option<u64>,
    pub target: String,
}

pub fn preview(
    model: &Model,
    runtime: &Runtime,
    profile: &Profile,
    host_evidence: bool,
) -> Result<Preview, &'static str> {
    if !model.valid()
        || !runtime.valid()
        || profile.schema != 1
        || !id(&profile.id)
        || !id(&profile.alias)
        || model.reference != profile.model
        || runtime.reference != profile.runtime
        || runtime.parameters.len() != profile.settings.len()
    {
        return Err("invalid_profile");
    }
    for (key, p) in &runtime.parameters {
        if !profile
            .settings
            .get(key)
            .is_some_and(|value| (p.min..=p.max).contains(value))
        {
            return Err("invalid_settings");
        }
    }
    if profile.settings.contains_key("mtp") {
        if !matches!(
            runtime.adapter,
            Adapter::StrataHipV1 | Adapter::StrataQwen4HipV1 | Adapter::StrataFlashNextHipV1
        ) {
            return Err("invalid_settings");
        }
        strata_mtp(
            &profile.settings,
            model.files.iter().any(|file| file.role == FileRole::Draft),
        )?;
    }
    crate::runtime_options::validate(runtime, &profile.settings)?;
    if !runtime.formats.contains(&model.format)
        || runtime
            .adapter
            .host_format()
            .is_some_and(|format| format != model.format)
    {
        return Err("unsupported_format");
    }
    if matches!(
        runtime.adapter,
        Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1
    ) && (model.files.iter().any(|file| {
        !file.path.ends_with(".gguf") || matches!(file.role, FileRole::Config | FileRole::Tokenizer)
    }) || [FileRole::Draft, FileRole::Vision].iter().any(|role| {
        let count = model.files.iter().filter(|file| &file.role == role).count();
        count > 1 || (count == 1 && model.source != Source::Offline)
    })) {
        return Err("unsupported_gguf_sidecars");
    }
    let pairing = model
        .compatibility
        .iter()
        .find(|pair| pair.runtime == runtime.reference);
    if pairing.is_some_and(|pair| pair.evidence == Evidence::Incompatible) {
        return Err("known_incompatible");
    }
    let (evidence, detail) = pairing.map_or(
        (
            Evidence::Unknown,
            "No qualification is recorded for this pairing.".into(),
        ),
        |pair| {
            let evidence = if !host_evidence
                && matches!(pair.evidence, Evidence::LocalHardware | Evidence::Simulated)
            {
                Evidence::Unknown
            } else {
                pair.evidence.clone()
            };
            (evidence, pair.detail.clone())
        },
    );
    Ok(Preview {
        evidence,
        detail,
        artifact_bytes: model.bytes(),
        kv_bytes: model
            .estimated_kv_bytes_per_token
            .map(|bytes| bytes * profile.settings["context"] as u64),
        target: runtime.target.clone(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Import { model: Revision },
    DeleteModel { model: Revision },
    Stage { profile: String },
    Activate { profile: String },
    Restart { profile: String },
    Stop,
    Rollback,
    Benchmark,
}
