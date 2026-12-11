//! Presentation groups do not add nesting to the provider's configuration.
use super::{Field, ModuleConfigSchema};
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
        description: "Провайдер и адрес его API. Именованные настройки моделей задаются отдельно.",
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
        description: "Если явный ключ пустой, используется файл ключа или окружение. Для подписки используется существующий файл авторизации. Создание записи не подтверждает авторизацию.",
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

pub(super) fn group(mut fields: Vec<Field>) -> ModuleConfigSchema {
    for field in &mut fields {
        if let Some(section) = SECTIONS
            .iter()
            .find(|s| s.keys.contains(&field.key.as_str()))
        {
            field.section = Some(ConfigSection {
                id: section.id.into(),
                title: section.title.into(),
                description: section.description.into(),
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
