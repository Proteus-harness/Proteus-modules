use super::{Field, Kind, config_schema};
use serde_json::{Value, json};

const CAPABILITY_KEYS: [&str; 7] = [
    "supports_image_input",
    "supports_parallel_tool_calls",
    "supports_freeform_tools",
    "supports_json_schema",
    "supports_reasoning_config",
    "support_verbosity",
    "supports_compaction",
];

fn schema_fields(config: &Value) -> Vec<Field> {
    config_schema(config).fields
}

fn capability_fields(fields: &[Field]) -> &[Field] {
    let group = fields
        .iter()
        .find(|field| field.key == "capabilities")
        .unwrap();
    assert!(group.advanced);
    let Kind::Object { fields } = &group.value else {
        panic!("capabilities should remain an object");
    };
    fields
}

fn field<'a>(fields: &'a [Field], key: &str) -> &'a Field {
    fields.iter().find(|field| field.key == key).unwrap()
}

#[test]
fn nested_capabilities_show_the_effective_existing_values_without_flat_duplicates() {
    for implementation in ["openai", "openai_compatible", "openai_codex"] {
        let mut config = json!({"implementation": implementation, "capabilities": {}});
        for (index, key) in CAPABILITY_KEYS.into_iter().enumerate() {
            config[key] = json!(index % 2 == 0);
            config["capabilities"][key] = json!(index % 2 != 0);
        }
        let original = config.clone();
        let fields = schema_fields(&config);
        let nested = capability_fields(&fields);
        for (index, key) in CAPABILITY_KEYS.into_iter().enumerate() {
            assert!(fields.iter().all(|field| field.key != key));
            assert_eq!(field(nested, key).default, Some(json!(index % 2 != 0)));
        }
        assert_eq!(
            config, original,
            "presentation must not rewrite stored config"
        );
    }
}

#[test]
fn flat_capability_values_remain_visible_as_nested_defaults_until_overridden() {
    let mut config = json!({"implementation": "openai_codex", "capabilities": {}});
    for key in CAPABILITY_KEYS {
        config[key] = json!(true);
    }
    let fields = schema_fields(&config);
    for key in CAPABILITY_KEYS {
        assert_eq!(
            field(capability_fields(&fields), key).default,
            Some(json!(true))
        );
    }
    let defaults = schema_fields(&json!({"implementation":"openai_codex"}));
    for key in CAPABILITY_KEYS {
        assert_eq!(
            field(capability_fields(&defaults), key).default,
            Some(json!(key == "supports_compaction"))
        );
    }
}

#[test]
fn invalid_config_values_do_not_break_the_schema_or_use_a_flat_fallback() {
    for config in [
        json!({
            "implementation": "openai_codex",
            "supports_image_input": true,
            "capabilities": {"supports_image_input": "invalid", "hosted_tools": ["unknown"]}
        }),
        json!({
            "implementation": "openai_compatible",
            "supports_image_input": "not a boolean",
            "capabilities": {"hosted_tools": {"web_search": true}}
        }),
    ] {
        let original = config.clone();
        let schema = config_schema(&config);
        let on_wire: super::ModuleConfigSchema =
            serde_json::from_value(serde_json::to_value(&schema).unwrap()).unwrap();
        on_wire.validate().unwrap();
        schema.validate().unwrap();
        let nested = capability_fields(&schema.fields);
        for key in ["supports_image_input", "hosted_tools"] {
            let field = field(nested, key);
            assert_eq!(field.default, None);
            assert!(field.description.contains("некорректно"));
        }
        assert_eq!(config, original);
    }
}

#[test]
fn duplicate_hosted_tool_options_are_invalid_not_missing() {
    for implementation in ["openai", "openai_compatible", "openai_codex"] {
        let missing = schema_fields(&json!({"implementation": implementation}));
        assert_eq!(
            field(capability_fields(&missing), "hosted_tools").default,
            Some(json!([]))
        );

        for name in ["web_search", "file_search"] {
            let config = json!({
                "implementation": implementation,
                "capabilities": {"hosted_tools": [name, name], "supports_image_input": true}
            });
            let schema = config_schema(&config);
            schema.validate().unwrap();
            let nested = capability_fields(&schema.fields);
            let hosted = field(nested, "hosted_tools");
            assert_eq!(hosted.default, None);
            assert!(hosted.description.contains("некорректно"));
            assert_eq!(
                field(nested, "supports_image_input").default,
                Some(json!(true))
            );
        }
    }
}

#[test]
fn provider_rejects_invalid_capabilities_separately_from_the_form() {
    use crate::adapters::openai::OpenAiResponsesClient;

    for (capabilities, expected) in [
        (
            json!({"supports_image_input": "invalid"}),
            "openai capabilities.supports_image_input must be a boolean",
        ),
        (
            json!({"hosted_tools": ["unknown"]}),
            "openai capabilities.hosted_tools contains unsupported kind",
        ),
    ] {
        // These errors occur during config parsing, before building the HTTP
        // client. A literal address avoids consulting any environment data.
        let error = OpenAiResponsesClient::from_provider_config(json!({
            "base_url": "https://fixture.invalid/v1",
            "capabilities": capabilities,
        }))
        .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn hosted_tool_capabilities_and_tool_configuration_remain_distinct() {
    let config = json!({
        "implementation": "openai_codex",
        "capabilities": {"hosted_tools": ["web_search"]},
        "hosted_tools": {"web_search": {"include_sources": true}}
    });
    let original = config.clone();
    let fields = schema_fields(&config);
    assert_eq!(
        field(capability_fields(&fields), "hosted_tools").default,
        Some(json!(["web_search"]))
    );
    assert!(matches!(
        field(&fields, "hosted_tools").value,
        Kind::Object { .. }
    ));
    assert_eq!(config, original);

    // A top-level array is not an accepted capability fallback: the runtime
    // interprets that key exclusively as the hosted-tool settings object.
    let no_nested =
        schema_fields(&json!({"implementation": "openai", "hosted_tools": ["file_search"]}));
    assert_eq!(
        field(capability_fields(&no_nested), "hosted_tools").default,
        Some(json!([]))
    );
}

#[test]
fn prompt_cache_fallback_respects_only_the_providers_own_legacy_setting() {
    for (implementation, expected) in [("anthropic", false), ("openai", true)] {
        let config = json!({"implementation": implementation, "prompt_caching": false});
        let fields = schema_fields(&config);
        assert_eq!(
            field(&fields, "prompt_cache").default,
            Some(json!(expected))
        );
        assert!(fields.iter().all(|field| field.key != "prompt_caching"));
    }
}

#[test]
fn cache_key_help_distinguishes_omission_from_explicit_blank() {
    for implementation in ["openai", "openai_compatible", "openai_codex"] {
        let fields = schema_fields(&json!({"implementation": implementation}));
        let key = field(&fields, "prompt_cache_key");
        assert!(key.default.is_none());
        assert!(key.description.contains("ключ из запроса, когда он есть"));
        assert_eq!(
            key.description.contains("строка недопустима"),
            implementation == "openai_codex"
        );
    }
}

#[test]
fn technical_transport_authentication_and_cache_metadata_stay_advanced() {
    for implementation in ["openai", "openai_compatible", "openai_codex", "anthropic"] {
        let fields = schema_fields(&json!({"implementation":implementation}));
        for key in [
            "base_url",
            "auth",
            "auth_file",
            "implementation",
            "prompt_cache",
            "prompt_cache_key",
            "client_metadata",
            "request_max_retries",
            "http1_only",
        ] {
            if let Some(field) = fields.iter().find(|field| field.key == key) {
                assert_eq!(
                    field.advanced,
                    !(implementation == "openai_compatible" && key == "base_url"),
                    "{implementation}.{key} should follow its connection role"
                );
            }
        }
        if implementation == "anthropic" {
            assert!(fields.iter().all(|field| field.key != "capabilities"));
        }
    }
}

#[test]
fn provider_sections_keep_paths_defaults_and_authentication_metadata() {
    let selector = schema_fields(&json!({}));
    let Kind::Enum { options } = &field(&selector, "implementation").value else {
        panic!("implementation must offer provider choices");
    };
    assert!(!options.is_empty());
    for option in options {
        let implementation = option.value.as_str().expect("string provider id");
        let config = json!({"implementation": implementation});
        let original = config.clone();
        let schema = config_schema(&config);
        schema.validate().unwrap();
        for item in &schema.fields {
            assert!(
                item.section.is_some(),
                "{implementation}.{} is ungrouped",
                item.key
            );
        }
        assert_eq!(
            field(&schema.fields, "implementation")
                .section
                .as_ref()
                .unwrap()
                .id,
            "connection"
        );
        if implementation == "fake" {
            assert_eq!(
                field(&schema.fields, "stream_delay_ms")
                    .section
                    .as_ref()
                    .unwrap()
                    .id,
                "response"
            );
        }
        if implementation == "opencode_go" {
            let db = field(&schema.fields, "database_path");
            assert!(db.advanced);
            assert_eq!(db.section.as_ref().unwrap().id, "authentication");
        }
        if matches!(
            implementation,
            "openai" | "openai_compatible" | "openai_codex" | "anthropic"
        ) {
            let auth = if implementation == "openai_codex" {
                "auth_file"
            } else {
                "api_key"
            };
            assert_eq!(
                field(&schema.fields, auth).advanced,
                implementation == "openai_codex"
            );
            if implementation != "openai_codex" {
                assert!(matches!(
                    field(&schema.fields, "api_key").value,
                    Kind::String { secret: true, .. }
                ));
                assert!(field(&schema.fields, "api_key_env").advanced);
                assert!(field(&schema.fields, "api_key_file").advanced);
            }
            assert_eq!(
                field(&schema.fields, auth).section.as_ref().unwrap().id,
                "authentication"
            );
            assert_eq!(
                field(&schema.fields, "prompt_cache").default,
                Some(json!(true))
            );
            assert_eq!(
                field(&schema.fields, "prompt_cache")
                    .section
                    .as_ref()
                    .unwrap()
                    .id,
                "cache"
            );
            assert_eq!(
                field(&schema.fields, "base_url").advanced,
                implementation != "openai_compatible"
            );
        }
        if matches!(
            implementation,
            "openai" | "openai_compatible" | "openai_codex"
        ) {
            assert_eq!(
                field(&schema.fields, "max_input_tokens")
                    .section
                    .as_ref()
                    .unwrap()
                    .id,
                "response"
            );
            assert_eq!(
                field(&schema.fields, "capabilities")
                    .section
                    .as_ref()
                    .unwrap()
                    .id,
                "api_compatibility"
            );
            assert_eq!(
                field(&schema.fields, "request_max_retries").default,
                Some(json!(4))
            );
            assert_eq!(
                field(&schema.fields, "request_max_retries")
                    .section
                    .as_ref()
                    .unwrap()
                    .id,
                "network"
            );
        }
        assert_eq!(config, original);
    }
}
#[test]
fn creation_presets_have_valid_forms_and_leave_credentials_to_the_user() {
    let presets: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../components/model-pack-module/model-connections.json"
    ))
    .unwrap();
    for preset in presets.as_array().unwrap() {
        let config = &preset["module_config"];
        let schema = config_schema(config);
        schema.validate().unwrap();
        assert!(config.get("api_key").is_none());
        let implementation = config["implementation"].as_str().unwrap();
        let primary: Vec<_> = schema
            .fields
            .iter()
            .filter(|field| !field.advanced)
            .map(|field| field.key.as_str())
            .collect();
        let expected: &[&str] = match implementation {
            "openai" | "anthropic" => &["api_key"],
            "openai_compatible" => &["base_url", "api_key"],
            "openai_codex" => {
                let key = preset["auth"]["credential_file_key"].as_str().unwrap();
                assert!(field(&schema.fields, key).advanced);
                &[]
            }
            "opencode_go" => {
                assert!(matches!(
                    field(&schema.fields, "api_key").value,
                    Kind::String { secret: true, .. }
                ));
                &[]
            }
            _ => panic!("unexpected preset {implementation}"),
        };
        assert_eq!(primary, expected, "{implementation}");
        assert!(
            preset["env_allowlist"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "HOME")
        );
    }
}

#[test]
fn unknown_or_missing_provider_keeps_its_required_selector_visible() {
    for config in [json!({}), json!({"implementation": "unavailable"})] {
        let fields = schema_fields(&config);
        let selector = field(&fields, "implementation");
        assert!(selector.required && !selector.advanced);
    }
}

#[test]
fn configured_sources_are_visible_without_resolving_them_or_dropping_alternatives() {
    for (config, visible, alternatives) in [
        (
            json!({"implementation":"openai_codex", "auth_file":"/fixture/auth.json"}),
            vec!["auth_file"],
            vec!["oauth_issuer", "prompt_cache"],
        ),
        (
            json!({"implementation":"opencode_go", "database_path":"/fixture/db"}),
            vec!["database_path"],
            vec!["api_key"],
        ),
        (
            json!({"implementation":"opencode_go", "api_key":"fixture", "database_path":"/fixture/db"}),
            vec!["api_key"],
            vec!["database_path"],
        ),
        (
            json!({"implementation":"openai_compatible", "api_key_file":"/fixture/key", "api_key_env":"FALLBACK", "base_url_env":"URL"}),
            vec!["base_url_env", "api_key_file"],
            vec!["api_key_env", "api_key", "base_url"],
        ),
        (
            json!({"implementation":"anthropic", "api_key_env":"CUSTOM", "base_url":"https://fixture.invalid", "prompt_cache":false}),
            vec!["base_url", "api_key_env"],
            vec!["api_key", "api_key_file", "prompt_cache"],
        ),
    ] {
        let original = config.clone();
        let schema = config_schema(&config);
        schema.validate().unwrap();
        let shown: Vec<_> = schema
            .fields
            .iter()
            .filter(|field| !field.advanced)
            .map(|field| field.key.as_str())
            .collect();
        assert_eq!(shown, visible);
        for key in alternatives {
            assert!(field(&schema.fields, key).advanced);
        }
        assert!(field(&schema.fields, "implementation").advanced);
        assert_eq!(config, original);
    }
}
