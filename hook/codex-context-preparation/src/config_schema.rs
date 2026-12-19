use crate::config::{
    CONFIGURED_STREAM_RETRY_LIMIT, DEFAULT_STREAM_MAX_RETRIES, REMOTE_STREAM_RETRY_LIMIT,
};
use proteus_contracts::domain::{ConfigField, ConfigValueSchema, ModuleConfigSchema};
pub fn config_schema() -> ModuleConfigSchema {
    let mut trigger = ConfigField::new(
        "trigger_tokens",
        "Порог сжатия",
        "",
        ConfigValueSchema::Integer {
            minimum: Some(1),
            maximum: Some(u32::MAX as i64),
        },
    )
    .unit("токенов");
    trigger.description = format!(
        "Если размер окна контекста известен, порог по умолчанию равен {}% окна. Явно заданный порог не может превышать этот предел. Если окно неизвестно, без явного порога автоматическое сжатие не запускается.",
        crate::budget::AUTO_COMPACT_WINDOW_PERCENT
    );
    let mut retries = ConfigField::new(
        "stream_max_retries",
        "Повторы потока",
        "",
        ConfigValueSchema::integer(0),
    )
    .with_default(DEFAULT_STREAM_MAX_RETRIES)
    .advanced();
    retries.description = format!(
        "Бюджет повторов построения сводки. Значения выше {CONFIGURED_STREAM_RETRY_LIMIT} ограничиваются этим пределом. При серверном сжатии допускается не более {REMOTE_STREAM_RETRY_LIMIT} повторов."
    );
    ModuleConfigSchema {
        fields: vec![trigger, retries],
    }
}

/// The working set and native compaction have independent controls.
pub fn working_config_schema() -> ModuleConfigSchema {
    ModuleConfigSchema {
        fields: vec![ConfigField::new(
            "target_tokens",
            "Рабочий контекст",
            "Ориентир среднего размера запроса. Напоминание помогает агенту убрать завершённые блоки. Не меняет окно модели и не запускает сжатие.",
            ConfigValueSchema::Integer { minimum: Some(1), maximum: Some(u32::MAX as i64) },
        )
        .with_default(crate::working::DEFAULT_TARGET)
        .unit("токенов")],
    }
}
