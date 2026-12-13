use proteus_contracts::domain::{
    ConfigField as Field, ConfigValueSchema as Kind, ModuleConfigSchema,
};
pub fn config_schema(id: &str) -> ModuleConfigSchema {
    ModuleConfigSchema {
        fields: match id {
            "hook.instructions" => vec![
                Field::new(
                    "text",
                    "Инструкции",
                    "Текст, добавляемый к инструкциям модели. Пустое значение и текст только из пробельных символов не принимаются.",
                    Kind::String {
                        multiline: true,
                        secret: false,
                    },
                )
                .required(),
                Field::new(
                    "placement",
                    "Расположение",
                    "Порядок относительно остальных инструкций.",
                    Kind::choices(&[("prepend", "В начале"), ("append", "В конце")]),
                )
                .required(),
            ],
            "hook.output_budget" => vec![
                Field::new(
                    "max_bytes",
                    "Лимит результата",
                    "Максимальный объём текстового вывода (output). Вложения, структурированное содержимое, ошибки и метаданные не обрезаются.",
                    Kind::integer(1),
                )
                .unit("байт")
                .required(),
                Field::new(
                    "head_bytes",
                    "Начало результата",
                    "Объём сохраняемого начала; не больше общего лимита.",
                    Kind::integer(0),
                )
                .unit("байт")
                .required(),
            ],
            _ => vec![],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_help_explains_that_required_text_cannot_be_blank() {
        let schema = config_schema("hook.instructions");
        schema.validate().unwrap();
        let text = schema
            .fields
            .iter()
            .find(|field| field.key == "text")
            .unwrap();
        assert!(text.required);
        assert!(text.default.is_none());
        assert!(text.description.contains("только из пробельных символов"));
    }
}
