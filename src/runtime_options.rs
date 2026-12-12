//! Reviewed tuning values shared with the split Podman driver.
use crate::domain::{Adapter, Model, Options, Runtime};
use serde::Deserialize;
use std::sync::LazyLock;

pub const JSON: &str = include_str!("../driver/internal/runtimeoptions/options.json");
pub const PACKAGED_TUNING: &str = "runtime_tuning_v1";

#[derive(Deserialize)]
pub struct Definition {
    pub key: String,
    pub label: String,
    adapters: Vec<Adapter>,
    pub parameter: Option<Bounds>,
    capability: Option<String>,
    choices: Option<Vec<Choice>>,
    wire: Option<Wire>,
}

#[derive(Deserialize)]
pub struct Bounds {
    pub min: i64,
    pub max: i64,
    pub default: i64,
}

#[derive(Deserialize)]
struct Choice {
    value: i64,
    argument: Option<String>,
}

#[derive(Deserialize)]
struct Wire {
    flag: Option<String>,
    encoding: Option<String>,
    #[serde(default)]
    omit_zero: bool,
}

static DEFINITIONS: LazyLock<Vec<Definition>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Inventory {
        options: Vec<Definition>,
    }
    serde_json::from_str::<Inventory>(JSON)
        .expect("compiled runtime tuning definitions must be valid")
        .options
});

pub fn definitions(runtime: &Runtime) -> impl Iterator<Item = &'static Definition> + '_ {
    DEFINITIONS.iter().filter(|entry| {
        entry.adapters.contains(&runtime.adapter)
            && entry
                .capability
                .as_ref()
                .is_none_or(|capability| runtime.capabilities.contains(capability))
    })
}

pub fn validate(runtime: &Runtime, settings: &Options) -> Result<(), &'static str> {
    for (key, value) in settings {
        match definitions(runtime).find(|entry| entry.key == *key) {
            Some(entry) => {
                if entry
                    .parameter
                    .as_ref()
                    .is_some_and(|bounds| !(bounds.min..=bounds.max).contains(value))
                    || entry
                        .choices
                        .as_ref()
                        .is_some_and(|choices| !choices.iter().any(|choice| choice.value == *value))
                {
                    return Err("invalid_settings");
                }
            }
            None if DEFINITIONS
                .iter()
                .any(|entry| entry.key == *key && entry.parameter.is_some()) =>
            {
                return Err("unsupported_tuning_option");
            }
            None => {}
        }
    }
    if matches!(
        runtime.adapter,
        Adapter::AiBoxGgufV1 | Adapter::LlamaCppLocalV1
    ) {
        if settings.get("cache_type_v").copied().unwrap_or(0) > 0
            && settings.get("flash_attention").copied().unwrap_or(1) != 1
        {
            return Err("quantized_value_cache_requires_flash_attention");
        }
        if settings.get("batch_size").copied().unwrap_or(0) > 0
            && settings.get("micro_batch_size").copied().unwrap_or(0) > settings["batch_size"]
        {
            return Err("micro_batch_exceeds_batch");
        }
    }
    Ok(())
}

pub fn apply_args(
    runtime: &Runtime,
    model: &Model,
    settings: &Options,
    args: &mut Vec<String>,
) -> Result<(), &'static str> {
    validate(runtime, settings)?;
    for entry in definitions(runtime) {
        let (Some(wire), Some(value)) = (&entry.wire, settings.get(&entry.key).copied()) else {
            continue;
        };
        if wire.omit_zero && value == 0
            || entry.key == "mtp_draft_tokens"
                && !crate::domain::strata_mtp(
                    settings,
                    model
                        .files
                        .iter()
                        .any(|file| file.role == crate::domain::FileRole::Draft),
                )?
        {
            continue;
        }
        let rendered = match &entry.choices {
            Some(choices) => choices.iter().find(|choice| choice.value == value).and_then(|choice| choice.argument.clone()),
            None => Some(match wire.encoding.as_deref() {
                Some("auto_zero") if value == 0 => "auto".into(),
                Some("ngram") => serde_json::json!({"method":"ngram","num_speculative_tokens":value,"prompt_lookup_min":2,"prompt_lookup_max":5}).to_string(),
                _ => value.to_string(),
            }),
        };
        let Some(rendered) = rendered else { continue };
        if let Some(flag) = &wire.flag {
            if let Some(index) = args.iter().position(|arg| arg == flag) {
                args[index + 1] = rendered;
            } else {
                args.extend([flag.clone(), rendered]);
            }
        } else {
            args.push(rendered);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn tuning_definitions_render_reviewed_args_and_validate_combinations() {
        let mut keys = BTreeSet::new();
        for definition in DEFINITIONS.iter() {
            for adapter in &definition.adapters {
                let adapter = serde_json::to_string(adapter).unwrap();
                assert!(keys.insert((adapter, &definition.key)));
            }
            if let Some(bounds) = &definition.parameter {
                assert!((bounds.min..=bounds.max).contains(&bounds.default));
            }
        }
        let mut runtime: Runtime =
            serde_json::from_str(include_str!("../fixtures/strata-qwen4.runtime.json")).unwrap();
        runtime.adapter = Adapter::VllmRocmV1;
        let model: Model =
            serde_json::from_str(include_str!("../fixtures/strata-qwen4.model.json")).unwrap();
        let mut args = Vec::new();
        let settings = Options::from([
            ("batched_tokens".into(), 4096),
            ("chunked_prefill".into(), 1),
            ("prefix_caching".into(), 2),
            ("attention_backend".into(), 2),
            ("ngram_draft_tokens".into(), 3),
        ]);
        apply_args(&runtime, &model, &settings, &mut args).unwrap();
        let value = |key: &str| &args[args.iter().position(|arg| arg == key).unwrap() + 1];
        assert_eq!(value("--max-num-batched-tokens"), "4096");
        assert!(args.iter().any(|arg| arg == "--enable-chunked-prefill"));
        assert!(args.iter().any(|arg| arg == "--disable-prefix-caching"));
        assert_eq!(value("--attention-backend"), "ROCM_AITER_FA");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(value("--speculative-config")).unwrap()["num_speculative_tokens"],
            3
        );

        runtime.adapter = Adapter::AiBoxGgufV1;
        let cache = Options::from([("flash_attention".into(), 0), ("cache_type_v".into(), 1)]);
        assert_eq!(
            validate(&runtime, &cache),
            Err("quantized_value_cache_requires_flash_attention")
        );
        runtime.adapter = Adapter::StrataQwen4HipV1;
        let advanced = Options::from([
            ("mtp".into(), 0),
            ("mtp_draft_tokens".into(), 2),
            ("prefill_chunk".into(), 128),
        ]);
        assert_eq!(
            validate(&runtime, &advanced),
            Err("unsupported_tuning_option")
        );
        runtime.capabilities.push(PACKAGED_TUNING.into());
        apply_args(&runtime, &model, &advanced, &mut args).unwrap();
        assert!(args.ends_with(&["--prefill".into(), "128".into()]));
        assert!(!args.iter().any(|arg| arg == "--mtp-draft-tokens"));
    }
}
