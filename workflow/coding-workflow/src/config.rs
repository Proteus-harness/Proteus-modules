use crate::CODEX_LOOP_MODULE_ID;
use proteus_contracts::{
    domain::{ConfigField, ConfigValueSchema, ModuleConfigSchema},
    process_module::ProcessModuleError,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodexLoopConfig {
    #[serde(default = "default_stream_max_retries")]
    stream_max_retries: u64,
    #[serde(default)]
    pub(crate) manual_compact: bool,
}

fn default_stream_max_retries() -> u64 {
    5
}

impl CodexLoopConfig {
    pub(crate) fn allows_retry(self, retries: u64) -> bool {
        retries < self.stream_max_retries
    }

    pub(crate) fn from_config(config: &Value) -> Result<Self, ProcessModuleError> {
        let mut config: Self = Self::deserialize(config).map_err(|error| {
            ProcessModuleError::new(format!("invalid codex_loop config: {error}"))
        })?;
        config.stream_max_retries = config.stream_max_retries.min(100);
        Ok(config)
    }
}

pub fn config_schema(id: &str) -> ModuleConfigSchema {
    ModuleConfigSchema {
        fields: if id == CODEX_LOOP_MODULE_ID {
            vec![
                ConfigField::new(
                    "stream_max_retries",
                    "Повторы потока",
                    "Число переподключений при обрыве ответа. Значения выше 100 ограничиваются сотней.",
                    ConfigValueSchema::integer(0),
                ).with_default(default_stream_max_retries()),
                ConfigField::new(
                    "manual_compact",
                    "Сжатие по команде /compact",
                    "Обрабатывать отдельное сообщение /compact без вложений как запрос на сжатие контекста.",
                    ConfigValueSchema::Boolean {},
                ).with_default(false),
            ]
        } else {
            vec![]
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_retry_configuration_is_bounded_and_strict() {
        assert_eq!(
            CodexLoopConfig::from_config(&json!({}))
                .unwrap()
                .stream_max_retries,
            5
        );
        assert_eq!(
            CodexLoopConfig::from_config(&json!({"stream_max_retries": 999}))
                .unwrap()
                .stream_max_retries,
            100
        );
        for config in [
            json!({"manual_compact": "true"}),
            json!({"manual_compact": 1}),
            json!({"stream_max_retries": -1}),
            json!({"stream_max_retries": "5"}),
            json!({"stream_max_retries": 1.5}),
            json!({"unknown": 1}),
        ] {
            assert!(CodexLoopConfig::from_config(&config).is_err(), "{config}");
        }
    }

    #[test]
    fn manual_compaction_is_opt_in_and_only_advertised_for_the_codex_loop() {
        assert!(
            !CodexLoopConfig::from_config(&json!({}))
                .unwrap()
                .manual_compact
        );
        let schema = config_schema(CODEX_LOOP_MODULE_ID);
        let field = schema
            .fields
            .iter()
            .find(|field| field.key == "manual_compact")
            .unwrap();
        assert_eq!(field.default, Some(json!(false)));
        assert_eq!(field.value, ConfigValueSchema::Boolean {});
        assert!(
            config_schema(crate::SINGLE_LOOP_MODULE_ID)
                .fields
                .is_empty()
        );
    }
}
