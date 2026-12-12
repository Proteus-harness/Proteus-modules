//! Presentation groups do not add nesting to the provider's configuration.
use super::{Field, ModuleConfigSchema, Value};
use proteus_contracts::domain::ConfigSection;

struct Section {
    id: &'static str,
    title: &'static str,
    description: &'static str,
    keys: &'static [&'static str],
}

// Declaration order is display order. New sections need no separate rank rule.
const SECTIONS: &[Section] = &[
    Section {
        id: "connection",
        title: "Подключение",
        description: "После смены способа подключения сохраните профиль, чтобы обновить форму.",
        keys: &[
            "implementation",
            "base_url",
            "base_url_file",
            "base_url_env",
            "base_url_json_key",
        ],
    },
    Section {
        id: "authentication",
        title: "Авторизация",
        description: "Ключ из профиля имеет приоритет перед файлом, затем используется переменная окружения.",
        keys: &[
            "auth_file",
            "api_key_env",
            "api_key_file",
            "api_key_json_key",
            "api_key",
            "auth",
            "oauth_issuer",
            "database_path",
        ],
    },
    Section {
        id: "cache",
        title: "Кэширование",
        description: "Подсказки серверу для повторного использования входного контекста.",
        keys: &[
            "prompt_cache",
            "prompt_cache_key",
            "prompt_cache_retention",
            "prompt_cache_ttl",
        ],
    },
    Section {
        id: "response",
        title: "Ответ модели",
        description: "Локальный бюджет контекста и параметры ответа, принимаемые провайдером.",
        keys: &[
            "max_input_tokens",
            "verbosity",
            "default_verbosity",
            "service_tier",
            "stream_delay_ms",
        ],
    },
    Section {
        id: "api_compatibility",
        title: "Совместимость API",
        description: "Ручные разрешения формата запросов и инструменты сервера; возможности модели автоматически не проверяются.",
        keys: &["capabilities", "hosted_tools", "api_version"],
    },
    Section {
        id: "network",
        title: "Сеть и диагностика",
        description: "Транспорт, каталог моделей и технические параметры подключения.",
        keys: &[
            "quota_url",
            "client_version",
            "request_max_retries",
            "stream_idle_timeout_ms",
            "http1_only",
            "stream_error_fallback",
            "client_metadata",
            "user_agent",
            "session_header",
        ],
    },
];

// Surface the selected source, never its resolved value. Following the same
// precedence as the adapter avoids showing a default URL beside a file or env
// override. A different source remains selectable in the expanded form.
fn configured_source<'a>(config: &Value, keys: &[&'a str]) -> Option<&'a str> {
    keys.iter()
        .copied()
        .find(|key| config.get(*key).is_some_and(Value::is_string))
}

pub(super) fn group(mut fields: Vec<Field>, config: &Value) -> ModuleConfigSchema {
    let implementation = config.get("implementation").and_then(Value::as_str);
    let key_source = match implementation {
        Some("openai_codex") => configured_source(config, &["auth_file"]),
        Some("opencode_go") => configured_source(config, &["api_key", "database_path"]),
        _ => configured_source(config, &["api_key", "api_key_file", "api_key_env"])
            .or(Some("api_key")),
    };
    let address_source = if implementation == Some("openai_codex") {
        configured_source(config, &["base_url"])
    } else {
        configured_source(config, &["base_url", "base_url_file", "base_url_env"])
    };
    for field in &mut fields {
        match field.key.as_str() {
            "api_key" | "api_key_file" | "api_key_env" | "auth_file" | "database_path" => {
                field.advanced = key_source != Some(field.key.as_str());
            }
            "base_url" | "base_url_file" | "base_url_env" if address_source.is_some() => {
                field.advanced = address_source != Some(field.key.as_str());
            }
            _ => {}
        }
        if let Some(section) = SECTIONS
            .iter()
            .find(|s| s.keys.contains(&field.key.as_str()))
        {
            let description = match (section.id, implementation) {
                ("authentication", Some("openai_codex")) => {
                    "Войдите через браузер или укажите файл авторизации ChatGPT."
                }
                ("authentication", Some("opencode_go")) => {
                    "Без явного ключа используется ключ из базы OpenCode или переменной OPENCODE_API_KEY."
                }
                _ => section.description,
            };
            field.section = Some(ConfigSection {
                id: section.id.into(),
                title: section.title.into(),
                description: description.into(),
            });
        }
    }
    // Stable sort preserves field order within sections and among ungrouped fields.
    fields.sort_by_key(|field| {
        field
            .section
            .as_ref()
            .and_then(|section| SECTIONS.iter().position(|s| s.id == section.id))
            .unwrap_or(SECTIONS.len())
    });
    ModuleConfigSchema { fields }
}

#[cfg(test)]
#[test]
fn sections_do_not_shadow_each_other_or_claim_the_same_field() {
    use std::collections::HashSet;
    let mut ids = HashSet::new();
    let mut fields = HashSet::new();
    for section in SECTIONS {
        assert!(ids.insert(section.id), "duplicate section {}", section.id);
        for key in section.keys {
            assert!(fields.insert(key), "duplicate field {key}");
        }
    }
}
