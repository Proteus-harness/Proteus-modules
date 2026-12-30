//! Provider configuration presentation stays with the HTTP implementations.
use super::{
    openai::{REQUEST_MAX_RETRIES, STREAM_IDLE_TIMEOUT_MS},
    secrets::{API_KEY_SOURCE, BASE_URL_SOURCE},
};
use proteus_contracts::domain::{
    ConfigField as Field, ConfigValueSchema as Kind, ModuleConfigSchema,
};
use serde_json::Value;

const OPENAI_HINT: &str = "Без явного ключа используется файл ключа или OPENAI_API_KEY.";
const ANTHROPIC_HINT: &str = "Без явного ключа используется файл ключа или ANTHROPIC_API_KEY.";
const GO_HINT: &str = "Необязательно. Без этого ключа используется авторизация OpenCode.";

pub fn config_schema(config: &Value) -> ModuleConfigSchema {
    use super::Implementation;

    let implementation = config["implementation"].as_str().unwrap_or_default();
    let Some((title, selected)) = Implementation::find(implementation) else {
        // Only an incomplete binding needs the initial choice. Its credentials
        // and endpoints belong to the adapter selected after saving.
        return ModuleConfigSchema {
            fields: vec![
                Field::new(
                    "implementation",
                    "Способ подключения",
                    "Выберите тип подключения и сохраните профиль.",
                    Kind::choices(&Implementation::CHOICES.map(|(id, title, _)| (id, title))),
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
        Kind::choices(&[(implementation, title)]),
    )
    .required()
    .advanced()
    .with_default(implementation);
    let fields = match selected {
        Implementation::Compatible => return custom_server(config, identity),
        Implementation::Codex => {
            // Keep login, endpoints and secrets managed by the subscription.
            // Reuse the same constraints and section descriptions as Responses.
            let mut fields = vec![identity];
            add_cache_fields(&mut fields);
            let response = response_section();
            fields.push(response(context_budget()));
            let websocket = config
                .get("base_url")
                .and_then(Value::as_str)
                .is_none_or(|url| url == super::codex_auth::CODEX_BASE_URL);
            add_transport_fields(&mut fields, websocket);
            add_inference_options(&mut fields, true);
            fields
        }
        Implementation::OpenAi => {
            let mut fields = vec![identity, api_key(OPENAI_HINT)];
            add_cache_fields(&mut fields);
            fields.push(cache_section()(Field::new(
                "prompt_cache_retention",
                "Хранение кэша",
                "Только для совместимых моделей. Пустое поле сохраняет выбор провайдера.",
                Kind::text(),
            )));
            fields.push(response_section()(context_budget()));
            add_transport_fields(&mut fields, true);
            add_inference_options(&mut fields, false);
            fields
        }
        Implementation::Anthropic => vec![identity, api_key(ANTHROPIC_HINT)],
        Implementation::OpenCodeGo => vec![identity, api_key(GO_HINT)],
        Implementation::Fake => vec![
            identity,
            Field::new(
                "stream_delay_ms",
                "Задержка ответа",
                "Задержка между фрагментами тестового ответа.",
                Kind::integer(0),
            )
            .unit("мс"),
        ],
    };
    ModuleConfigSchema { fields }
}

/// Chat-specific choices come from the active model descriptor. This is the
/// connection-wide fallback; omitting it must not change billing.
fn add_inference_options(fields: &mut Vec<Field>, subscription: bool) {
    let response = response_section();
    let tiers = if subscription {
        Kind::choices(&[("default", "default"), ("priority", "priority")])
    } else {
        Kind::choices(&[
            ("auto", "auto"),
            ("default", "default"),
            ("fast", "fast"),
            ("ultrafast", "ultrafast"),
            ("flex", "flex"),
        ])
    };
    fields.push(response(Field::new("service_tier", "Скорость по умолчанию",
        "Для всех моделей подключения. Быстрые режимы расходуют больше лимита. Доступность зависит от модели и тарифа. Для одного чата используйте селектор модели.", tiers)));
    fields.push(response(Field::new(
        "support_verbosity",
        "Настройка подробности",
        "Включайте только для моделей, поддерживающих text.verbosity.",
        Kind::Boolean {},
    )));
    fields.push(response(Field::new(
        "verbosity",
        "Подробность ответа",
        "Работает при включённой настройке подробности. Не меняет глубину рассуждения.",
        Kind::choices(&[("low", "low"), ("medium", "medium"), ("high", "high")]),
    )));
}

fn api_key(hint: &str) -> Field {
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

// Declare each field once, in display order. Only the selected source
// is visible by default. Grouping never changes the configuration path.
fn section(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    primary: Option<&'static str>,
) -> impl Fn(Field) -> Field {
    move |mut field| {
        field.advanced = primary != Some(field.key.as_str());
        field.section(id, title, description)
    }
}

fn cache_section() -> impl Fn(Field) -> Field {
    section(
        "cache",
        "Кэширование",
        "Подсказки серверу для повторного использования входного контекста.",
        None,
    )
}

fn response_section() -> impl Fn(Field) -> Field {
    section(
        "response",
        "Ответ модели",
        "Локальный бюджет контекста и параметры ответа, принимаемые провайдером.",
        None,
    )
}

fn network_section() -> impl Fn(Field) -> Field {
    section(
        "network",
        "Сеть и диагностика",
        "Транспорт, каталог моделей и технические параметры подключения.",
        None,
    )
}

fn add_cache_fields(fields: &mut Vec<Field>) {
    let cache = cache_section();
    fields.push(cache(
        Field::new(
            "prompt_cache",
            "Подсказки кэширования",
            "Передавать провайдеру подсказки кэширования входного контекста. Попадание определяет сервер; это не локальное хранение готовых ответов, и включение не гарантирует cache hit.",
            Kind::Boolean {},
        )
        .with_default(true),
    ));
    fields.push(cache(
        Field::new(
            "prompt_cache_key",
            "Ключ кэша",
            "При пустом значении используется ключ из запроса, когда он есть. Совпадение ключа не гарантирует попадание в кэш.",
            Kind::text(),
        ),
    ));
}

fn context_budget() -> Field {
    const POSITIVE_U32: Kind = Kind::Integer {
        minimum: Some(1),
        maximum: Some(u32::MAX as i64),
    };
    Field::new(
            "max_input_tokens",
            "Бюджет входного контекста",
            "Локальный предел входных токенов, объявляемый адаптером. Используется для бюджета контекста в Proteus; не увеличивает окно модели на сервере. Без значения адаптер не объявляет свой предел.",
            POSITIVE_U32,
        )
        .unit("токенов")
}

fn add_transport_fields(fields: &mut Vec<Field>, websocket: bool) {
    let network = network_section();
    fields.push(network(
        Field::new(
            REQUEST_MAX_RETRIES.key,
            "Повторы запроса",
            "При сбое подключения или тайм-ауте паузы составляют 2, 8, 20 и далее по 30 с. Для HTTP 5xx паузы короче. 0 отключает повторы запроса, максимум — 100.",
            Kind::integer(0),
        )
        .with_default(REQUEST_MAX_RETRIES.default),
    ));
    fields.push(network(
        Field::new(
            STREAM_IDLE_TIMEOUT_MS.key,
            "Ожидание фрагмента",
            "Срок ожидания следующего события ответа.",
            Kind::integer(0),
        )
        .with_default(STREAM_IDLE_TIMEOUT_MS.default)
        .unit("мс"),
    ));
    fields.push(network(
        Field::new(
            "responses_websocket",
            "WebSocket Responses",
            "Передавать только продолжение на совместимых серверах. При отказе подключения используется HTTP.",
            Kind::Boolean {},
        )
        .with_default(websocket),
    ));
}

/// Only a user-defined endpoint exposes compatibility and credential sources. The adapter still reads all keys
/// already present in a profile, including ones absent from this form.
fn custom_server(config: &Value, identity: Field) -> ModuleConfigSchema {
    const POSITIVE_U32: Kind = Kind::Integer {
        minimum: Some(1),
        maximum: Some(u32::MAX as i64),
    };

    let mut fields = Vec::new();

    let connection = section(
        "connection",
        "Подключение",
        "Адрес можно задать напрямую, через переменную окружения или файл.",
        Some(BASE_URL_SOURCE.displayed_key(config)),
    );
    fields.push(connection(identity));
    let base_url = Field::new(
        "base_url",
        "Адрес сервера",
        "Например, https://host/v1. К адресу добавляются /models для списка моделей и /responses для чата.",
        Kind::text(),
    )
    .with_default(super::openai::OPENAI_BASE_URL);
    fields.push(connection(base_url));
    for (key, title) in [
        ("base_url_file", "Файл с адресом сервера"),
        ("base_url_env", "Переменная с адресом сервера"),
        ("base_url_json_key", "Поле адреса в JSON"),
    ] {
        fields.push(connection(Field::new(
            key,
            title,
            "Используется при отсутствии явного base_url.",
            Kind::text(),
        )));
    }

    let auth = section(
        "authentication",
        "Авторизация",
        "Ключ из профиля имеет приоритет перед файлом, затем используется переменная окружения.",
        Some(API_KEY_SOURCE.displayed_key(config)),
    );
    fields.push(auth(
        Field::new(
            "api_key_env",
            "Переменная с ключом",
            "Используется, если не заданы явный ключ API или файл с ключом.",
            Kind::text(),
        )
        .with_default("OPENAI_API_KEY"),
    ));
    fields.push(auth(Field::new(
        "api_key_file",
        "Файл с ключом",
        "JSON-файл с ключом API.",
        Kind::text(),
    )));
    fields.push(auth(
        Field::new(
            "api_key_json_key",
            "Поле ключа в JSON",
            "Имя поля в файле с ключом.",
            Kind::text(),
        )
        .with_default("openai_api_key"),
    ));
    fields.push(auth(api_key(
        "Для списка моделей укажите ключ или его источник явно. Для чата по умолчанию используется OPENAI_API_KEY.",
    )));

    add_cache_fields(&mut fields);
    let cache = cache_section();
    fields.push(cache(Field::new(
        "prompt_cache_retention",
        "Хранение кэша",
        "Значение, передаваемое провайдеру.",
        Kind::text(),
    )));

    let response = response_section();
    fields.push(response(context_budget()));
    for (key, title) in [
        ("verbosity", "Подробность ответа"),
        ("default_verbosity", "Подробность по умолчанию"),
    ] {
        fields.push(response(
            Field::new(
                key,
                title,
                "Применяется, когда в разделе «Совместимость API» включена «Настройка подробности». Подробность ответа имеет приоритет над значением по умолчанию.",
                Kind::choices(&[
                    ("low", "Кратко"),
                    ("medium", "Обычно"),
                    ("high", "Подробно"),
                ]),
            ),
        ));
    }
    fields.push(response(Field::new(
        "service_tier",
        "Уровень обслуживания",
        "Значение, передаваемое провайдеру.",
        Kind::text(),
    )));

    let api = section(
        "api_compatibility",
        "Совместимость API",
        "Ручные разрешения формата запросов и инструменты сервера; возможности модели автоматически не проверяются.",
        None,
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
            "Передавать провайдеру выбранную подробность ответа. При отключении выбор сохраняется.",
        ),
    ]
    .into_iter()
    .map(|(key, title, description)| {
        // Invalid explicit settings have no presentable default, never a fallback.
        let default = super::openai::effective_capability(config, capabilities, key)
            .ok()
            .map(Value::Bool);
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
    fields.push(api(
        Field::new(
            "capabilities",
            "Разрешения адаптера",
            "Ручные настройки формата запросов адаптера. Это не автоматически определённые способности выбранной модели: включайте только параметры, которые принимает ваш сервер и модель.",
            Kind::Object { fields: nested },
        ),
    ));
    fields.push(api(Field::new(
        "hosted_tools",
        "Инструменты провайдера",
        "Для включения инструмента задайте его параметры и соответствующую возможность модели.",
        Kind::Object {
            fields: vec![
                Field::new(
                    "max_tool_calls",
                    "Число вызовов",
                    "Общий максимум вызовов инструментов провайдера за запрос.",
                    POSITIVE_U32,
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
                                POSITIVE_U32,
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
    )));

    let network = network_section();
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
        fields.push(network(Field::new(key, title, description, Kind::text())));
    }
    add_transport_fields(&mut fields, false);
    fields.push(network(
        Field::new(
            "codex_gateway",
            "Шлюз Codex (Sub2API)",
            "Дополнить список моделей уровнями из /models?format=codex и использовать формат OpenAI Responses для ultra и persistent.",
            Kind::Boolean {},
        )
        .with_default(false),
    ));
    fields.push(network(
        Field::new(
            "http1_only",
            "Только HTTP/1.1",
            "Ограничить протокол соединения с сервером.",
            Kind::Boolean {},
        )
        .with_default(false),
    ));
    fields.push(network(
        Field::new(
            "stream_error_fallback",
            "Повтор после ошибки потока",
            "Диагностический режим: повторить полный запрос после ошибки SSE.",
            Kind::Boolean {},
        )
        .with_default(false),
    ));
    fields.push(network(
        Field::new(
            "client_metadata",
            "Метаданные клиента",
            "Объект с произвольными строковыми значениями.",
            Kind::Json {},
        )
        .with_default(serde_json::json!({})),
    ));
    ModuleConfigSchema { fields }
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
