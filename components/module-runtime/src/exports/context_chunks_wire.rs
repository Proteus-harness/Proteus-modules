//! Large provider replies already own their context text.
use anyhow::{Context, Result, ensure};
use proteus_canonical_wire::{restore_string, take_compact_string};
use proteus_contracts::{contracts::ProcessContextChunksResponse, domain::ContextChunk};
use serde_json::Value;

pub(super) fn finish(chunks: Vec<ContextChunk>) -> Result<Value> {
    const MIN_PAYLOAD_BYTES: usize = 64 * 1024;
    let mut bytes = 0usize;
    if !chunks.iter().any(|chunk| {
        bytes = bytes.saturating_add(chunk.content.len());
        bytes >= MIN_PAYLOAD_BYTES
    }) {
        return Ok(serde_json::to_value(ProcessContextChunksResponse::new(
            chunks,
        ))?);
    }
    let mut response = serde_json::to_value(ProcessContextChunksResponse::new(Vec::new()))?;
    let result = response
        .get_mut("result")
        .and_then(Value::as_array_mut)
        .context("serialized context provider reply omitted its chunks")?;
    ensure!(
        result.is_empty(),
        "serialized context provider chunks slot changed"
    );
    result.reserve_exact(chunks.len());
    for mut chunk in chunks {
        // Release each typed row as it reaches the wire. Rebuild strings with
        // spare capacity, but never copy a large compact content allocation.
        let content = take_compact_string(&mut chunk.content);
        let mut encoded = serde_json::to_value(chunk)?;
        if let Some(text) = content {
            restore_string(
                encoded.get_mut("content"),
                text,
                "serialized context chunk omitted its content",
                "serialized context chunk content slot changed",
            )?;
        }
        result.push(encoded);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::domain::ContextRenderMode;
    use serde_json::json;

    #[test]
    fn chunks_keep_order_types_and_metadata_and_move_only_compact_text() {
        let exact = "данные 🧪\r\n\""
            .repeat(8_192)
            .into_boxed_str()
            .into_string();
        let exact_bytes = exact.as_ptr();
        let mut spare = String::with_capacity(exact.len() * 2);
        spare.push_str(&exact);
        let spare_bytes = spare.as_ptr();
        let chunks = vec![
            ContextChunk::new("empty", ""),
            ContextChunk::new("memory:note", exact)
                .with_metadata(json!({"content": "opaque", "extras": [1, null, false]}))
                .with_render_mode(ContextRenderMode::Verbatim)
                .with_score(0.85)
                .with_path("путь/例.json".into()),
            ContextChunk::new("spare", spare).with_score(f32::NAN),
            ContextChunk::new("small", "\u{0000}\t\"other"),
        ];
        let expected =
            serde_json::to_value(ProcessContextChunksResponse::new(chunks.clone())).unwrap();
        let actual = finish(chunks).unwrap();
        assert!(serde_json::to_vec(&actual).unwrap() == serde_json::to_vec(&expected).unwrap());
        let result = actual["result"].as_array().unwrap();
        assert_eq!(result[1]["content"].as_str().unwrap().as_ptr(), exact_bytes);
        assert_ne!(result[2]["content"].as_str().unwrap().as_ptr(), spare_bytes);
        assert!(result[2]["score"].is_null());
        assert_eq!(finish(vec![]).unwrap(), json!({"result": []}));
    }

    #[cfg(unix)]
    #[test]
    fn an_unencodable_path_is_still_a_serializer_error_on_the_large_route() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let chunks = vec![
            ContextChunk::new("large", "я".repeat(64 * 1024)),
            ContextChunk::new("path", "text")
                .with_path(OsString::from_vec(vec![0xff, 0x61]).into()),
        ];
        let expected =
            serde_json::to_value(ProcessContextChunksResponse::new(chunks.clone())).unwrap_err();
        assert_eq!(
            finish(chunks).unwrap_err().to_string(),
            expected.to_string()
        );
    }
}
