use proteus_contracts::domain::{ConfigField, ConfigValueSchema, ModuleConfigSchema};
pub fn config_schema() -> ModuleConfigSchema {
    ModuleConfigSchema {
        fields: vec![
            ConfigField::new(
                "max_hot_tools",
                "Активные инструменты",
                "Базовый лимит, если запрос не задал свой. Управляющая группа, встроенные инструменты провайдера и список «Всегда доступные» могут увеличить итоговый набор.",
                ConfigValueSchema::integer(1),
            )
            .with_default(crate::DEFAULT_MAX_HOT_TOOLS as u64),
            ConfigField::new(
                "always_include",
                "Всегда доступные",
                "Эти инструменты не вытесняются поиском, если уже доступны на текущем этапе. Скрытые и незарегистрированные инструменты не добавляются.",
                ConfigValueSchema::strings(),
            )
            .suggest_tools()
            .with_default(serde_json::json!(crate::DEFAULT_ALWAYS_INCLUDE)),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::domain::ConfigSuggestions;

    #[test]
    fn exact_always_include_names_discover_registered_tools() {
        let schema = config_schema();
        schema.validate().unwrap();
        let names = schema
            .fields
            .iter()
            .find(|field| field.key == "always_include")
            .unwrap();
        assert_eq!(names.suggestions, Some(ConfigSuggestions::Tools {}));
        assert!(matches!(names.value, ConfigValueSchema::Array { .. }));
    }
    #[test]
    fn always_include_help_does_not_promise_to_add_hidden_tools() {
        let schema = config_schema();
        let names = schema
            .fields
            .iter()
            .find(|field| field.key == "always_include")
            .unwrap();
        assert_eq!(
            names.description,
            "Эти инструменты не вытесняются поиском, если уже доступны на текущем этапе. Скрытые и незарегистрированные инструменты не добавляются."
        );
    }
}
