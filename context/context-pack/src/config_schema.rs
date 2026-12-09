use crate::{
    CODEX_CONTEXT_MODULE_ID, REPO_AWARE_MODULE_ID, SIMPLE_MODULE_ID,
    config::{CodexContextConfig, RepoAwareContextConfig, SimpleContextConfig},
};
use proteus_contracts::domain::{
    ConfigField as Field, ConfigValueSchema as Kind, ModuleConfigSchema,
};
use serde_json::Value;

pub fn config_schema(id: &str) -> ModuleConfigSchema {
    let mut defaults = match id {
        SIMPLE_MODULE_ID => serde_json::to_value(SimpleContextConfig::default()),
        REPO_AWARE_MODULE_ID => serde_json::to_value(RepoAwareContextConfig::default()),
        CODEX_CONTEXT_MODULE_ID => serde_json::to_value(CodexContextConfig::default()),
        _ => return ModuleConfigSchema::default(),
    }
    .expect("context defaults");
    let mut fields = vec![Field::new(
        "max_search_results",
        "Результаты поиска",
        "Максимум фрагментов из поиска. 0 отключает поиск.",
        Kind::integer(0),
    )];
    for (key, title) in [
        ("search_provider", "Провайдер поиска"),
        ("memory_provider", "Провайдер памяти"),
    ] {
        fields.push(Field::new(
            key,
            title,
            "Id context_provider export. Если не задан, автоматическое чтение отключено.",
            Kind::text(),
        ));
    }
    if id != SIMPLE_MODULE_ID {
        fields.insert(
            0,
            Field::new(
                "providers",
                "Источники контекста",
                "Id встроенных или внешних context_provider exports; фрагменты собираются в указанном порядке.",
                Kind::Array {
                    items: Box::new(Kind::text()),
                },
            ).suggest_exports("context_provider"),
        );
        fields.push(
            Field::new(
                "max_context_bytes",
                "Объём контекста",
                "Общий бюджет сведений о проекте.",
                Kind::integer(0),
            )
            .unit("байт"),
        );
        fields.push(Field::new(
            "memory_limit",
            "Записи памяти",
            "Максимум записей, запрашиваемых из памяти.",
            Kind::integer(0),
        ));
        for (key, title, description, unit) in [
            (
                "max_bytes_per_file",
                "Объём одного файла",
                if id == crate::CODEX_CONTEXT_MODULE_ID {
                    "Сколько байтов читать из каждого файла в списке «Файлы проекта». Для инструкций действует отдельный общий бюджет."
                } else {
                    "Сколько байтов читать из каждого файла проекта и каждого файла инструкций."
                },
                Some("байт"),
            ),
            (
                "repo_tree_max_entries",
                "Элементы дерева",
                "Максимум элементов в дереве проекта.",
                None,
            ),
            (
                "repo_tree_max_depth",
                "Глубина дерева",
                "Максимальная глубина обхода каталогов.",
                None,
            ),
            (
                "project_doc_max_bytes",
                "Объём инструкций",
                "Общий бюджет инструкций проекта.",
                Some("байт"),
            ),
            (
                "git_diff_max_bytes",
                "Объём изменений Git",
                "Максимальный объём diff в контексте.",
                Some("байт"),
            ),
        ] {
            if defaults.get(key).is_some() {
                let mut field = Field::new(key, title, description, Kind::integer(0)).advanced();
                if let Some(unit) = unit {
                    field = field.unit(unit);
                }
                fields.push(field);
            }
        }
        for (key, title, description) in [
            (
                "repo_tree_skip_entries",
                "Исключения дерева",
                "Каталоги и файлы, исключённые из обхода.",
            ),
            (
                "project_instruction_files",
                "Файлы инструкций",
                "Имена файлов инструкций по порядку приоритета.",
            ),
            (
                "manifest_files",
                "Файлы проекта",
                "Файлы, содержимое которых добавляется в контекст.",
            ),
        ] {
            fields.push(Field::new(key, title, description, Kind::strings()).advanced());
        }
    }
    let defaults = defaults
        .as_object_mut()
        .expect("context defaults are structs");
    for field in &mut fields {
        field.default = defaults.remove(&field.key).filter(|v| *v != Value::Null);
    }
    ModuleConfigSchema { fields }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::domain::ConfigSuggestions;

    #[test]
    fn ordered_context_sources_discover_exports_without_restricting_the_default_names() {
        for module in [REPO_AWARE_MODULE_ID, CODEX_CONTEXT_MODULE_ID] {
            let schema = config_schema(module);
            schema.validate().unwrap();
            let sources = schema
                .fields
                .iter()
                .find(|field| field.key == "providers")
                .unwrap();
            assert_eq!(
                sources.suggestions,
                Some(ConfigSuggestions::Exports {
                    slot: "context_provider".into()
                })
            );
            assert!(matches!(sources.value, Kind::Array { .. }));
            assert!(sources.default.as_ref().and_then(Value::as_array).is_some());
        }
    }
}

#[cfg(test)]
mod budget_help_tests {
    use super::*;

    #[test]
    fn per_file_help_distinguishes_codex_instruction_budget() {
        let cases = [
            (
                crate::REPO_AWARE_MODULE_ID,
                "Сколько байтов читать из каждого файла проекта и каждого файла инструкций.",
                false,
            ),
            (
                crate::CODEX_CONTEXT_MODULE_ID,
                "Сколько байтов читать из каждого файла в списке «Файлы проекта». Для инструкций действует отдельный общий бюджет.",
                true,
            ),
        ];
        for (id, expected, separate_instruction_budget) in cases {
            let schema = config_schema(id);
            schema.validate().unwrap();
            let field = schema
                .fields
                .iter()
                .find(|f| f.key == "max_bytes_per_file")
                .unwrap();
            assert_eq!(field.description, expected);
            assert_eq!(
                schema
                    .fields
                    .iter()
                    .any(|f| f.key == "project_doc_max_bytes"),
                separate_instruction_budget,
            );
        }
    }
}
