//! Stateless Responses video reads. The private GUI bridge keeps the recording;
//! every metadata/read call still goes through the normal local tool policy.
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::domain::ToolCall;

const RECORD: &str = "background_gui__record";
const READ: &str = "background_gui__video_read";

// Records belong to one bridge instance and one helper session. No user path,
// arbitrary tool name, URL or provider file ID is accepted as a video source.
fn session(id: &str) -> Option<&str> {
    let (name, token) = id.strip_prefix("pbg_")?.split_once('_')?;
    ((name == "fixed" || (6..=61).contains(&name.len()))
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && token.len() == 32
        && token.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some(name)
}

#[derive(Clone, Copy)]
enum Kind {
    Metadata,
    Frames,
}

fn kind(item: &Value) -> Option<Kind> {
    if item["execution"] != "client" || item["call_id"].as_str()?.is_empty() {
        return None;
    }
    session(item["video_id"].as_str()?)?;
    match item["type"].as_str()? {
        "video_metadata_call" => Some(Kind::Metadata),
        "video_read_call" if item["status"] == "completed" => Some(Kind::Frames),
        _ => None,
    }
}

pub(super) fn client_call(item: &Value) -> Result<ToolCall> {
    kind(item).context("invalid or incomplete client video call")?;
    let id = item["video_id"].as_str().unwrap();
    let name = session(id).unwrap();
    let raw = serde_json::to_string(item)?;
    ensure!(raw.len() <= 4096, "oversized video read request");
    let mut args = json!({"video_id":id, "native":raw});
    if name != "fixed" {
        args["session"] = name.into();
    }
    Ok(ToolCall::new(item["call_id"].as_str().unwrap(), READ, args))
}

fn output(kind: Kind, data: &mut Value) -> Option<Value> {
    match kind {
        Kind::Metadata => {
            let info: Value = serde_json::from_str(data.as_str()?).ok()?;
            (info["duration_seconds"].as_f64()? > 0.0
                && info["width"].as_u64()? > 0
                && info["height"].as_u64()? > 0
                && info["source_fps"].as_f64()? > 0.0
                && info["has_audio"] == false)
                .then_some(info)
        }
        Kind::Frames => {
            let (header, frames) = data.as_array_mut()?.split_first_mut()?;
            let info: Value = serde_json::from_str(header["text"].as_str()?).ok()?;
            let times = info["timestamps"].as_array()?;
            if times.len() != frames.len() || !(1..=12).contains(&frames.len()) {
                return None;
            }
            let mut prev = -1.0;
            let mut result = Vec::with_capacity(frames.len());
            for (time, frame) in times.iter().zip(frames) {
                let stamp = time.as_f64()?;
                if stamp < 0.0
                    || stamp <= prev
                    || frame["type"] != "input_image"
                    || !frame["image_url"]
                        .as_str()?
                        .starts_with("data:image/jpeg;base64,")
                {
                    return None;
                }
                prev = stamp;
                let mut entry = json!({"timestamp_seconds":time});
                entry["image_url"] = frame["image_url"].take();
                result.push(entry);
            }
            let mut value = Value::default();
            value["frames"] = Value::Array(result);
            Some(value)
        }
    }
}

fn reference(id: &str) -> Value {
    json!({"type":"message", "role":"user", "content":[{
        "type":"input_video_reference", "execution":"client", "video_id":id
    }]})
}

// Interpret only the opt-in MCP schema. For older models / --video the same
// history remains ordinary function_call + timestamped tool images.
pub(super) fn attach(body: &mut Value) {
    if body["model"] != "gpt-6.3-astra" {
        return;
    }
    let Some(tools) = body["tools"].as_array() else {
        return;
    };
    let Some(index) = tools.iter().position(|t| {
        t["name"] == READ
            && t["type"] == "function"
            && t["parameters"]["properties"]["native"]["type"] == "string"
    }) else {
        return;
    };
    let mut recordings = HashSet::new();
    let mut pending = HashMap::new();
    let mut refs = HashSet::new();
    let items = body["input"].as_array_mut().unwrap();
    let mut pos = 0;
    while pos < items.len() {
        let item = &mut items[pos];
        let mut insert = None;
        match item["type"].as_str() {
            Some("function_call") if item["name"] == RECORD => {
                recordings.insert(item["call_id"].clone());
            }
            Some("function_call") if item["name"] == READ => {
                if let Some(args) = item["arguments"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    && let Some(call) = args["native"]
                        .as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    && let Some(ty) = kind(&call)
                    && call["call_id"] == item["call_id"]
                    && call["video_id"] == args["video_id"]
                {
                    pending.insert(call["call_id"].clone(), ty);
                    // Reintroduce the reference after history compaction.
                    if refs.insert(call["video_id"].clone()) {
                        insert = Some((pos, reference(call["video_id"].as_str().unwrap())));
                    }
                    *item = call;
                }
            }
            Some("function_call_output") if recordings.remove(&item["call_id"]) => {
                if let Some(data) = item["output"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    && let Some(id) = data["video_id"].as_str()
                    && session(id).is_some()
                    && refs.insert(data["video_id"].clone())
                {
                    insert = Some((pos + 1, reference(id)));
                }
            }
            Some("function_call_output") => {
                if let Some(ty) = pending.remove(&item["call_id"]) {
                    item["type"] = match ty {
                        Kind::Metadata => "video_metadata_call_output",
                        Kind::Frames => "video_read_call_output",
                    }
                    .into();
                    item["execution"] = "client".into();
                    if matches!(ty, Kind::Frames) {
                        item["status"] = "completed".into();
                    }
                    item["output"] = output(ty,&mut item["output"]).unwrap_or_else(||
                        "Recording unavailable or read failed. Try fewer frames, a smaller size or a new recording.".into());
                }
            }
            _ => (),
        }
        if let Some((at, row)) = insert {
            items.insert(at, row);
            pos += 1;
        }
        pos += 1;
    }
    if !refs.is_empty() {
        body["tools"][index] = json!({"type":"video_read","execution":"client"});
        if body["tool_choice"]["name"] == READ {
            body["tool_choice"] = json!({"type":"video_read"});
        }
        let include = body["include"].as_array_mut().unwrap();
        if !include
            .iter()
            .any(|key| key == "reasoning.encrypted_content")
        {
            include.push("reasoning.encrypted_content".into());
        }
    }
}

#[cfg(test)]
mod tests;
