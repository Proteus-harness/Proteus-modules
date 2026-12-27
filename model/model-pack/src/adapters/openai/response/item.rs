//! Parse one provider output item; response-level fallback belongs to response.rs.
use crate::{
    domain::{
        Citation, FileSearchResult, HostedToolActivity, HostedToolStatus, ToolCall,
        ToolCallSurface, WebSearchAction, WebSearchSource,
    },
    model_standard::{
        CanonicalMessage, CanonicalPart, ContentPart, MessagePhase, MessageRole, PartProvenance,
        PartScope,
    },
};
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

pub(crate) enum ItemPhase {
    FromMessage,
    Parsed(Option<MessagePhase>),
}

pub(crate) fn parse_output_item(
    item: &Value,
    calls: Option<&mut Vec<ToolCall>>,
    phase: ItemPhase,
) -> Result<Option<CanonicalMessage>> {
    let part = match item.get("type").and_then(Value::as_str) {
        Some("message") => return parse_message(item, phase).map(Some),
        Some("reasoning") => {
            let text = reasoning_summary(item);
            let signature = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if text.is_empty() && signature.is_none() {
                return Ok(None);
            }
            ContentPart::Reasoning { text, signature }
        }
        _ if super::super::reasoning::is_timing_item(item) => ContentPart::Opaque {
            format: super::super::reasoning::TIMING_FORMAT.to_owned(),
            data: item.clone(),
        },
        Some("compaction" | "compaction_summary") => ContentPart::Opaque {
            format: super::super::compaction::FORMAT.to_owned(),
            data: super::super::compaction::canonical_item(item)?,
        },
        Some("video_read_call" | "video_metadata_call") if item["execution"] == "client" => {
            let call = super::super::video::client_call(item)?;
            if let Some(calls) = calls {
                calls.push(call.clone());
            }
            ContentPart::ToolCall { call }
        }
        Some(kind @ ("function_call" | "custom_tool_call")) => {
            let call_id = required_call_field(item, "call_id", kind)?;
            let name = required_call_field(item, "name", kind)?;
            let call = if kind == "function_call" {
                let raw = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                let args =
                    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()));
                ToolCall::new(call_id, name, args).with_raw_arguments(raw.to_owned())
            } else {
                let input = required_call_field(item, "input", kind)?;
                ToolCall::new(call_id, name, json!({"input": input}))
                    .with_surface(ToolCallSurface::Freeform)
            };
            // Only terminal responses need the separate ordered list of calls.
            if let Some(calls) = calls {
                calls.push(call.clone());
            }
            ContentPart::ToolCall { call }
        }
        Some(kind @ ("web_search_call" | "file_search_call")) => ContentPart::HostedToolActivity {
            activity: parse_hosted_activity(item, kind)?,
        },
        _ => return Ok(None),
    };
    Ok(Some(CanonicalMessage::new(
        MessageRole::Assistant,
        vec![part],
    )))
}

fn parse_message(item: &Value, phase: ItemPhase) -> Result<CanonicalMessage> {
    if item.get("role").and_then(Value::as_str) != Some("assistant") {
        return Err(anyhow!("OpenAI output message must use assistant role"));
    }
    let content = item.get("content").and_then(Value::as_array);
    if let Some([block]) = content.map(Vec::as_slice)
        && block["type"] == "output_text"
        && let Some(text) = block.get("text").and_then(Value::as_str)
    {
        let mut citations = Vec::new();
        parse_annotations(block, |citation| citations.push(citation))?;
        let mut message = if citations.is_empty() {
            CanonicalMessage::text(MessageRole::Assistant, text)
        } else {
            // Collect the smaller citation payloads, then build canonical
            // parts once at their exact length, without an enum-sized staging Vec.
            let parts = std::iter::once(ContentPart::Text {
                text: text.to_owned(),
            })
            .chain(
                citations
                    .into_iter()
                    .map(|citation| ContentPart::Citation { citation }),
            )
            .map(|payload| {
                CanonicalPart::new(PartProvenance::Model, PartScope::Conversation, payload)
            })
            .collect();
            CanonicalMessage::from_parts(MessageRole::Assistant, parts)
        };
        message.phase = item_phase(item, phase)?;
        return Ok(message);
    }

    let mut parts = Vec::new();
    let mut refusal_parts = Vec::new();
    if let Some(content) = content {
        for content_item in content {
            match content_item.get("type").and_then(Value::as_str) {
                Some("output_text") => {
                    if let Some(text) = content_item.get("text").and_then(Value::as_str) {
                        parts.push(ContentPart::Text {
                            text: text.to_owned(),
                        });
                        parse_annotations(content_item, |citation| {
                            parts.push(ContentPart::Citation { citation });
                        })?;
                    }
                }
                Some("refusal") => {
                    let text = required_string(content_item, "refusal", "refusal content")?;
                    refusal_parts.push(parts.len());
                    parts.push(ContentPart::Text { text });
                }
                _ => {}
            }
        }
    }
    let mut message = CanonicalMessage::new(MessageRole::Assistant, parts);
    if !refusal_parts.is_empty() {
        message.metadata = json!({"refusal_part_indices": refusal_parts}).into();
    }
    message.phase = item_phase(item, phase)?;
    Ok(message)
}

fn item_phase(item: &Value, phase: ItemPhase) -> Result<Option<MessagePhase>> {
    match phase {
        ItemPhase::FromMessage => parse_message_phase(item),
        ItemPhase::Parsed(phase) => Ok(phase),
    }
}

fn reasoning_summary(item: &Value) -> String {
    let parts = item
        .get("summary")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|summary| summary.get("type").and_then(Value::as_str) == Some("summary_text"))
        .filter_map(|summary| summary.get("text").and_then(Value::as_str));
    crate::adapters::context_render::join_paragraphs(String::new(), parts)
}

fn required_call_field<'a>(item: &'a Value, field: &str, kind: &str) -> Result<&'a str> {
    item.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("{kind} missing {field}"))
}

pub(crate) fn parse_message_phase(item: &Value) -> Result<Option<MessagePhase>> {
    match item.get("phase") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(phase)) if phase == "commentary" => Ok(Some(MessagePhase::Commentary)),
        Some(Value::String(phase)) if phase == "final_answer" => {
            Ok(Some(MessagePhase::FinalAnswer))
        }
        Some(Value::String(phase)) => Err(anyhow!("unknown OpenAI message phase '{phase}'")),
        Some(_) => Err(anyhow!("OpenAI message phase must be a string or null")),
    }
}

fn parse_annotations(content: &Value, mut append: impl FnMut(Citation)) -> Result<()> {
    let Some(annotations) = content.get("annotations") else {
        return Ok(());
    };
    let annotations = annotations
        .as_array()
        .ok_or_else(|| anyhow!("output_text annotations must be an array"))?;
    for annotation in annotations {
        let citation = match annotation.get("type").and_then(Value::as_str) {
            Some("url_citation") => Citation::Url {
                start_index: required_u32(annotation, "start_index", "url_citation")?,
                end_index: required_u32(annotation, "end_index", "url_citation")?,
                title: required_string(annotation, "title", "url_citation")?,
                url: required_string(annotation, "url", "url_citation")?,
            },
            Some("file_citation") => Citation::File {
                index: required_u32(annotation, "index", "file_citation")?,
                file_id: required_string(annotation, "file_id", "file_citation")?,
                filename: required_string(annotation, "filename", "file_citation")?,
            },
            _ => continue,
        };
        append(citation);
    }
    Ok(())
}

fn parse_web_search_action(action: &Value) -> Result<WebSearchAction> {
    match action["type"].as_str().unwrap_or("unknown") {
        "search" => Ok(WebSearchAction::Search {
            queries: search_queries(action)?,
            sources: hosted_rows(
                &action["sources"],
                "web_search_call action.sources must be an array",
                web_search_source,
            )?,
        }),
        "open_page" => Ok(WebSearchAction::OpenPage {
            url: required_string(action, "url", "web_search_call open_page action")?,
        }),
        "find_in_page" => Ok(WebSearchAction::FindInPage {
            url: required_string(action, "url", "web_search_call find_in_page action")?,
            pattern: required_string(action, "pattern", "web_search_call find_in_page action")?,
        }),
        other => Ok(WebSearchAction::Unknown {
            name: other.to_owned(),
            raw: action.clone(),
        }),
    }
}

fn search_queries(action: &Value) -> Result<Vec<String>> {
    let mut queries = Vec::new();
    let mut add = |query: &str| {
        if !queries.iter().any(|existing| existing == query) {
            queries.push(query.to_owned());
        }
    };
    // Web queries distinguish omitted from null and merge the singular form last.
    if let Some(values) = action.get("queries") {
        for value in values
            .as_array()
            .context("web_search_call action.queries must be an array")?
        {
            add(value
                .as_str()
                .context("web_search_call action.queries entries must be strings")?);
        }
    }
    if let Some(value) = action.get("query") {
        add(value
            .as_str()
            .context("web_search_call action.query must be a string")?);
    }
    Ok(queries)
}

fn web_search_source(source: &Value) -> Result<WebSearchSource> {
    Ok(WebSearchSource::new(
        required_string(source, "url", "web_search source")?,
        optional_string(source, "title", "web_search source")?,
        optional_string(source, "type", "web_search source")?,
    ))
}

fn parse_hosted_activity(item: &Value, kind: &str) -> Result<HostedToolActivity> {
    let id = required_string(item, "id", kind)?;
    let status = match item["status"].as_str().unwrap_or("unknown") {
        "in_progress" => HostedToolStatus::InProgress,
        "searching" => HostedToolStatus::Searching,
        "completed" => HostedToolStatus::Completed,
        "failed" => HostedToolStatus::Failed,
        other => HostedToolStatus::Unknown(other.to_owned()),
    };
    if kind == "web_search_call" {
        let action = match item.get("action") {
            Some(action @ Value::Object(_)) => parse_web_search_action(action)?,
            None | Some(Value::Null) => WebSearchAction::Unknown {
                name: "missing".to_owned(),
                raw: Value::Null,
            },
            Some(_) => return Err(anyhow!("web_search_call action must be an object or null")),
        };
        return Ok(HostedToolActivity::WebSearch { id, status, action });
    }
    Ok(HostedToolActivity::FileSearch {
        id,
        status,
        queries: hosted_rows(
            &item["queries"],
            "file_search_call queries must be an array or null",
            |value| {
                value
                    .as_str()
                    .context("file_search_call queries entries must be strings")
                    .map(str::to_owned)
            },
        )?,
        results: hosted_rows(
            &item["results"],
            "file_search_call results must be an array or null",
            file_search_result,
        )?,
    })
}

fn file_search_result(result: &Value) -> Result<FileSearchResult> {
    let score = result
        .get("score")
        .map(|v| {
            v.as_f64()
                .context("file_search result score must be a number")
        })
        .transpose()?;
    Ok(FileSearchResult::new(
        required_string(result, "file_id", "file_search result")?,
        optional_string(result, "filename", "file_search result")?,
        score,
        optional_string(result, "text", "file_search result")?,
        result["attributes"].clone(),
    ))
}

// These optional arrays allow both omission and null, but never skip a malformed entry.
fn hosted_rows<T>(
    value: &Value,
    error: &'static str,
    parse: impl Fn(&Value) -> Result<T>,
) -> Result<Vec<T>> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(rows) => rows.iter().map(parse).collect(),
        _ => Err(anyhow!(error)),
    }
}

fn required_string(value: &Value, field: &str, context: &str) -> Result<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{context} missing string field '{field}'"))
}

fn optional_string(value: &Value, field: &str, context: &str) -> Result<Option<String>> {
    match value.get(field) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(anyhow!("{context} field '{field}' must be a string")),
    }
}

fn required_u32(value: &Value, field: &str, context: &str) -> Result<u32> {
    let raw = value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("{context} missing integer field '{field}'"))?;
    u32::try_from(raw).map_err(|_| anyhow!("{context} field '{field}' exceeds u32"))
}

#[test]
fn single_visible_block_keeps_citations_part_semantics_and_phase_error_order() {
    let mut row = json!({
        "type": "message", "role": "assistant", "phase": "commentary",
        "content": [{
            "type": "output_text", "text": "результат 🦀",
            "annotations": [
                {"type":"future_annotation","anything":null},
                {"type":"file_citation","index":7,"file_id":"fixture","filename":"проект.md"},
                {"type":"url_citation","start_index":0,"end_index":5,"title":"Справка",
                 "url":"https://example.invalid/reference"}
            ]
        }]
    });
    let message = parse_message(&row, ItemPhase::FromMessage).unwrap();
    assert_eq!(message.phase, Some(MessagePhase::Commentary));
    assert!(matches!(
        &message.parts[0].payload, ContentPart::Text { text } if text == "результат 🦀"
    ));
    assert!(matches!(
        &message.parts[1].payload, ContentPart::Citation {
            citation: Citation::File { index: 7, filename, .. },
        } if filename == "проект.md"
    ));
    assert!(matches!(
        &message.parts[2].payload,
        ContentPart::Citation {
            citation: Citation::Url {
                start_index: 0,
                end_index: 5,
                ..
            },
        }
    ));
    assert_eq!(message.parts.len(), 3);
    for part in message.parts.iter() {
        assert_eq!(part.provenance, PartProvenance::Model);
        assert_eq!(part.scope, PartScope::Conversation);
    }
    assert_eq!(
        parse_message(&row, ItemPhase::Parsed(None)).unwrap().phase,
        None
    );

    row["phase"] = json!("wrong-phase");
    row["content"][0]["annotations"][2]["title"] = json!(3);
    assert_eq!(
        parse_message(&row, ItemPhase::FromMessage)
            .unwrap_err()
            .to_string(),
        "url_citation missing string field 'title'"
    );
}
