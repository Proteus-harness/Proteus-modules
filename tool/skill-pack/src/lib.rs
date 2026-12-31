//! Docs-on-disk skills exposed through an external context provider and tool.

mod discovery;

use std::path::Path;

use discovery::{BodyMode, SkillDocument, discover_skills};
use proteus_contracts::{
    contracts::{ProcessContextProviderRequest, ProcessSkillCatalogInput},
    domain::{ContextChunk, SkillCatalog, SkillDescriptor, SkillRuntimeSettings},
    process_module::{
        ContextProviderModule, ContextProviderModuleObject, ModuleInvocation, ModuleRegistry,
        ProcessModuleError, ToolModule, ToolModuleHostMut, ToolModuleInvocationContext,
        ToolModuleObject,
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
        // The decoded request owns its data. Retire a medium ingress
        // buffer before catalog work, while retaining the existing
        // deallocation order for small and large inputs.
        if (8 * 1024..=192 * 1024).contains(&input_json.capacity()) {
            drop(input_json);
        }
        let chunks = self.provide(request)?;
        serde_json::to_string(&chunks).map_err(|error| {
            ProcessModuleError::new(format!("failed to serialize skills context: {error}"))
        })
    }

    fn provide(
        &self,
        request: ProcessContextProviderRequest,
    ) -> Result<Vec<ContextChunk>, ProcessModuleError> {
        provide_checked(request, &mut || Ok(()))
    }

    fn provide_for_invocation(
        &self,
        request: ProcessContextProviderRequest,
        invocation: &dyn ModuleInvocation,
    ) -> Result<Vec<ContextChunk>, ProcessModuleError> {
        provide_checked(request, &mut || context_stop(invocation))
    }

    fn skill_catalog(
        &self,
        input: ProcessSkillCatalogInput,
    ) -> Result<Option<SkillCatalog>, ProcessModuleError> {
        catalog_checked(input, &mut || Ok(()))
    }

    fn skill_catalog_for_invocation(
        &self,
        input: ProcessSkillCatalogInput,
        invocation: &dyn ModuleInvocation,
    ) -> Result<Option<SkillCatalog>, ProcessModuleError> {
        catalog_checked(input, &mut || context_stop(invocation))
    }
}

fn context_stop(invocation: &dyn ModuleInvocation) -> Result<(), String> {
    if invocation.is_cancelled() {
        Err("context provider canceled".to_owned())
    } else {
        Ok(())
    }
}

fn provide_checked(
    request: ProcessContextProviderRequest,
    check_stop: &mut dyn FnMut() -> Result<(), String>,
) -> Result<Vec<ContextChunk>, ProcessModuleError> {
    check_stop().map_err(ProcessModuleError::new)?;
    let cwd = {
        let input = request.input;
        if input.provider_id != PROVIDER_ID {
            return Err(ProcessModuleError::new(format!(
                "skill-pack received unexpected provider id '{}'",
                input.provider_id
            )));
        }
        // Only the working directory is needed after provider admission.
        // Release the prompt and metadata before catalog reads/encoding.
        input.task.cwd
    };
    let skills = discover_skills(&cwd, &request.skills, BodyMode::Omit, None, check_stop)
        .map_err(ProcessModuleError::new)?;
    Ok(vec![available_skills_chunk(
        skills.into_iter().filter(|skill| skill.enabled),
    )])
}

fn catalog_checked(
    input: ProcessSkillCatalogInput,
    check_stop: &mut dyn FnMut() -> Result<(), String>,
) -> Result<Option<SkillCatalog>, ProcessModuleError> {
    check_stop().map_err(ProcessModuleError::new)?;
    let mut warnings = Vec::new();
    let skills = discover_skills(
        &input.cwd,
        &input.skills,
        BodyMode::Omit,
        Some(&mut warnings),
        check_stop,
    )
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
        host: &mut ToolModuleHostMut<'_>,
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
        let mut probe_error = None;
        let result = invoke_skill_checked(call, &context.cwd, &context.skills, &mut || match host
            .is_cancelled()
        {
            Ok(false) => Ok(()),
            Ok(true) => Err("skill canceled".to_owned()),
            Err(error) => {
                probe_error = Some(error);
                Err("skill canceled".to_owned())
            }
        });
        if let Some(error) = probe_error {
            return Err(error);
        }
        encode_skill_result(&result)
    }
}

fn encode_skill_result(result: &Value) -> Result<String, ProcessModuleError> {
    // Keep the established formatter for ordinary prose and small replies.
    // Samples only decide which identical compact serializer to use.
    if result["output"].as_str().is_some_and(wide_escape_dense) {
        return encode_escaped_skill_result(result);
    }
    Ok(result.to_string())
}

fn wide_escape_dense(body: &str) -> bool {
    const SAMPLE: usize = 128;
    let bytes = body.as_bytes();
    if bytes.len() < 8 * 1024 {
        return false;
    }
    let dense = |sample: &[u8]| {
        sample
            .iter()
            .map(|&byte| u8::from(byte < b' ' || matches!(byte, b'"' | b'\\')))
            .sum::<u8>()
            >= 8
    };
    let mid = bytes.len() / 2;
    dense(&bytes[..SAMPLE])
        && dense(&bytes[mid..mid + SAMPLE])
        && dense(&bytes[bytes.len() - SAMPLE..])
}

#[inline(never)]
fn encode_escaped_skill_result(result: &Value) -> Result<String, ProcessModuleError> {
    // Dense escapes emit many small fragments. Write the compact JSON bytes
    // directly instead of validating each fragment in the display adapter.
    serde_json::to_string(result).map_err(|error| {
        ProcessModuleError::new(format!("failed to serialize skill result: {error}"))
    })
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

#[cfg(test)]
fn invoke_skill(call: ToolCallDto, cwd: &Path, settings: &SkillRuntimeSettings) -> Value {
    invoke_skill_checked(call, cwd, settings, &mut || Ok(()))
}

fn invoke_skill_checked(
    call: ToolCallDto,
    cwd: &Path,
    settings: &SkillRuntimeSettings,
    check_stop: &mut dyn FnMut() -> Result<(), String>,
) -> Value {
    if call.name != TOOL_NAME {
        return tool_error(&call.id, format!("unexpected tool name '{}'", call.name));
    }
    let args: SkillArgs = match serde_json::from_value(call.args) {
        Ok(args) => args,
        Err(error) => return tool_error(&call.id, format!("invalid skill arguments: {error}")),
    };
    let skills = match discover_skills(
        cwd,
        settings,
        BodyMode::Selected(&args.name),
        None,
        check_stop,
    ) {
        Ok(skills) => skills,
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
    if value.len() >= 96 && literal_ascii_description(value.as_bytes()) {
        push_description_span(output, value);
        return;
    }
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

// Long catalog descriptions usually contain ordinary prose. Rule out any
// character that needs normalizing or escaping before copying one span.
#[inline(never)]
fn literal_ascii_description(value: &[u8]) -> bool {
    let exceptional_byte = |byte: u8| {
        (byte < b' ')
            | (byte >= 0x80)
            | ((byte & !1) == b'&')
            | ((byte & !2) == b'<')
            | (byte == b'"')
    };
    let exceptional_pair =
        |left, right| exceptional_byte(left) | ((left == b' ') & (right == b' '));
    if value[..24]
        .iter()
        .chain(&value[value.len() - 24..])
        .copied()
        .any(exceptional_byte)
    {
        return false;
    }
    // A branchless reduction allows the release compiler to test many ASCII
    // lanes together. Checking neighbors preserves every whitespace run.
    !value
        .iter()
        .zip(&value[1..])
        .fold(false, |bad, (&left, &right)| {
            bad | exceptional_pair(left, right)
        })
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
    fn skill_context_uses_only_the_workspace_from_the_owned_task() {
        use proteus_contracts::{
            contracts::{ExecutionAttribution, ProcessContextProviderInput},
            domain::{AgentTask, new_execution_id},
        };

        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join(".git")).unwrap();
        let skill = workspace.path().join(".proteus/skills/review/SKILL.md");
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        fs::write(
            skill,
            "---\nname: review\ndescription: Review the package\n---\nInstructions\n",
        )
        .unwrap();
        let provider = SkillsContextProvider;
        let request = |text: String, metadata| ProcessContextProviderRequest {
            input: ProcessContextProviderInput {
                provider_id: PROVIDER_ID.to_owned(),
                task: AgentTask::new(text, workspace.path().to_owned()),
                metadata,
            },
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
        };
        let compact = request("check package".to_owned(), Value::Null);
        let expected = serde_json::to_string(&provider.provide(compact).unwrap()).unwrap();
        for repetitions in [512, 8192] {
            let typed = request(
                "Проверь \"длинный\" отчёт.\n".repeat(repetitions),
                json!({"ignored": "metadata\trow".repeat(repetitions)}),
            );
            assert_eq!(
                serde_json::to_string(&provider.provide(typed).unwrap()).unwrap(),
                expected,
            );
            let request = request(
                "Проверь \"длинный\" отчёт.\n".repeat(repetitions),
                json!({"ignored": "metadata\trow".repeat(repetitions)}),
            );
            assert_eq!(
                provider
                    .provide_json(serde_json::to_string(&request).unwrap())
                    .unwrap(),
                expected,
            );
        }
    }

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
    fn wide_literal_description_proves_all_word_boundaries() {
        let clean = "Review source files and compare focused tests. ".repeat(5);
        let clean = clean.trim();
        assert!(literal_ascii_description(clean.as_bytes()));
        for i in 0..clean.len() {
            for middle in [
                "<", ">", "&", "'", "\"", "  ", "\t", "\u{000b}", "\n", "\r", "🙂", "\u{2003}",
            ] {
                let text = format!("{}{}{}", &clean[..i], middle, &clean[i..]);
                let expected = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let mut xml = String::new();
                push_xml_escaped(&mut xml, &expected);
                let mut actual = String::new();
                push_xml_description(&mut actual, &text);
                assert_eq!(actual, xml, "{i} {middle:?}");
            }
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
    fn escape_samples_preserve_the_fast_path_for_dense_instruction_code() {
        let literal = "ordinary non-ASCII prose, русский текст.\n".repeat(400);
        let dense = " \n \t \r \0 \" \\ 🦀 ".repeat(900);
        assert!(wide_escape_dense(&dense));
        assert!(!wide_escape_dense(
            &dense[..dense.floor_char_boundary(7 * 1024)]
        ));
        assert!(!wide_escape_dense(&literal));
        // Do not change the path for one escaped passage in a long file.
        assert!(!wide_escape_dense(&format!(
            "{}{literal}",
            &dense[..dense.floor_char_boundary(128)]
        )));
        assert!(!wide_escape_dense(&format!("{literal}{dense}")));
    }

    #[test]
    fn large_loaded_skill_keeps_exact_output_and_metadata_bytes() {
        use proteus_contracts::{contracts::ExecutionAttribution, domain::new_execution_id};

        struct Host;
        impl proteus_contracts::process_module::ToolModuleHost for Host {
            fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
                Ok(false)
            }
        }

        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join(".git")).unwrap();
        let file = workspace.path().join(".proteus/skills/review/SKILL.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let context = ToolModuleInvocationContext {
            cwd: workspace.path().to_owned(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
            config: Value::Null,
        };
        let context_json = serde_json::to_string(&context).unwrap();
        for body in [
            "a".repeat(8 * 1024 - 1),
            "a".repeat(8 * 1024),
            "текст 🦀 \" \\ \n \t \r \0 detail ".repeat(2_000),
            "wide literal text. ".repeat(12_000),
        ] {
            fs::write(
                &file,
                format!("---\nname: review\ndescription: Review a note\n---\n\n{body}\n"),
            )
            .unwrap();
            let call = r#"{"id":"call-ю","name":"skill","args":{"name":"review"}}"#;
            let expected = invoke_skill(
                serde_json::from_str(call).unwrap(),
                workspace.path(),
                &Default::default(),
            )
            .to_string();
            let actual = SkillTool
                .invoke_json(call.into(), context_json.clone(), &mut Host)
                .unwrap();
            assert_eq!(actual, expected);
            assert_eq!(
                serde_json::from_str::<Value>(&actual).unwrap()["output"],
                body.trim()
            );
        }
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
    #[test]
    fn actual_invocation_control_stops_skill_scan_and_preserves_ordinary_reply() {
        use proteus_contracts::{
            contracts::{ExecutionAttribution, ProcessContextProviderInput},
            domain::{AgentTask, new_execution_id},
            process_module::ToolModuleHost,
        };
        use std::{
            sync::atomic::{AtomicBool, AtomicUsize, Ordering},
            time::{Duration, Instant},
        };
        struct Running {
            probes: AtomicUsize,
            stop: AtomicBool,
            stop_on: usize,
        }
        impl Running {
            fn new(stop_on: usize) -> Self {
                Self {
                    probes: AtomicUsize::new(0),
                    stop: AtomicBool::new(false),
                    stop_on,
                }
            }
            fn signal_at_probe(&self) {
                let start = Instant::now();
                while self.probes.load(Ordering::Relaxed) < self.stop_on
                    && start.elapsed() < Duration::from_secs(2)
                {
                    std::thread::yield_now();
                }
                self.stop.store(true, Ordering::SeqCst);
            }
        }
        impl ModuleInvocation for Running {
            fn id(&self) -> &str {
                "skill-fixture"
            }
            fn deadline(&self) -> Option<Instant> {
                None
            }
            fn is_cancelled(&self) -> bool {
                let probe = self.probes.fetch_add(1, Ordering::Relaxed) + 1;
                if probe == self.stop_on {
                    let start = Instant::now();
                    while !self.stop.load(Ordering::SeqCst)
                        && start.elapsed() < Duration::from_secs(2)
                    {
                        std::thread::yield_now();
                    }
                }
                self.stop.load(Ordering::SeqCst)
            }
        }
        impl ToolModuleHost for Running {
            fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
                Ok(ModuleInvocation::is_cancelled(self))
            }
        }
        struct Failing(AtomicUsize);
        impl ToolModuleHost for Failing {
            fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
                if self.0.fetch_add(1, Ordering::Relaxed) >= 4 {
                    Err(ProcessModuleError::new("fixture probe failed"))
                } else {
                    Ok(false)
                }
            }
        }

        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join(".git")).unwrap();
        for i in 0..32 {
            let name = format!("skill-{i:03}");
            let skill = workspace
                .path()
                .join(".proteus/skills")
                .join(&name)
                .join("SKILL.md");
            fs::create_dir_all(skill.parent().unwrap()).unwrap();
            fs::write(
                skill,
                format!("---\nname: {name}\ndescription: Check source\n---\nInstructions\n"),
            )
            .unwrap();
        }
        let request = || ProcessContextProviderRequest {
            input: ProcessContextProviderInput {
                provider_id: PROVIDER_ID.to_owned(),
                task: AgentTask::new("check", workspace.path().to_owned()),
                metadata: Value::Null,
            },
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
        };
        let catalog = || ProcessSkillCatalogInput {
            cwd: workspace.path().to_owned(),
            skills: Default::default(),
        };
        let context = || ToolModuleInvocationContext {
            skills: Default::default(),
            cwd: workspace.path().to_owned(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            config: Value::Null,
        };
        let call = r#"{"id":"skill-stop","name":"skill","args":{"name":"skill-000"}}"#;
        let provider = SkillsContextProvider;
        let mut normal = Running::new(usize::MAX);
        let expected = serde_json::to_value(provider.provide(request()).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(provider.provide_for_invocation(request(), &normal).unwrap())
                .unwrap(),
            expected,
        );
        assert!(normal.probes.load(Ordering::Relaxed) > 8);
        for for_catalog in [false, true] {
            let stop = Running::new(8);
            std::thread::scope(|scope| {
                scope.spawn(|| stop.signal_at_probe());
                let error = if for_catalog {
                    provider
                        .skill_catalog_for_invocation(catalog(), &stop)
                        .unwrap_err()
                } else {
                    provider
                        .provide_for_invocation(request(), &stop)
                        .unwrap_err()
                };
                assert_eq!(error.message, "context provider canceled");
            });
            assert_eq!(stop.probes.load(Ordering::Relaxed), 8);
        }
        let stop = Running::new(8);
        std::thread::scope(|scope| {
            scope.spawn(|| stop.signal_at_probe());
            // ToolModuleHost takes &self. A reference wrapper delegates to
            // the same invocation state without competing for &mut access.
            struct Host<'a>(&'a Running);
            impl ToolModuleHost for Host<'_> {
                fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
                    ToolModuleHost::is_cancelled(self.0)
                }
            }
            let response: Value = serde_json::from_str(
                &SkillTool
                    .invoke_json(
                        call.into(),
                        serde_json::to_string(&context()).unwrap(),
                        &mut Host(&stop),
                    )
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(response["ok"], false);
            assert_eq!(response["error"], "skill canceled");
        });
        assert_eq!(stop.probes.load(Ordering::Relaxed), 8);
        let error = SkillTool
            .invoke_json(
                call.into(),
                serde_json::to_string(&context()).unwrap(),
                &mut Failing(AtomicUsize::new(0)),
            )
            .unwrap_err();
        assert_eq!(error.message, "fixture probe failed");
        let response: Value = serde_json::from_str(
            &SkillTool
                .invoke_json(
                    call.into(),
                    serde_json::to_string(&context()).unwrap(),
                    &mut normal,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["output"], "Instructions");
    }
}
