//! Validated inputs shared by the experimental orchestration backends.
//! Kubernetes enforcement requires a separately installed admission boundary.
use crate::domain::{self, Adapter, FileRole, Model, Profile, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// An administrator-approved immutable model, runtime and profile combination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedPlan {
    pub profile: Profile,
    pub model: Model,
    pub runtime: Runtime,
}

pub const MAX_OPERATOR_PLAN_BYTES: usize = 65_536;

/// Existing deployment images can be reused. A web request cannot extend the
/// set of trusted repositories or add capabilities to an older custom image.
pub fn operator_plan_policy(
    plan: &ApprovedPlan,
    installed: &[ApprovedPlan],
) -> Result<ApprovalPolicy, &'static str> {
    let runtime = &plan.runtime;
    if !crate::runtime_image::project_image(runtime)
        && !installed.iter().any(|approved| {
            let trusted = &approved.runtime;
            trusted.adapter == runtime.adapter
                && trusted.image == runtime.image
                && trusted.target == runtime.target
                && runtime
                    .capabilities
                    .iter()
                    .all(|capability| trusted.capabilities.contains(capability))
        })
    {
        return Err("runtime_image_untrusted");
    }
    let mut plans = installed.to_vec();
    if !plans.contains(plan) {
        plans.push(plan.clone());
    }
    let policy = ApprovalPolicy::new(plans)?;
    crate::artifacts::validate_layout(&plan.model)?;
    runtime_command(&policy, plan)?;
    Ok(policy)
}

/// Deny-by-default approval policy shared by orchestration backends.
#[derive(Clone)]
pub struct ApprovalPolicy {
    plans: Vec<ApprovedPlan>,
}

impl ApprovalPolicy {
    pub fn new(plans: Vec<ApprovedPlan>) -> Result<Self, &'static str> {
        if plans.len() > 64 {
            return Err("invalid_approval_policy");
        }
        for (i, plan) in plans.iter().enumerate() {
            if domain::preview(&plan.model, &plan.runtime, &plan.profile, true).is_err() {
                return Err("invalid_approval_policy");
            }
            for other in &plans[..i] {
                if other.profile.id == plan.profile.id
                    || (other.model.reference == plan.model.reference && other.model != plan.model)
                    || (other.runtime.reference == plan.runtime.reference
                        && other.runtime != plan.runtime)
                {
                    return Err("invalid_approval_policy");
                }
            }
        }
        Ok(Self { plans })
    }

    pub fn authorize(&self, requested: &ApprovedPlan) -> Result<(), &'static str> {
        if self.plans.contains(requested) {
            Ok(())
        } else {
            Err("unapproved_plan")
        }
    }

    pub fn authorize_model(&self, model: &Model) -> Result<(), &'static str> {
        if self.plans.iter().any(|plan| &plan.model == model) {
            Ok(())
        } else {
            Err("unapproved_model")
        }
    }

    pub(crate) fn plans(&self) -> &[ApprovedPlan] {
        &self.plans
    }
}

/// Fixed runtime inputs shared by orchestration backends. Paths are container
/// paths; selecting and safely mounting their host equivalents is a separate
/// administrator-controlled responsibility.
#[derive(Debug, PartialEq, Eq)]
pub struct RuntimeCommand {
    pub entrypoint: Vec<String>,
    pub args: Vec<String>,
    pub strata_config: Option<Value>,
}

const CREDENTIAL_LAUNCHER: &str = r#"import os,re,sys
with open('/run/secrets/ai-box-api-key') as source: raw=source.read(258)
if len(raw)>257: raise SystemExit('Invalid serving credential')
key=raw.strip()
if not re.fullmatch(r'[A-Za-z0-9_-]{32,256}', key): raise SystemExit('Invalid serving credential')
adapter,*args=sys.argv[1:]
if adapter == 'vllm_rocm_v1':
 os.environ['VLLM_API_KEY']=key
 command=['-m','vllm.entrypoints.openai.api_server',*args]
elif adapter == 'strata_hip_v1' and not args:
 os.environ['STRATA_API_KEY']=key
 command=['/opt/strata/terminal/serve/server.py','--engine','strata','--config','/run/ai-box-strata.json','--offline','--strict-model','--host','0.0.0.0','--port','8080']
else: raise SystemExit('Unknown adapter')
os.execv(sys.executable,[sys.executable,*command])"#;

/// Generate only reviewed adapter commands for an exact approved plan.
/// This does not verify model bytes, image contents, GPU compatibility, mounts,
/// networking, credentials, or runtime readiness; callers must do so separately.
pub fn runtime_command(
    policy: &ApprovalPolicy,
    plan: &ApprovedPlan,
) -> Result<RuntimeCommand, &'static str> {
    policy.authorize(plan)?;
    let setting = |name: &str, min: i64, max: i64| {
        plan.profile
            .settings
            .get(name)
            .copied()
            .filter(|n| (min..=max).contains(n))
            .ok_or("unsupported_runtime_settings")
    };
    let context = setting("context", 512, 131_072)?.to_string();
    let alias = plan.profile.alias.clone();
    let model_path = |role: FileRole| {
        plan.model
            .files
            .iter()
            .find(|file| file.role == role)
            .map(|file| format!("/models/{}", file.path))
    };
    let strings = |args: &[&str]| args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let tune = |args: &mut Vec<_>| {
        crate::runtime_options::apply_args(&plan.runtime, &plan.model, &plan.profile.settings, args)
    };
    match plan.runtime.adapter {
        Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1 => {
            let weights = model_path(FileRole::Weights).ok_or("invalid_model")?;
            let mut args = strings(&[
                "--model",
                &weights,
                "--alias",
                &alias,
                "--metrics",
                "--host",
                "0.0.0.0",
                "--port",
                "8080",
                "--ctx-size",
                &context,
                "--parallel",
                "1",
                "--n-gpu-layers",
                "999",
                "--flash-attn",
                "on",
                "--load-mode",
                "none",
                "--api-key-file",
                "/run/secrets/ai-box-api-key",
                "--no-webui",
                "--no-slots",
            ]);
            match plan.profile.settings.get("speculation") {
                Some(1) => args.extend(strings(&["--spec-type", "none"])),
                Some(2) => args.extend(strings(&["--spec-type", "ngram-simple"])),
                _ => {
                    if let Some(path) = model_path(FileRole::Draft) {
                        args.extend(strings(&[
                            "--spec-type",
                            "draft-simple",
                            "--model-draft",
                            &path,
                        ]));
                    }
                }
            }
            if let Some(path) = model_path(FileRole::Vision) {
                args.extend(strings(&["--mmproj", &path]));
            }
            tune(&mut args)?;
            Ok(RuntimeCommand {
                entrypoint: strings(&[if plan.runtime.adapter == Adapter::LlamaCppLocalV1 {
                    "/usr/local/bin/llama-server"
                } else {
                    "/usr/bin/llama-server"
                }]),
                args,
                strata_config: None,
            })
        }
        Adapter::VllmRocmV1 => {
            let parallel = setting("parallel", 1, 16)?.to_string();
            let gpu = setting("gpu_memory_percent", 5, 95)?;
            let utilization = format!("0.{gpu:02}");
            let mut args = strings(&["-c", CREDENTIAL_LAUNCHER, "vllm_rocm_v1"]);
            args.extend(strings(&[
                "--model",
                "/models",
                "--tokenizer",
                "/models",
                "--served-model-name",
                &alias,
                "--host",
                "0.0.0.0",
                "--port",
                "8080",
                "--max-model-len",
                &context,
                "--max-num-seqs",
                &parallel,
                "--tensor-parallel-size",
                "1",
                "--gpu-memory-utilization",
                &utilization,
                "--load-format",
                "safetensors",
            ]));
            tune(&mut args)?;
            Ok(RuntimeCommand {
                entrypoint: strings(&[
                    if plan
                        .runtime
                        .capabilities
                        .iter()
                        .any(|value| value == "vllm_python314")
                    {
                        "/usr/bin/python3.14"
                    } else {
                        "/opt/venv/bin/python"
                    },
                ]),
                args,
                strata_config: None,
            })
        }
        Adapter::StrataHipV1 => {
            let parallel = setting("parallel", 1, 8)?;
            let engine = "/opt/strata/components/engine/0.1.72-linux-x86_64-hip-halo/strata";
            let mut args = strings(&[
                "--pack",
                "/models/pack",
                "--native",
                "/models/dense.gguf",
                "--native-dense-gguf",
                "/models/dense.gguf",
                "--ple-gguf",
                "/models/ple.gguf",
                "--max-context",
                &context,
                "--prefill",
                "auto",
            ]);
            if plan.model.files.iter().any(|file| file.path == "embd.gguf") {
                args.extend(strings(&["--embd-gguf", "/models/embd.gguf"]));
            }
            let has_draft = plan
                .model
                .files
                .iter()
                .any(|file| file.role == FileRole::Draft);
            let draft = domain::strata_mtp(&plan.profile.settings, has_draft)?;
            if draft {
                args.extend(strings(&["--mtp", "/models/draft", "--spec", "4"]));
            }
            tune(&mut args)?;
            let config = json!({"exe": engine, "args": args, "cwd": "/tmp", "tokenizer": "/models/pack/tokenizer", "model_name": alias, "lib_dirs": ["/opt/strata/components/engine/0.1.72-linux-x86_64-hip-halo"], "family": "qwen", "backend": "hip", "drafting": if draft {"mtp"} else {"off"}, "api_monitor": false, "parallel": parallel, "max_queue": 16, "queue_timeout": 30});
            Ok(RuntimeCommand {
                entrypoint: strings(&["/opt/strata/terminal/python/bin/python3"]),
                args: strings(&["-c", CREDENTIAL_LAUNCHER, "strata_hip_v1"]),
                strata_config: Some(config),
            })
        }
        Adapter::StrataFlashNextHipV1 => {
            let parallel = setting("parallel", 1, 8)?.to_string();
            setting("memory_gib", 36, 124)?;
            setting("context", 512, 131_072)?;
            if plan.runtime.target != "gfx1151" {
                return Err("unsupported_runtime_settings");
            }
            let (weights, has_draft) = crate::artifacts::flash_next_strata_layout(&plan.model)?;
            let draft = domain::strata_mtp(&plan.profile.settings, has_draft)?;
            let mut args = strings(&[
                "/opt/strata/launch-flash-next.py",
                &alias,
                &context,
                &parallel,
                if draft { "mtp" } else { "off" },
            ]);
            if weights != "Qwen3.8-Flash-Next-UD-IQ2_XS-00001-of-00003.gguf" {
                args.extend(strings(&["--weights", weights]));
            }
            tune(&mut args)?;
            Ok(RuntimeCommand {
                entrypoint: strings(&["/opt/strata/control/python/bin/python3"]),
                args,
                strata_config: None,
            })
        }
        Adapter::StrataQwen4HipV1 => {
            let parallel = setting("parallel", 1, 8)?.to_string();
            setting("memory_gib", 36, 124)?;
            let has_draft = crate::artifacts::qwen4_strata_draft(&plan.model)?;
            let draft = domain::strata_mtp(&plan.profile.settings, has_draft)?;
            if plan.runtime.target != "gfx1151" {
                return Err("unsupported_runtime_settings");
            }
            let mut args = strings(&[
                "/opt/strata/launch-qwen4.py",
                &alias,
                &context,
                &parallel,
                if draft { "mtp" } else { "off" },
            ]);
            tune(&mut args)?;
            Ok(RuntimeCommand {
                entrypoint: strings(&["/opt/strata/control/python/bin/python3"]),
                args,
                strata_config: None,
            })
        }
        Adapter::StrataInklingHipV1 => {
            setting("context", 512, 32_768)?;
            setting("memory_gib", 36, 124)?;
            let [file] = plan.model.files.as_slice() else {
                return Err("unsupported_runtime_settings");
            };
            if plan.runtime.target != "gfx1151"
                || plan.model.format != domain::Format::Gguf
                || file.role != FileRole::Weights
                || file.path.contains('/')
                || !crate::hub::complete_gguf_paths(&[&file.path])
                || matches!(&plan.model.source, domain::Source::HuggingFace { first, .. } if first != &file.path)
            {
                return Err("unsupported_runtime_settings");
            }
            let mut args = strings(&["/opt/strata/launch-inkling.py", &alias, &context]);
            if file.path != "Inkling-2-Mini-UD-Q8_K_XL.gguf"
                || file.digest != "2da51788d43a17e1f033bec420fa83ba9cb87ac1f0130dc9135a4d2ed2678b68"
            {
                args.extend(strings(&["--weights", &file.path]));
            }
            tune(&mut args)?;
            Ok(RuntimeCommand {
                entrypoint: strings(&["/opt/strata/control/python/bin/python3"]),
                args,
                strata_config: None,
            })
        }
        _ => Err("unsupported_runtime_adapter"),
    }
}

/// Administrator-configured model storage for a Kubernetes adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum KubernetesStorage {
    Existing {
        claim: String,
    },
    Provision {
        claim: String,
        size_gib: u32,
        storage_class: Option<String>,
    },
}

fn dns_subdomain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && lowercase_or_digit(label.as_bytes()[0])
                && lowercase_or_digit(label.as_bytes()[label.len() - 1])
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

fn lowercase_or_digit(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

impl KubernetesStorage {
    /// Return an optional PVC declaration; an existing claim is never created or modified.
    pub fn pvc(&self) -> Result<Option<Value>, &'static str> {
        match self {
            Self::Existing { claim } if dns_subdomain(claim) => Ok(None),
            Self::Provision {
                claim,
                size_gib,
                storage_class,
            } if dns_subdomain(claim)
                && (1..=16_384).contains(size_gib)
                && storage_class.as_deref().is_some_and(dns_subdomain) =>
            {
                let mut spec = json!({
                    "accessModes": ["ReadWriteOnce"],
                    "resources": {"requests": {"storage": format!("{size_gib}Gi")}}
                });
                if let Some(class) = storage_class {
                    spec["storageClassName"] = json!(class);
                }
                Ok(Some(json!({
                    "apiVersion": "v1",
                    "kind": "PersistentVolumeClaim",
                    "metadata": {"name": claim},
                    "spec": spec
                })))
            }
            _ => Err("invalid_kubernetes_storage"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ApprovalPolicy, ApprovedPlan, KubernetesStorage, runtime_command};
    use crate::{
        domain::{Adapter, Format, Parameter, Profile},
        engine::Catalog,
    };

    fn fixture_plan() -> ApprovedPlan {
        let mut catalog: Catalog =
            serde_json::from_str(include_str!("../fixtures/catalog.json")).unwrap();
        let model = catalog.models.remove(0);
        let runtime = catalog.runtimes.remove(0);
        let profile = Profile {
            schema: 1,
            id: "fixture-profile".into(),
            model: model.reference.clone(),
            runtime: runtime.reference.clone(),
            alias: "fixture".into(),
            settings: runtime
                .parameters
                .iter()
                .map(|(key, parameter)| (key.clone(), parameter.default))
                .collect(),
        };
        ApprovedPlan {
            profile,
            model,
            runtime,
        }
    }

    #[test]
    fn approvals_require_exact_immutable_plan() {
        let plan = fixture_plan();
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        assert_eq!(policy.authorize(&plan), Ok(()));
        assert_eq!(policy.authorize_model(&plan.model), Ok(()));
        let mut changed = plan.clone();
        changed.runtime.image = format!("example.invalid/other@sha256:{}", "a".repeat(64));
        assert_eq!(policy.authorize(&changed), Err("unapproved_plan"));
        changed = plan.clone();
        changed.model.files[0].path = "other.bin".into();
        assert_eq!(
            policy.authorize_model(&changed.model),
            Err("unapproved_model")
        );
        assert!(ApprovalPolicy::new(vec![plan.clone(), plan]).is_err());
    }

    #[test]
    fn vllm_project_image_selects_python314() {
        let mut plan = ApprovedPlan {
            model: serde_json::from_str(include_str!("../deploy/vllm.model.example.json")).unwrap(),
            runtime: serde_json::from_str(include_str!("../deploy/vllm.runtime.example.json"))
                .unwrap(),
            profile: serde_json::from_str(include_str!("../deploy/vllm.profile.example.json"))
                .unwrap(),
        };
        for (capability, interpreter) in [
            (None, "/opt/venv/bin/python"),
            (Some("vllm_python314"), "/usr/bin/python3.14"),
        ] {
            if let Some(capability) = capability {
                plan.runtime.capabilities.push(capability.into());
            }
            let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
            let command = runtime_command(&policy, &plan).unwrap();
            assert_eq!(command.entrypoint, [interpreter]);
        }
    }

    #[test]
    fn flash_next_requires_every_shard_and_routes_tuning_to_its_hip_launcher() {
        use crate::domain::{ArtifactFile, FileRole};

        let mut plan = fixture_plan();
        plan.model =
            serde_json::from_str(include_str!("../fixtures/strata-qwen4.model.json")).unwrap();
        plan.model.format = Format::StrataFlashNextPackV1;
        plan.model
            .files
            .retain(|file| file.path.starts_with("pack/"));
        for shard in 1..=3 {
            plan.model.files.push(ArtifactFile {
                path: format!("Flash-Next-Finetune-IQ2-{shard:05}-of-00003.gguf"),
                bytes: 1,
                digest: "a".repeat(64),
                role: FileRole::Weights,
            });
        }
        plan.runtime =
            serde_json::from_str(include_str!("../fixtures/strata-flash-next.runtime.json"))
                .unwrap();
        plan.profile.model = plan.model.reference.clone();
        plan.profile.runtime = plan.runtime.reference.clone();
        plan.profile.settings = plan
            .runtime
            .parameters
            .iter()
            .map(|(key, parameter)| (key.clone(), parameter.default))
            .collect();
        plan.profile.settings.insert("prefill_chunk".into(), 512);

        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let command = runtime_command(&policy, &plan).unwrap();
        assert_eq!(
            command.entrypoint,
            ["/opt/strata/control/python/bin/python3"]
        );
        assert_eq!(command.args[0], "/opt/strata/launch-flash-next.py");
        assert_eq!(command.args[4], "off");
        assert!(
            command.args.windows(2).any(|args| {
                args == ["--weights", "Flash-Next-Finetune-IQ2-00001-of-00003.gguf"]
            })
        );
        assert!(
            command
                .args
                .windows(2)
                .any(|args| args == ["--prefill", "512"])
        );
        assert!(command.strata_config.is_none());

        plan.model.files.pop();
        assert_eq!(
            crate::artifacts::flash_next_strata_layout(&plan.model),
            Err("unsupported_strata_flash_next_layout")
        );
    }

    #[test]
    fn runtime_commands_are_approval_gated_and_adapter_specific() {
        let mut plan = fixture_plan();
        plan.model.format = Format::Gguf;
        plan.model.files[0].path = "model.gguf".into();
        plan.runtime.adapter = Adapter::AiBoxGgufV1;
        plan.runtime.formats = vec![Format::Gguf];
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let command = runtime_command(&policy, &plan).unwrap();
        assert_eq!(command.entrypoint, ["/usr/bin/llama-server"]);
        assert!(command.args.contains(&"/models/model.gguf".to_string()));
        assert!(command.args.contains(&"--metrics".to_string()));
        assert!(
            command
                .args
                .contains(&"/run/secrets/ai-box-api-key".to_string())
        );
        let mut changed = plan.clone();
        changed.profile.alias = "other".into();
        assert_eq!(runtime_command(&policy, &changed), Err("unapproved_plan"));
        changed = plan.clone();
        changed.runtime.adapter = Adapter::LlamaCppLocalV1;
        assert_eq!(runtime_command(&policy, &changed), Err("unapproved_plan"));
        let local_policy = ApprovalPolicy::new(vec![changed.clone()]).unwrap();
        let local = runtime_command(&local_policy, &changed).unwrap();
        assert_eq!(local.entrypoint, ["/usr/local/bin/llama-server"]);
        assert_eq!(local.args, command.args);

        plan.model.format = Format::HfSnapshot;
        plan.model.files[0].path = "model.safetensors".into();
        plan.runtime.adapter = Adapter::VllmRocmV1;
        plan.runtime.formats = vec![Format::HfSnapshot];
        for (key, value) in [("parallel", 1), ("gpu_memory_percent", 85)] {
            plan.runtime.parameters.insert(
                key.into(),
                Parameter {
                    label: key.into(),
                    min: value,
                    max: value,
                    default: value,
                },
            );
            plan.profile.settings.insert(key.into(), value);
        }
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let command = runtime_command(&policy, &plan).unwrap();
        assert_eq!(command.entrypoint, ["/opt/venv/bin/python"]);
        assert!(command.args.contains(&"0.85".to_string()));
        assert!(command.args.contains(&"safetensors".to_string()));
        assert!(!command.args.iter().any(|arg| arg == "--trust-remote-code"));

        plan.model.format = Format::StrataPack;
        plan.runtime.formats = vec![Format::StrataPack];
        plan.runtime.adapter = Adapter::StrataHipV1;
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let command = runtime_command(&policy, &plan).unwrap();
        assert_eq!(command.strata_config.unwrap()["model_name"], "fixture");
    }

    #[test]
    fn qwen4_launch_uses_the_pinned_provider_contract() {
        let mut plan = fixture_plan();
        plan.model =
            serde_json::from_str(include_str!("../fixtures/strata-qwen4.model.json")).unwrap();
        plan.profile.model = plan.model.reference.clone();
        plan.runtime.target = "gfx1151".into();
        plan.runtime.formats = vec![Format::StrataQwen4PackV1];
        plan.runtime.adapter = Adapter::StrataHipV1;
        assert!(ApprovalPolicy::new(vec![plan.clone()]).is_err());
        plan.runtime.adapter = Adapter::StrataQwen4HipV1;
        plan.runtime.parameters.insert(
            "parallel".into(),
            Parameter {
                label: "Parallel".into(),
                min: 1,
                max: 1,
                default: 1,
            },
        );
        plan.profile.settings.insert("parallel".into(), 1);
        plan.runtime.parameters.insert(
            "memory_gib".into(),
            Parameter {
                label: "Memory (GiB)".into(),
                min: 36,
                max: 124,
                default: 36,
            },
        );
        plan.profile.settings.insert("memory_gib".into(), 36);
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let command = runtime_command(&policy, &plan).unwrap();
        assert_eq!(
            command.entrypoint,
            ["/opt/strata/control/python/bin/python3"]
        );
        assert_eq!(command.args[0], "/opt/strata/launch-qwen4.py");
        assert_eq!(command.args.last().unwrap(), "mtp");
        assert!(command.strata_config.is_none());

        let mut tuned = plan.clone();
        tuned.runtime.parameters.insert(
            "mtp".into(),
            Parameter {
                label: "MTP".into(),
                min: 0,
                max: 1,
                default: 1,
            },
        );
        tuned.profile.settings.insert("mtp".into(), 0);
        let tuning_policy = ApprovalPolicy::new(vec![tuned.clone()]).unwrap();
        assert_eq!(
            runtime_command(&tuning_policy, &tuned)
                .unwrap()
                .args
                .last()
                .unwrap(),
            "off"
        );
        tuned.profile.settings.insert("mtp".into(), 1);
        tuned
            .model
            .files
            .retain(|file| file.role != crate::domain::FileRole::Draft);
        assert!(ApprovalPolicy::new(vec![tuned]).is_err());

        let root = std::env::temp_dir().join(format!("strix-qwen4-{}", crate::random().unwrap()));
        std::fs::create_dir(&root).unwrap();
        for file in &mut plan.model.files {
            use sha2::{Digest, Sha256};
            let path = root.join(&file.path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"fixture").unwrap();
            file.bytes = 7;
            file.digest = hex::encode(Sha256::digest(b"fixture"));
        }
        let policy = ApprovalPolicy::new(vec![plan.clone()]).unwrap();
        let owner = nix::unistd::geteuid().as_raw();
        let verify = || crate::artifacts::verify_approved_files(&policy, &plan.model, &root, owner);
        assert_eq!(verify(), Ok(()));
        std::fs::write(root.join("draft/experts.bin"), b"changed").unwrap();
        assert_eq!(verify(), Err("artifact_digest_or_metadata_mismatch"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn approvals_reject_conflicting_revision_content() {
        let plan = fixture_plan();
        let mut other = plan.clone();
        other.profile.id = "another-profile".into();
        other.model.name = "Changed model".into();
        assert!(ApprovalPolicy::new(vec![plan, other]).is_err());
    }

    #[test]
    fn existing_claim_is_referenced_without_creation() {
        let storage = KubernetesStorage::Existing {
            claim: "models.prod".into(),
        };
        assert_eq!(storage.pvc(), Ok(None));
    }

    #[test]
    fn provisioned_claim_uses_bounded_storage_and_explicit_class() {
        let storage = KubernetesStorage::Provision {
            claim: "models".into(),
            size_gib: 512,
            storage_class: Some("fast-ssd".into()),
        };
        let pvc = storage.pvc().unwrap().unwrap();
        assert_eq!(pvc["spec"]["accessModes"][0], "ReadWriteOnce");
        assert_eq!(pvc["spec"]["resources"]["requests"]["storage"], "512Gi");
        assert_eq!(pvc["spec"]["storageClassName"], "fast-ssd");
        let default_class = KubernetesStorage::Provision {
            claim: "models".into(),
            size_gib: 1,
            storage_class: None,
        };
        assert_eq!(default_class.pvc(), Err("invalid_kubernetes_storage"));
    }

    #[test]
    fn rejects_invalid_names_sizes_and_unrecognized_fields() {
        for name in ["", "UPPER", "../escape", "-bad", "bad."] {
            assert!(
                KubernetesStorage::Existing { claim: name.into() }
                    .pvc()
                    .is_err()
            );
        }
        for size in [0, 16_385] {
            assert!(
                KubernetesStorage::Provision {
                    claim: "models".into(),
                    size_gib: size,
                    storage_class: None,
                }
                .pvc()
                .is_err()
            );
        }
        assert!(
            serde_json::from_str::<KubernetesStorage>(
                r#"{"mode":"existing","claim":"models","host_path":"/"}"#,
            )
            .is_err()
        );
    }
}
