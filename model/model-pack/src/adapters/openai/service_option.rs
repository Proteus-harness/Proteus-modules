//! The descriptor and request validator must agree. In particular Fast is
//! independent of reasoning effort and is never selected implicitly.
use super::{OpenAiResponsesClient, model_profile::OpenAiModelProfile};
use crate::model_standard::CanonicalModelRequest;
use anyhow::{Result, ensure};
use proteus_contracts::{
    app_protocol::settings::SessionSettingChoice,
    contracts::{MODEL_SESSION_OPTIONS_KEY, ModelSessionOption},
};

const KEY: &str = "service_tier";
const PROFILE: &str = "_default";

#[derive(Clone, Copy, Default)]
pub(super) struct Tiers {
    fast: bool,
    ultra: bool,
    flex: bool,
}

impl Tiers {
    fn for_model(profile: &OpenAiModelProfile, model: &str) -> Self {
        if !profile.subscription && !profile.public_api {
            return Self::default();
        }
        let ultra = matches!(
            model,
            "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6-astra" | "gpt-6.1-sol"
        );
        let fast = ultra || matches!(model, "gpt-6.3-astra" | "gpt-5.4" | "gpt-5.5");
        let flex = profile.public_api
            && matches!(model, "gpt-5.4" | "gpt-5" | "gpt-5-mini" | "o3" | "o4-mini");
        Self {
            fast,
            ultra: ultra && profile.public_api,
            flex,
        }
    }

    fn allows(self, tier: &str) -> bool {
        match tier {
            "fast" | "priority" => self.fast,
            "flex" => self.flex,
            "ultrafast" => self.ultra,
            "default" => self.fast || self.flex,
            _ => false,
        }
    }
}

impl OpenAiResponsesClient {
    pub(crate) fn service_options(&self, model: &str) -> Vec<ModelSessionOption> {
        options(&self.model_profile, model)
    }
}

// Preserve the stored session keys; present the service_tier used by this
// endpoint instead of local control IDs. An omitted Responses API tier means
// auto, whereas Codex enters its default mode by omitting the field.
fn wire_tier<'a>(profile: &OpenAiModelProfile, tier: Option<&'a str>) -> Option<&'a str> {
    match tier {
        Some("fast") if profile.subscription => Some("priority"),
        Some("default") if profile.subscription => None,
        _ => tier,
    }
}

fn options(profile: &OpenAiModelProfile, model: &str) -> Vec<ModelSessionOption> {
    let tiers = Tiers::for_model(profile, model);
    if !tiers.fast && !tiers.flex {
        return vec![];
    }
    let choice = |value: &str, name: &str, hint: &str| SessionSettingChoice {
        value: value.into(),
        name: name.into(),
        description: Some(hint.into()),
    };
    let inherited =
        wire_tier(profile, profile.service_tier.as_deref()).unwrap_or(if profile.subscription {
            "default"
        } else {
            "auto"
        });
    let mut choices = vec![choice(
        PROFILE,
        inherited,
        "Использовать настройку подключения",
    )];
    if profile.service_tier.is_some() {
        choices.push(choice(
            "default",
            "default",
            "Стандартная скорость независимо от настроек подключения",
        ));
    }
    if tiers.fast {
        choices.push(choice(
            "fast",
            wire_tier(profile, Some("fast")).unwrap(),
            "Быстрее, повышенный расход лимита",
        ));
    }
    if tiers.ultra {
        choices.push(choice(
            "ultrafast",
            "ultrafast",
            "Максимальная скорость, повышенная стоимость",
        ));
    }
    if tiers.flex {
        choices.push(choice("flex", "flex", "Ниже стоимость, возможны задержки"));
    }
    vec![ModelSessionOption {
        id: KEY.into(),
        name: "Скорость".into(),
        default: PROFILE.into(),
        choices,
    }]
}

pub(super) fn resolve<'a>(
    profile: &'a OpenAiModelProfile,
    request: &'a CanonicalModelRequest,
) -> Result<Option<&'a str>> {
    let model = &request.model.model;
    let tiers = Tiers::for_model(profile, model);
    let configured = profile.service_tier.as_deref();
    let tier = match request
        .metadata
        .get(MODEL_SESSION_OPTIONS_KEY)
        .and_then(|opts| opts.get(KEY))
    {
        None => configured,
        Some(v) if v == PROFILE => configured,
        Some(v) => {
            let selected = v.as_str().unwrap_or_default();
            ensure!(
                tiers.allows(selected),
                "service_tier '{selected}' is unavailable for {model}"
            );
            Some(selected)
        }
    };
    match tier {
        Some("flex" | "ultrafast")
            if model == "gpt-6.3-astra" && (profile.public_api || profile.subscription) =>
        {
            anyhow::bail!("{model} does not support service_tier {}", tier.unwrap())
        }
        _ => Ok(wire_tier(profile, tier)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ModelRef;
    use serde_json::json;
    #[test]
    fn supported_modes_are_scoped_and_only_explicit_selections_change_the_wire() {
        for (base, model, modes) in [
            (
                "https://api.openai.com/v1",
                "gpt-6.3-astra",
                vec!["_default", "fast"],
            ),
            (
                "https://api.openai.com/v1",
                "gpt-6.2-sol",
                vec!["_default", "fast", "ultrafast"],
            ),
            ("https://api.openai.com/v1", "o3", vec!["_default", "flex"]),
            ("https://api.openai.com/v1", "unknown", vec![]),
            ("https://test.invalid/compat", "gpt-6.3-astra", vec![]),
            (
                crate::adapters::codex_auth::CODEX_BASE_URL,
                "gpt-6.3-astra",
                vec!["_default", "fast"],
            ),
        ] {
            let profile =
                OpenAiModelProfile::from_provider_config(&json!({"base_url":base})).unwrap();
            let descriptors = options(&profile, model);
            assert_eq!(
                descriptors
                    .iter()
                    .flat_map(|d| d.choices.iter().map(|c| c.value.as_str()))
                    .collect::<Vec<_>>(),
                modes
            );
            for option in descriptors.iter().flat_map(|d| &d.choices) {
                let name = match option.value.as_str() {
                    PROFILE if profile.subscription => "default",
                    PROFILE => "auto",
                    "fast" if profile.subscription => "priority",
                    value => value,
                };
                assert_eq!(option.name, name);
            }
            let mut req = CanonicalModelRequest::new(ModelRef::new("test", model), vec![]);
            assert_eq!(resolve(&profile, &req).unwrap(), None);
            for mode in modes {
                req.metadata = json!({(MODEL_SESSION_OPTIONS_KEY):{(KEY):mode}});
                let tier = resolve(&profile, &req).unwrap();
                assert_eq!(
                    tier,
                    match mode {
                        PROFILE => None,
                        "fast" if profile.subscription => Some("priority"),
                        _ => Some(mode),
                    }
                );
            }
            req.metadata = json!({(MODEL_SESSION_OPTIONS_KEY):{(KEY):"flex"}});
            assert_eq!(resolve(&profile, &req).is_ok(), model == "o3");
        }
    }
}

#[cfg(test)]
#[test]
fn tier_wire_formats_use_the_profile_only_without_a_chat_override() {
    use super::{OpenAiPromptCacheConfig, request};
    use crate::domain::ModelRef;
    use serde_json::json;
    let mut req = CanonicalModelRequest::new(ModelRef::new("test", "gpt-6.3-astra"), vec![]);
    for (base, wire) in [
        ("https://api.openai.com/v1", "fast"),
        (crate::adapters::codex_auth::CODEX_BASE_URL, "priority"),
    ] {
        let profile = OpenAiModelProfile::from_provider_config(
            &json!({"base_url":base,"service_tier":"fast"}),
        )
        .unwrap();
        let cache = OpenAiPromptCacheConfig::default();
        let descriptor = options(&profile, "gpt-6.3-astra");
        assert_eq!(descriptor[0].choices[0].name, wire);
        for mode in [PROFILE, "default", "fast", "flex"] {
            req.metadata = json!({(MODEL_SESSION_OPTIONS_KEY):{(KEY):mode}});
            let body = request::encode_request(&mut req, &cache, &profile, true);
            if mode == "flex" {
                assert!(body.is_err());
                continue;
            }
            let expected = if mode == "default" {
                (!profile.subscription).then_some("default")
            } else {
                Some(wire)
            };
            assert_eq!(body.unwrap()[KEY].as_str(), expected);
        }
    }
    let custom = OpenAiModelProfile::from_provider_config(
        &json!({"base_url":"https://custom.invalid","service_tier":"flex"}),
    )
    .unwrap();
    req.metadata = json!({});
    assert_eq!(resolve(&custom, &req).unwrap(), Some("flex"));
}
