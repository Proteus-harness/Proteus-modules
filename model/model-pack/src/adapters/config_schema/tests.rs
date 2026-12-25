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
    let implementation = "openai_compatible";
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

#[test]
fn flat_capability_values_remain_visible_as_nested_defaults_until_overridden() {
    let mut config = json!({"implementation": "openai_compatible", "capabilities": {}});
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
    let defaults = schema_fields(&json!({"implementation":"openai_compatible"}));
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
            "implementation": "openai_compatible",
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
    let implementation = "openai_compatible";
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
        "implementation": "openai_compatible",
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
    let no_nested = schema_fields(
        &json!({"implementation": "openai_compatible", "hosted_tools": ["file_search"]}),
    );
    assert_eq!(
        field(capability_fields(&no_nested), "hosted_tools").default,
        Some(json!([]))
    );
}

#[test]
fn creation_templates_present_only_actions_the_user_can_change() {
    let templates: Value = serde_json::from_str(include_str!(
        "../../../../../components/model-pack-module/model-connections.json"
    ))
    .unwrap();
    for preset in templates.as_array().unwrap() {
        let config = &preset["module_config"];
        assert!(config.get("api_key").is_none());
        assert!(
            preset["env_allowlist"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "HOME")
        );
        let implementation = config["implementation"].as_str().unwrap();
        let schema = config_schema(config);
        schema.validate().unwrap();
        let fields = &schema.fields;
        let identity = field(fields, "implementation");
        let Kind::Enum { options } = &identity.value else {
            panic!("missing adapter name")
        };
        assert!(identity.required && identity.advanced);
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].value, config["implementation"]);
        assert_eq!(identity.default.as_ref(), Some(&options[0].value));
        let visible: Vec<_> = fields
            .iter()
            .filter(|f| !f.advanced)
            .map(|f| f.key.as_str())
            .collect();
        let expected: &[&str] = match implementation {
            "openai_codex" => {
                assert!(preset.get("auth").is_some());
                assert_eq!(fields.len(), 10);
                for name in [
                    "max_input_tokens",
                    "prompt_cache",
                    "prompt_cache_key",
                    "request_max_retries",
                    "stream_idle_timeout_ms",
                    "responses_websocket",
                ] {
                    assert!(field(fields, name).advanced);
                }
                assert_eq!(
                    field(fields, "responses_websocket").default,
                    Some(json!(true))
                );
                &[]
            }
            "openai" => {
                for key in [
                    "support_verbosity",
                    "verbosity",
                    "service_tier",
                    "prompt_cache_retention",
                    "responses_websocket",
                    "max_input_tokens",
                ] {
                    assert!(field(fields, key).advanced);
                }
                &["api_key"]
            }
            "anthropic" | "opencode_go" => {
                assert_eq!(fields.len(), 2);
                assert!(matches!(
                    field(fields, "api_key").value,
                    Kind::String { secret: true, .. }
                ));
                &["api_key"]
            }
            "openai_compatible" => &["base_url", "api_key"],
            _ => panic!("unknown template"),
        };
        assert_eq!(visible, expected, "{implementation}");
    }
}

#[test]
fn stored_overrides_do_not_turn_a_preset_into_a_custom_server() {
    for implementation in ["openai_codex", "opencode_go", "openai", "anthropic"] {
        let mut config = json!({"implementation":implementation});
        let fresh = config_schema(&config);
        for key in [
            "auth_file",
            "oauth_issuer",
            "base_url",
            "api_key",
            "api_key_file",
            "api_key_env",
            "database_path",
            "quota_url",
            "client_version",
            "service_tier",
            "prompt_cache_key",
        ] {
            config[key] = json!("private-override");
        }
        config["capabilities"] = json!({"supports_image_input":true});
        config["request_max_retries"] = json!(9);
        let original = config.clone();
        let schema = config_schema(&config);
        if implementation == "openai_codex" {
            assert_eq!(
                field(&schema.fields, "responses_websocket").default,
                Some(json!(false))
            );
            assert_eq!(schema.fields.len(), fresh.fields.len());
        } else {
            assert_eq!(schema, fresh);
        }
        let wire = serde_json::to_string(&schema).unwrap();
        assert!(!wire.contains("private-override"));
        assert_eq!(
            serde_json::from_str::<super::ModuleConfigSchema>(&wire).unwrap(),
            schema
        );
        assert_eq!(config, original);
    }
}

#[test]
fn an_unbound_provider_only_asks_for_its_implementation() {
    for config in [json!({}), json!({"implementation":"unknown"})] {
        let fields = schema_fields(&config);
        assert_eq!(fields.len(), 1);
        let selector = field(&fields, "implementation");
        assert!(selector.required && !selector.advanced && selector.default.is_none());
        assert!(matches!(&selector.value,Kind::Enum{options} if options.len()>1));
    }
    let fake = schema_fields(&json!({"implementation":"fake"}));
    assert_eq!(fake.len(), 2);
    assert!(!field(&fake, "stream_delay_ms").advanced);
}

#[test]
fn custom_server_keeps_active_key_and_address_sources_and_advanced_options() {
    let config = json!({"implementation":"openai_compatible", "api_key_file":"/fixture/key",
        "api_key_env":"FALLBACK", "base_url_env":"URL", "prompt_caching":false});
    let original = config.clone();
    let schema = config_schema(&config);
    schema.validate().unwrap();
    assert_eq!(config, original);
    let fields = &schema.fields;
    assert_eq!(
        fields
            .iter()
            .filter(|f| !f.advanced)
            .map(|f| f.key.as_str())
            .collect::<Vec<_>>(),
        ["base_url_env", "api_key_file"]
    );
    let mut sections: Vec<_> = fields
        .iter()
        .map(|f| f.section.as_ref().unwrap().id.as_str())
        .collect();
    sections.dedup();
    assert_eq!(
        sections,
        [
            "connection",
            "authentication",
            "cache",
            "response",
            "api_compatibility",
            "network"
        ]
    );
    for (key, section) in [
        ("implementation", "connection"),
        ("api_key", "authentication"),
        ("api_key_env", "authentication"),
        ("base_url", "connection"),
        ("request_max_retries", "network"),
        ("client_metadata", "network"),
        ("max_input_tokens", "response"),
        ("capabilities", "api_compatibility"),
        ("prompt_cache_key", "cache"),
        ("prompt_cache", "cache"),
    ] {
        let option = field(fields, key);
        assert!(option.advanced, "{key}");
        assert_eq!(option.section.as_ref().unwrap().id, section);
    }
    assert_eq!(field(fields, "prompt_cache").default, Some(json!(true)));
    assert_eq!(field(fields, "request_max_retries").default, Some(json!(5)));
    let key = field(fields, "prompt_cache_key");
    assert!(key.default.is_none() && key.description.contains("ключ из запроса, когда он есть"));
    assert!(matches!(
        field(fields, "api_key").value,
        Kind::String { secret: true, .. }
    ));
}

#[test]
fn provider_modes_do_not_turn_a_speed_up_on_or_offer_flex_to_subscription() {
    for (implementation, expected) in [
        ("openai_codex", &["default", "priority"][..]),
        (
            "openai",
            &["auto", "default", "fast", "ultrafast", "flex"][..],
        ),
    ] {
        let fields = schema_fields(&json!({"implementation":implementation}));
        let mode = field(&fields, "service_tier");
        assert!(mode.advanced && !mode.required && mode.default.is_none());
        let Kind::Enum { options } = &mode.value else {
            panic!()
        };
        assert_eq!(
            options
                .iter()
                .map(|o| o.value.as_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
    }
}
