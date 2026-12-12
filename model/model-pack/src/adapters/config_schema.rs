//! Provider configuration presentation stays with the HTTP implementations.
use super::openai::{REQUEST_MAX_RETRIES, STREAM_IDLE_TIMEOUT_MS};
use proteus_contracts::domain::{
    ConfigField as Field, ConfigValueSchema as Kind, ModuleConfigSchema,
};
use serde_json::Value;

mod sections;

pub fn config_schema(config: &Value) -> ModuleConfigSchema {
    let implementation = config
        .get("implementation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let implementations = [
        ("openai", "OpenAI API"),
        ("openai_compatible", "OpenAI-совместимый API"),
        ("openai_codex", "Подписка ChatGPT"),
        ("anthropic", "Anthropic API"),
        ("opencode_go", "OpenCode Go (Rust)"),
        ("fake", "Тестовая модель"),
    ];
    let selector = Field::new(
        "implementation",
        "Способ подключения",
        "После сохранения проверьте параметры нового подключения. Настройки прежнего подключения останутся в профиле.",
        Kind::choices(&implementations),
    )
    .required();
    let mut fields = vec![
        if implementations.iter().any(|(id, _)| *id == implementation) {
            selector.advanced()
        } else {
            selector
        },
    ];
    if implementation == "opencode_go" {
        fields.push(
            Field::new(
                "api_key",
                "Ключ API",
                "Заданный здесь ключ хранится в профиле и имеет приоритет перед ключом OpenCode.",
                Kind::String {
                    multiline: false,
                    secret: true,
                },
            )
            .advanced(),
        );
        fields.push(
            Field::new(
                "database_path",
                "База OpenCode",
                "Путь к SQLite-базе сохранённых ключей OpenCode.",
                Kind::text(),
            )
            .advanced(),
        );
        return sections::group(fields, config);
    }
    if implementation == "fake" {
        fields.push(
            Field::new(
                "stream_delay_ms",
                "Задержка ответа",
                "Задержка между фрагментами тестового ответа.",
                Kind::integer(0),
            )
            .unit("мс"),
        );
        return sections::group(fields, config);
    }
    let codex = implementation == "openai_codex";
    let anthropic = implementation == "anthropic";
    if !codex && !anthropic {
        for (key, title, description) in [
            (
                "user_agent",
                "Имя клиента HTTP",
                "User-Agent, которым это подключение представляется API-серверу.",
            ),
            (
                "session_header",
                "Заголовок сессии",
                "Имя HTTP-заголовка для идентификатора текущей сессии. При включении запрос должен иметь client_metadata.session_id; общее значение из настроек не используется.",
            ),
        ] {
            fields.push(Field::new(key, title, description, Kind::text()).advanced());
        }
    }
    let base_url = Field::new(
        "base_url",
        "Адрес сервера",
        "Базовый адрес API для этого подключения; не определяет выбранную модель.",
        Kind::text(),
    )
    .with_default(if codex {
        super::codex_auth::CODEX_BASE_URL
    } else if anthropic {
        super::anthropic::ANTHROPIC_BASE_URL
    } else {
        super::openai::OPENAI_BASE_URL
    });
    fields.push(if implementation == "openai_compatible" {
        base_url
    } else {
        base_url.advanced()
    });
    if codex {
        fields.push(
            Field::new(
                "auth_file",
                "Файл авторизации",
                "Без явного пути используется стандартное хранилище авторизации Proteus.",
                Kind::text(),
            )
            .advanced(),
        );
        fields.push(
            Field::new(
                "quota_url",
                "Адрес лимитов",
                "Адрес API расхода подписки.",
                Kind::text(),
            )
            .advanced(),
        );
        fields.push(
            Field::new(
                "client_version",
                "Версия клиента для каталога",
                "Версия в запросе каталога моделей Codex. Влияет на доступные записи каталога; не меняет установленный клиент и выбранную модель.",
                Kind::text(),
            )
            .with_default(super::codex_auth::CODEX_CLIENT_VERSION)
            .advanced(),
        );
        fields.push(
            Field::new(
                "oauth_issuer",
                "Сервер авторизации",
                "Без явного значения используется стандартный сервер авторизации.",
                Kind::text(),
            )
            .advanced(),
        );
    } else {
        fields.push(
            Field::new(
                "api_key_env",
                "Переменная с ключом",
                "Имя переменной окружения процесса модуля. Используется, если не заданы явный ключ API или файл с ключом.",
                Kind::text(),
            )
            .with_default(if anthropic {
                "ANTHROPIC_API_KEY"
            } else {
                "OPENAI_API_KEY"
            })
            .advanced(),
        );
        fields.push(
            Field::new(
                "api_key_file",
                "Файл с ключом",
                "JSON-файл с ключом API.",
                Kind::text(),
            )
            .advanced(),
        );
        fields.push(
            Field::new(
                "api_key_json_key",
                "Поле ключа в JSON",
                "Имя поля в файле с ключом.",
                Kind::text(),
            )
            .with_default("api_key")
            .advanced(),
        );
        fields.push(
            Field::new(
                "api_key",
                "Ключ API",
                "Если пусто — используется файл ключа или переменная окружения. Явное значение имеет приоритет и хранится в конфиге Proteus.",
                Kind::String {
                    multiline: false,
                    secret: true,
                },
            ),
        );
        for (key, title) in [
            ("base_url_file", "Файл с адресом сервера"),
            ("base_url_env", "Переменная с адресом сервера"),
            ("base_url_json_key", "Поле адреса в JSON"),
        ] {
            fields.push(
                Field::new(
                    key,
                    title,
                    "Используется при отсутствии явного base_url.",
                    Kind::text(),
                )
                .advanced(),
            );
        }
    }
    fields.push(
        Field::new(
            "prompt_cache",
            "Подсказки кэширования",
            "Передавать провайдеру подсказки кэширования входного контекста. Попадание определяет сервер; это не локальное хранение готовых ответов, и включение не гарантирует cache hit.",
            Kind::Boolean {},
        )
        .with_default(!anthropic || super::anthropic::prompt_cache_default(config))
        .advanced(),
    );
    if anthropic {
        fields.push(
            Field::new(
                "auth",
                "Авторизация",
                "Заголовок для передачи ключа.",
                Kind::choices(&[("x-api-key", "X-API-Key"), ("bearer", "Bearer")]),
            )
            .with_default("x-api-key")
            .advanced(),
        );
        fields.push(
            Field::new(
                "api_version",
                "Версия API",
                "Версия протокола Anthropic.",
                Kind::text(),
            )
            .with_default("2023-06-01")
            .advanced(),
        );
        fields.push(
            Field::new(
                "prompt_cache_ttl",
                "Время хранения кэша",
                "Без явного значения срок выбирает провайдер.",
                Kind::text(),
            )
            .advanced(),
        );
    } else {
        fields.push(
            Field::new(
                "max_input_tokens",
                "Бюджет входного контекста",
                "Локальный предел входных токенов, объявляемый адаптером. Используется для бюджета контекста в Proteus; не увеличивает окно модели на сервере. Без значения адаптер не объявляет свой предел.",
                Kind::Integer {
                    minimum: Some(1),
                    maximum: Some(u32::MAX as i64),
                },
            )
            .unit("токенов")
            .advanced(),
        );
        fields.push(Field::new(REQUEST_MAX_RETRIES.key,"Повторы запроса","Повторы при транспортных ошибках и HTTP 5xx; значения выше 100 ограничиваются сотней.",Kind::integer(0)).with_default(REQUEST_MAX_RETRIES.default).advanced());
        fields.push(
            Field::new(
                STREAM_IDLE_TIMEOUT_MS.key,
                "Ожидание фрагмента",
                "Срок ожидания следующего события ответа.",
                Kind::integer(0),
            )
            .with_default(STREAM_IDLE_TIMEOUT_MS.default)
            .unit("мс")
            .advanced(),
        );
        fields.push(
            Field::new(
                "http1_only",
                "Только HTTP/1.1",
                "Ограничить протокол соединения с сервером.",
                Kind::Boolean {},
            )
            .with_default(false)
            .advanced(),
        );
        if !codex {
            fields.push(
                Field::new(
                    "stream_error_fallback",
                    "Повтор после ошибки потока",
                    "Диагностический режим: повторить полный запрос после ошибки SSE.",
                    Kind::Boolean {},
                )
                .with_default(false)
                .advanced(),
            );
        }
        fields.push(
            Field::new(
                "prompt_cache_key",
                "Ключ кэша",
                if codex {
                    "Ключ маршрутизации кэша. Если настройка отсутствует, используется ключ из запроса, когда он есть. Пустая или пробельная строка недопустима. Совпадение ключа не гарантирует попадание в кэш."
                } else {
                    "Ключ маршрутизации кэша. Если настройка отсутствует или содержит пустую или пробельную строку, используется ключ из запроса, когда он есть. Совпадение ключа не гарантирует попадание в кэш."
                },
                Kind::text(),
            )
            .advanced(),
        );
        if !codex {
            fields.push(
                Field::new(
                    "prompt_cache_retention",
                    "Хранение кэша",
                    "Значение, передаваемое провайдеру.",
                    Kind::text(),
                )
                .advanced(),
            );
        }
        let capabilities = config.get("capabilities").unwrap_or(&Value::Null);
        let mut nested: Vec<_> = [
            (
                "supports_image_input",
                "Изображения",
                "Разрешить адаптеру передавать изображения во входном запросе.",
            ),
            (
                "supports_parallel_tool_calls",
                "Параллельные инструменты",
                "Разрешить параметр параллельных вызовов инструментов в запросе.",
            ),
            (
                "supports_freeform_tools",
                "Инструменты с текстовым вводом",
                "Разрешить описание инструментов со свободным текстовым вводом вместо JSON.",
            ),
            (
                "supports_json_schema",
                "Структурированный ответ",
                "Разрешить формат структурированного ответа по JSON Schema.",
            ),
            (
                "supports_reasoning_config",
                "Настройка рассуждений",
                "Разрешить передачу параметров рассуждений в запросе.",
            ),
            (
                "supports_compaction",
                "Серверное сжатие контекста",
                "Сервер возвращает зашифрованное состояние для продолжения разговора. Включайте только для поддерживающего этот протокол сервера.",
            ),
            (
                "support_verbosity",
                "Настройка подробности",
                "Разрешить передачу verbosity и default_verbosity провайдеру.",
            ),
        ]
        .into_iter()
        .map(|(key, title, description)| {
            // Invalid explicit settings have no presentable default, never a fallback.
            let default = match super::openai::configured_capability_bool(config, capabilities, key) {
                Ok(Some(value)) => Some(Value::Bool(value)),
                Ok(None) => Some(Value::Bool(
                    key == "supports_compaction"
                        && (codex || super::openai::default_compaction_support(config)),
                )),
                Err(_) => None,
            };
            with_presentable_default(Field::new(key, title, description, Kind::Boolean {}), default)
        })
        .collect();
        let hosted_tool_choices = [
            ("web_search", "Поиск в интернете"),
            ("file_search", "Поиск в файлах"),
        ];
        let hosted_default = match capabilities.get("hosted_tools") {
            None => Some(Value::Array(Vec::new())),
            Some(value) => value
                .as_array()
                .filter(|values| super::openai::checked_supported_kinds(values, |_| ()).is_ok())
                .cloned()
                .map(Value::Array),
        };
        nested.push(with_presentable_default(
            Field::new(
                "hosted_tools",
                "Поддерживаемые инструменты провайдера",
                "Вручную объявленные семейства инструментов. Их параметры задаются отдельно в разделе инструментов провайдера; доступность на сервере автоматически не проверяется.",
                Kind::Array {
                    items: Box::new(Kind::choices(&hosted_tool_choices)),
                },
            ),
            hosted_default,
        ));
        fields.push(
            Field::new(
                "capabilities",
                "Разрешения адаптера",
                "Ручные настройки формата запросов адаптера. Это не автоматически определённые способности выбранной модели: включайте только параметры, которые принимает ваш сервер и модель.",
                Kind::Object { fields: nested },
            )
            .advanced(),
        );
        for (key, title) in [
            ("verbosity", "Подробность ответа"),
            ("default_verbosity", "Подробность по умолчанию"),
        ] {
            fields.push(
                Field::new(
                    key,
                    title,
                    "Требует разрешения адаптера «Настройка подробности». Явная подробность ответа имеет приоритет над подробностью по умолчанию.",
                    Kind::choices(&[
                        ("low", "Кратко"),
                        ("medium", "Обычно"),
                        ("high", "Подробно"),
                    ]),
                )
                .advanced(),
            );
        }
        fields.push(
            Field::new(
                "service_tier",
                "Уровень обслуживания",
                "Значение, передаваемое провайдеру.",
                Kind::text(),
            )
            .advanced(),
        );
        fields.push(
            Field::new(
                "client_metadata",
                "Метаданные клиента",
                "Объект с произвольными строковыми значениями.",
                Kind::Json {},
            )
            .with_default(serde_json::json!({}))
            .advanced(),
        );
        fields.push(Field::new("hosted_tools", "Инструменты провайдера", "Для включения инструмента задайте его параметры и соответствующую возможность модели.", Kind::Object { fields: vec![
            Field::new("max_tool_calls", "Число вызовов", "Общий максимум вызовов инструментов провайдера за запрос.", Kind::Integer { minimum: Some(1), maximum: Some(u32::MAX as i64) }),
            Field::new("web_search", "Поиск в интернете", "Настройки поиска на стороне провайдера.", Kind::Object { fields: vec![
                Field::new("search_context_size", "Объём поиска", "Размер поискового контекста.", Kind::choices(&[("low","Небольшой"),("medium","Обычный"),("high","Большой")])),
                Field::new("allowed_domains", "Разрешённые домены", "Ограничить поиск этими доменами.", Kind::strings()).with_default(serde_json::json!([])),
                Field::new("blocked_domains", "Исключённые домены", "Домены, которые поиск должен пропустить.", Kind::strings()).with_default(serde_json::json!([])),
                Field::new("external_web_access", "Внешний интернет", "Разрешить обращение к актуальным интернет-источникам.", Kind::Boolean {}),
                Field::new("include_sources", "Показывать источники", "Включать сведения об источниках в ответ.", Kind::Boolean {}).with_default(false),
            ] }),
            Field::new("file_search", "Поиск в файлах", "Настройки поиска в хранилищах провайдера.", Kind::Object { fields: vec![
                Field::new("vector_store_ids", "Хранилища", "Идентификаторы vector stores, по которым выполняется поиск.", Kind::strings()).required(),
                Field::new("max_num_results", "Число результатов", "Максимум найденных фрагментов.", Kind::Integer { minimum: Some(1), maximum: Some(u32::MAX as i64) }),
                Field::new("include_results", "Включать результаты", "Возвращать найденные фрагменты в ответе.", Kind::Boolean {}).with_default(false),
            ] }),
        ] }).advanced());
    }
    sections::group(fields, config)
}

// A rejected presentation default neither rewrites the file nor makes an
// invalid explicit value fall through to another configured or default value.
fn with_presentable_default(mut field: Field, default: Option<Value>) -> Field {
    if default.is_none() {
        field.description.push_str(
            " Сохранённое значение некорректно. Исходное значение осталось в конфигурации.",
        );
    }
    field.default = default;
    field
}

#[cfg(test)]
mod tests;
