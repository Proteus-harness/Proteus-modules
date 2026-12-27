//! Docs-on-disk skills exposed through an external context provider and tool.

mod discovery;

use std::path::Path;

use discovery::{BodyMode, SkillDocument, discover_skills};
use proteus_contracts::{
    contracts::{ProcessContextProviderRequest, ProcessSkillCatalogInput},
    domain::{ContextChunk, SkillCatalog, SkillDescriptor, SkillRuntimeSettings},
    process_module::{
        ContextProviderModule, ContextProviderModuleObject, ModuleRegistry, ProcessModuleError,
        ToolModule, ToolModuleHostMut, ToolModuleInvocationContext, ToolModuleObject,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

const PROVIDER_ID: &str = "skills";
const TOOL_NAME: &str = "skill";

pub struct SkillsContextProvider;
pub struct SkillTool;

impl ContextProviderModule for SkillsContextProvider {
    fn provide_json(&self, input_json: String) -> Result<String, ProcessModuleError> {
        let request: ProcessContextProviderRequest = match serde_json::from_str(input_json.as_str())
        {
            Ok(input) => input,
            Err(error) => {
                return Err(ProcessModuleError::new(format!(
                    "failed to parse ProcessContextProviderInput: {error}"
                )));
            }
        };
        let chunks = self.provide(request)?;
        serde_json::to_string(&chunks).map_err(|error| {
            ProcessModuleError::new(format!("failed to serialize skills context: {error}"))
        })
    }

    fn provide(
        &self,
        request: ProcessContextProviderRequest,
    ) -> Result<Vec<ContextChunk>, ProcessModuleError> {
        let input = request.input;
        if input.provider_id != PROVIDER_ID {
            return Err(ProcessModuleError::new(format!(
                "skill-pack received unexpected provider id '{}'",
                input.provider_id
            )));
        }
        let (skills, _) = discover_skills(&input.task.cwd, &request.skills, BodyMode::Omit)
            .map_err(ProcessModuleError::new)?;
        Ok(vec![available_skills_chunk(
            skills.into_iter().filter(|skill| skill.enabled),
        )])
    }

    fn skill_catalog(
        &self,
        input: ProcessSkillCatalogInput,
    ) -> Result<Option<SkillCatalog>, ProcessModuleError> {
        let (skills, warnings) = discover_skills(&input.cwd, &input.skills, BodyMode::Omit)
            .map_err(ProcessModuleError::new)?;
        Ok(Some(SkillCatalog {
            skills: skills
                .into_iter()
                .map(|skill| SkillDescriptor {
                    id: skill.id,
                    name: skill.name,
                    description: skill.description,
                    path: skill.path,
                    source: skill.source.as_str().into(),
                    enabled: skill.enabled,
                })
                .collect(),
            warnings,
        }))
    }
}

impl ToolModule for SkillTool {
    fn spec_json(&self) -> String {
        String::from(
            json!({
                "name": TOOL_NAME,
                "description": "Load the instruction body of one available docs-on-disk skill by name.",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Exact skill name from <available_skills>."
                        }
                    },
                    "required": ["name"],
                    "additionalProperties": false
                },
                "surface": { "kind": "function", "strict": false, "output_schema": null },
                "safety": "ReadOnly",
                "supports_parallel_tool_calls": true,
                "timeout_ms": 10_000,
                "metadata": {
                    "hot": true,
                    "category": "skills",
                    "tags": ["skill", "instructions", "workflow"],
                    "aliases": ["load skill", "skill instructions", "SKILL.md"]
                }
            })
            .to_string(),
        )
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        _host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        let call: ToolCallDto = match serde_json::from_str(call_json.as_str()) {
            Ok(call) => call,
            Err(error) => {
                return Err(ProcessModuleError::new(format!(
                    "failed to parse ToolCall: {error}"
                )));
            }
        };
        let context: ToolModuleInvocationContext = match serde_json::from_str(context_json.as_str())
        {
            Ok(context) => context,
            Err(error) => {
                return Err(ProcessModuleError::new(format!(
                    "failed to parse ToolModuleInvocationContext: {error}"
                )));
            }
        };
        let result = invoke_skill(call, &context.cwd, &context.skills);
        Ok(String::from(result.to_string()))
    }
}

#[derive(Debug, Deserialize)]
struct ToolCallDto {
    id: String,
    name: String,
    #[serde(default)]
    args: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillArgs {
    name: String,
}

fn invoke_skill(call: ToolCallDto, cwd: &Path, settings: &SkillRuntimeSettings) -> Value {
    if call.name != TOOL_NAME {
        return tool_error(&call.id, format!("unexpected tool name '{}'", call.name));
    }
    let args: SkillArgs = match serde_json::from_value(call.args) {
        Ok(args) => args,
        Err(error) => return tool_error(&call.id, format!("invalid skill arguments: {error}")),
    };
    let skills = match discover_skills(cwd, settings, BodyMode::Selected(&args.name)) {
        Ok((skills, _)) => skills,
        Err(error) => return tool_error(&call.id, error),
    };
    let Some(skill) = skills
        .into_iter()
        .find(|skill| skill.id == args.name && skill.enabled)
    else {
        return tool_error(
            &call.id,
            format!("skill '{}' is not available in this workspace", args.name),
        );
    };
    let mut result = json!({
        "call_id": call.id,
        "ok": true,
        "output": null,
        "content": [],
        "error": null,
        "metadata": {
            "tool": TOOL_NAME,
            "name": skill.name,
            "description": skill.description,
            "path": skill.path,
            "source": skill.source.as_str()
        }
    });
    // Preserve the existing wire slot while moving the already-owned body.
    *result.get_mut("output").expect("skill result output slot") = Value::String(skill.body);
    result
}

fn tool_error(call_id: &str, error: String) -> Value {
    json!({
        "call_id": call_id,
        "ok": false,
        "output": "",
        "content": [],
        "error": error,
        "metadata": { "tool": TOOL_NAME }
    })
}

fn available_skills_chunk(skills: impl IntoIterator<Item = SkillDocument>) -> ContextChunk {
    let mut content = String::from("<available_skills>\n");
    let mut count = 0usize;
    for skill in skills {
        count += 1;
        content.push_str("<skill>\n");
        content.push_str("<name>");
        push_xml_escaped(&mut content, &skill.id);
        content.push_str("</name>\n<description>");
        push_xml_description(&mut content, &skill.description);
        content.push_str("</description>\n<location>");
        if let Some(path) = skill.path.to_str() {
            push_xml_escaped(&mut content, path);
        } else {
            push_xml_escaped(&mut content, &skill.path.display().to_string());
        }
        content.push_str("</location>\n</skill>\n");
    }
    content.push_str("</available_skills>");
    ContextChunk::new("repo_aware:skills", content)
        .with_score(0.95)
        .with_metadata(json!({
            "provider": PROVIDER_ID,
            "reason": "docs-on-disk skills available to the current workspace",
            "skill_count": count
        }))
}

fn push_xml_description(output: &mut String, value: &str) {
    if value.is_empty() {
        return;
    }
    let value = value.trim();
    let mut start = 0;
    let mut gap = None;
    for (index, character) in value.char_indices() {
        if character.is_whitespace() {
            gap.get_or_insert(index);
            continue;
        }
        // Copy long literal runs at once. Collapse only gaps other than
        // one ASCII space, and escape the same characters as other fields.
        if let Some(whitespace) = gap.take()
            && (index - whitespace != 1 || value.as_bytes()[whitespace] != b' ')
        {
            push_description_span(output, &value[start..whitespace]);
            output.push(' ');
            start = index;
        }
        if let Some(replacement) = xml_entity(character) {
            push_description_span(output, &value[start..index]);
            output.push_str(replacement);
            start = index + character.len_utf8();
        }
    }
    push_description_span(output, &value[start..]);
}

// When a batched literal needs growth, keep the ordinary geometric
// size classes instead of pivoting every later doubling to its length.
fn push_description_span(output: &mut String, span: &str) {
    if span.len() >= 96 && span.len() > output.capacity() - output.len() {
        let needed = output.len() + span.len();
        output.reserve_exact(needed.next_power_of_two() - output.len());
    }
    output.push_str(span);
}

fn xml_entity(character: char) -> Option<&'static str> {
    Some(match character {
        '&' => "&amp;",
        '<' => "&lt;",
        '>' => "&gt;",
        '"' => "&quot;",
        '\'' => "&apos;",
        _ => return None,
    })
}

fn push_xml_escaped(output: &mut String, value: &str) {
    let mut start = 0;
    for (index, character) in value.char_indices() {
        if let Some(replacement) = xml_entity(character) {
            output.push_str(&value[start..index]);
            output.push_str(replacement);
            start = index + character.len_utf8();
        }
    }
    output.push_str(&value[start..]);
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    let provider: ContextProviderModuleObject = Box::new(SkillsContextProvider);
    if let Err(error) = registry.register_context_provider(String::from(PROVIDER_ID), provider) {
        return Err(error);
    }
    let tool: ToolModuleObject = Box::new(SkillTool);
    registry.register_tool(tool)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn skill_description_matches_whitespace_join_and_xml_escaping() {
        let text = ["", "a", "&<>\"'", "xx&\u{200d}a", "тест🦀", "&amp; <xml>"];
        let gaps = [
            "",
            " ",
            "  ",
            "\t",
            "\n\r",
            "\u{000b}\u{000c}",
            "\u{0085}",
            "\u{00a0}",
            "\u{1680}",
            "\u{2000}\u{200a}",
            "\u{2028}",
            "\u{2029}",
            "\u{202f}",
            "\u{205f}",
            "\u{3000}",
            "\0",
            "\u{200b}",
        ];
        for left in text {
            for right in text {
                for gap in gaps {
                    let description = format!("{gap}{left}{gap}{right}{gap}");
                    let expected = description.split_whitespace().collect::<Vec<_>>().join(" ");
                    let mut xml = String::from("prefix:");
                    push_xml_escaped(&mut xml, &expected);
                    let mut actual = String::from("prefix:");
                    push_xml_description(&mut actual, &description);
                    assert_eq!(actual, xml, "{description:?}");
                }
            }
        }
        for middle in [" ", "  &", "\u{2003}\u{2003}'", "\r\n<Ω>"] {
            let description = format!(
                "  {}{middle}{}  ",
                "leading literal run ".repeat(20),
                "точка with tail ".repeat(16),
            );
            let expected = description.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut xml = String::with_capacity(91);
            push_xml_escaped(&mut xml, &expected);
            let mut actual = String::with_capacity(91);
            push_xml_description(&mut actual, &description);
            assert_eq!(actual, xml);
        }
    }

    #[test]
    fn skill_listing_preserves_whitespace_and_all_xml_entities() {
        let skill = SkillDocument {
            id: "review".into(),
            enabled: true,
            name: "review".to_owned(),
            description: "\tCheck  <diff>\n&  \"тесты\"\u{2003}'🦀' &amp;\r\n".to_owned(),
            body: "Body".to_owned(),
            path: "fixture/.proteus/skills/review & notes/SKILL.md".into(),
            source: discovery::SkillSource::Project,
        };

        let chunk = available_skills_chunk([skill]);

        assert_eq!(
            chunk.content,
            concat!(
                "<available_skills>\n<skill>\n<name>review</name>\n",
                "<description>Check &lt;diff&gt; &amp; &quot;тесты&quot; &apos;🦀&apos; &amp;amp;</description>\n",
                "<location>fixture/.proteus/skills/review &amp; notes/SKILL.md</location>\n",
                "</skill>\n</available_skills>",
            )
        );
        assert_eq!(chunk.metadata["skill_count"], 1);
    }

    #[test]
    fn available_skills_context_escapes_frontmatter_text() {
        let skill = SkillDocument {
            id: "review".into(),
            enabled: true,
            name: "review".to_owned(),
            description: "Check <diff> & tests".to_owned(),
            body: "Body".to_owned(),
            path: "/workspace/.proteus/skills/review/SKILL.md".into(),
            source: discovery::SkillSource::Project,
        };

        let chunk = available_skills_chunk([skill]);

        assert!(chunk.content.starts_with("<available_skills>\n"));
        assert!(chunk.content.contains("Check &lt;diff&gt; &amp; tests"));
        assert_eq!(chunk.metadata["skill_count"], 1);
    }

    #[test]
    fn loaded_skill_reply_keeps_the_original_wire_shape() {
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join(".git")).unwrap();
        let file = workspace.path().join(".proteus/skills/review/SKILL.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let body = "Inspect \"заметка\".\nKeep 🦀\tspaces.";
        fs::write(
            &file,
            format!("---\nname: review\ndescription: Review a note\n---\n\n{body}\n"),
        )
        .unwrap();
        let call = ToolCallDto {
            id: "call-ю".into(),
            name: TOOL_NAME.into(),
            args: json!({"name":"review"}),
        };
        let expected = json!({
            "call_id": "call-ю",
            "ok": true,
            "output": body,
            "content": [],
            "error": null,
            "metadata": {
                "tool": TOOL_NAME,
                "name": "review",
                "description": "Review a note",
                "path": file.canonicalize().unwrap(),
                "source": "project"
            }
        });
        let response = invoke_skill(call, workspace.path(), &Default::default());
        assert_eq!(response.to_string(), expected.to_string());
    }

    #[test]
    fn skill_tool_loads_body_without_frontmatter() {
        let workspace = tempfile::tempdir().expect("workspace");
        fs::create_dir(workspace.path().join(".git")).expect("git marker");
        let directory = workspace.path().join(".proteus/skills/review");
        fs::create_dir_all(&directory).expect("skill directory");
        fs::write(
            directory.join("SKILL.md"),
            "---\nname: review\ndescription: Review a patch\n---\n\nInspect the diff.\n",
        )
        .expect("skill");
        let call = ToolCallDto {
            id: "call-skill".to_owned(),
            name: TOOL_NAME.to_owned(),
            args: json!({ "name": "review" }),
        };

        let result = invoke_skill(call, workspace.path(), &Default::default());

        assert_eq!(result["ok"], true);
        assert_eq!(result["output"], "Inspect the diff.");
        assert_eq!(result["metadata"]["source"], "project");
    }

    #[test]
    fn skill_tool_selects_body_with_the_exact_package_prefix() {
        use proteus_contracts::domain::SkillPackageRoot;

        let workspace = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir().unwrap();
        let package = tempfile::tempdir().unwrap();
        for (root, body) in [
            (package.path(), "Package body 🙂"),
            (sibling.path(), "Wrong body"),
        ] {
            let skill = root.join("skills/review");
            fs::create_dir_all(&skill).unwrap();
            fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: review\ndescription: Review\n---\n\n  {body}  \n"),
            )
            .unwrap();
        }
        let settings = SkillRuntimeSettings {
            packages: vec![
                SkillPackageRoot {
                    id: "kit".into(),
                    root: sibling.path().canonicalize().unwrap(),
                    enabled: true,
                },
                SkillPackageRoot {
                    id: "kit:extra".into(),
                    root: package.path().canonicalize().unwrap(),
                    enabled: true,
                },
            ],
            ..Default::default()
        };
        let call = ToolCallDto {
            id: "call-package".into(),
            name: TOOL_NAME.into(),
            args: json!({"name":"kit:extra:review"}),
        };
        let result = invoke_skill(call, workspace.path(), &settings);
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["output"], "Package body 🙂");
        assert_eq!(result["metadata"]["source"], "plugin");
    }

    #[test]
    fn unknown_skill_is_a_failed_tool_result() {
        let workspace = tempfile::tempdir().expect("workspace");
        let call = ToolCallDto {
            id: "call-missing".to_owned(),
            name: TOOL_NAME.to_owned(),
            args: json!({ "name": "missing" }),
        };

        let result = invoke_skill(call, workspace.path(), &Default::default());

        assert_eq!(result["ok"], false);
        assert!(result["error"].as_str().unwrap().contains("not available"));
    }
}
