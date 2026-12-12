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
        ("opencode_go", "OpenCode Go"),
        ("fake", "Тестовая модель"),
    ];
    let Some(&identity) = implementations
        .iter()
        .find(|(key, _)| *key == implementation)
    else {
        // Only an incomplete binding needs the initial choice. Its credentials
        // and endpoints belong to the adapter selected after saving.
        return ModuleConfigSchema {
            fields: vec![
                Field::new(
                    "implementation",
                    "Способ подключения",
                    "Выберите тип подключения и сохраните профиль.",
                    Kind::choices(&implementations),
                )
                .required(),
            ],
        };
    };
    // A fixed choice gives the card its label without offering a switch
    // that would reinterpret the rest of the saved configuration.
    let identity = Field::new(
        "implementation",
        "Тип подключения",
        "",
        Kind::choices(&[identity]),
    )
    .required()
    .advanced()
    .with_default(implementation);
    let mut fields = vec![identity];
    match implementation {
        "openai_codex" => {} // Login is supplied by the package's auth action.
        "openai" | "anthropic" | "opencode_go" => fields.push(api_key(implementation)),
        "openai_compatible" => return custom_server(config, fields),
        "fake" => fields.push(
            Field::new(
                "stream_delay_ms",
                "Задержка ответа",
                "Задержка между фрагментами тестового ответа.",
                Kind::integer(0),
            )
            .unit("мс"),
        ),
        _ => unreachable!("all declared adapters have a form"),
    }
    ModuleConfigSchema { fields }
}

fn api_key(implementation: &str) -> Field {
    let hint = match implementation {
        "opencode_go" => "Необязательно. Без этого ключа используется авторизация OpenCode.",
        "anthropic" => "Без явного ключа используется файл ключа или ANTHROPIC_API_KEY.",
        _ => "Без явного ключа используется файл ключа или OPENAI_API_KEY.",
    };
    Field::new(
        "api_key",
        "Ключ API",
        &format!("{hint} Введённый ключ сохранится в профиле."),
        Kind::String {
            multiline: false,
            secret: true,
        },
    )
}

/// Only a user-defined Responses endpoint exposes transport, compatibility,
/// credential sources and cache overrides. The adapter still reads all keys
/// already present in a profile, including ones absent from this form.
fn custom_server(config: &Value, mut fields: Vec<Field>) -> ModuleConfigSchema {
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
    let base_url = Field::new(
        "base_url",
        "Адрес сервера",
        "Базовый адрес API для этого подключения; не определяет выбранную модель.",
        Kind::text(),
    )
    .with_default(super::openai::OPENAI_BASE_URL);
    fields.push(base_url);
    fields.push(
        Field::new(
            "api_key_env",
            "Переменная с ключом",
            "Используется, если не заданы явный ключ API или файл с ключом.",
            Kind::text(),
        )
        .with_default("OPENAI_API_KEY")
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
    fields.push(api_key("openai_compatible"));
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
    fields.push(
        Field::new(
            "prompt_cache",
            "Подсказки кэширования",
            "Передавать провайдеру подсказки кэширования входного контекста. Попадание определяет сервер; это не локальное хранение готовых ответов, и включение не гарантирует cache hit.",
            Kind::Boolean {},
        )
        .with_default(true)
        .advanced(),
    );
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
    fields.push(
        Field::new(
            REQUEST_MAX_RETRIES.key,
            "Повторы запроса",
            "Повторы при транспортных ошибках и HTTP 5xx; значения выше 100 ограничиваются сотней.",
            Kind::integer(0),
        )
        .with_default(REQUEST_MAX_RETRIES.default)
        .advanced(),
    );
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
    fields.push(
        Field::new(
            "prompt_cache_key",
            "Ключ кэша",
            "При пустом значении используется ключ из запроса, когда он есть. Совпадение ключа не гарантирует попадание в кэш.",
            Kind::text(),
        )
        .advanced(),
    );
    fields.push(
        Field::new(
            "prompt_cache_retention",
            "Хранение кэша",
            "Значение, передаваемое провайдеру.",
            Kind::text(),
        )
        .advanced(),
    );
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
                        && super::openai::default_compaction_support(config),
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
    fields.push(
        Field::new(
            "hosted_tools",
            "Инструменты провайдера",
            "Для включения инструмента задайте его параметры и соответствующую возможность модели.",
            Kind::Object {
                fields: vec![
                    Field::new(
                        "max_tool_calls",
                        "Число вызовов",
                        "Общий максимум вызовов инструментов провайдера за запрос.",
                        Kind::Integer {
                            minimum: Some(1),
                            maximum: Some(u32::MAX as i64),
                        },
                    ),
                    Field::new(
                        "web_search",
                        "Поиск в интернете",
                        "Настройки поиска на стороне провайдера.",
                        Kind::Object {
                            fields: vec![
                                Field::new(
                                    "search_context_size",
                                    "Объём поиска",
                                    "Размер поискового контекста.",
                                    Kind::choices(&[
                                        ("low", "Небольшой"),
                                        ("medium", "Обычный"),
                                        ("high", "Большой"),
                                    ]),
                                ),
                                Field::new(
                                    "allowed_domains",
                                    "Разрешённые домены",
                                    "Ограничить поиск этими доменами.",
                                    Kind::strings(),
                                )
                                .with_default(serde_json::json!([])),
                                Field::new(
                                    "blocked_domains",
                                    "Исключённые домены",
                                    "Домены, которые поиск должен пропустить.",
                                    Kind::strings(),
                                )
                                .with_default(serde_json::json!([])),
                                Field::new(
                                    "external_web_access",
                                    "Внешний интернет",
                                    "Разрешить обращение к актуальным интернет-источникам.",
                                    Kind::Boolean {},
                                ),
                                Field::new(
                                    "include_sources",
                                    "Показывать источники",
                                    "Включать сведения об источниках в ответ.",
                                    Kind::Boolean {},
                                )
                                .with_default(false),
                            ],
                        },
                    ),
                    Field::new(
                        "file_search",
                        "Поиск в файлах",
                        "Настройки поиска в хранилищах провайдера.",
                        Kind::Object {
                            fields: vec![
                                Field::new(
                                    "vector_store_ids",
                                    "Хранилища",
                                    "Идентификаторы vector stores, по которым выполняется поиск.",
                                    Kind::strings(),
                                )
                                .required(),
                                Field::new(
                                    "max_num_results",
                                    "Число результатов",
                                    "Максимум найденных фрагментов.",
                                    Kind::Integer {
                                        minimum: Some(1),
                                        maximum: Some(u32::MAX as i64),
                                    },
                                ),
                                Field::new(
                                    "include_results",
                                    "Включать результаты",
                                    "Возвращать найденные фрагменты в ответе.",
                                    Kind::Boolean {},
                                )
                                .with_default(false),
                            ],
                        },
                    ),
                ],
            },
        )
        .advanced(),
    );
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
