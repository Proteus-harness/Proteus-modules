//! Restore negotiated Workflow and hook openings before the module sees them.
//! Never build per-reference JSON envelopes; one bounded page buffer is reused.
use super::history_runs::MAX_REFS;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use proteus_contracts::{
    contracts::{HISTORY_REF_KEY, ProcessWorkflowInput},
    domain::MessageId,
    model_standard::{CanonicalMessage as Row, MessagePhase, MessageRole},
};
use serde_json::Value;

pub(super) const WORKFLOW: &str = "workflow.ref_pages.v1";
pub(super) const HOOK: &str = "hook.ref_pages.v1";

const MAX_PAGE: usize = 256;
const LABEL_BUDGET: usize = 4 * 1024 * 1024;
const MIN_BYTES: usize = 16 + 2 + 32 + 4 + 4;

fn take<const N: usize>(src: &mut &[u8]) -> Result<[u8; N]> {
    let (v, tail) = src.split_first_chunk::<N>().context("truncated ref page")?;
    *src = tail;
    Ok(*v)
}

fn label(src: &mut &[u8], remaining: &mut usize) -> Result<Option<String>> {
    let len = u32::from_le_bytes(take(src)?);
    if len == u32::MAX {
        return Ok(None);
    }
    let len = len as usize;
    *remaining = remaining.checked_sub(len).context("oversized ref labels")?;
    let (value, tail) = src.split_at_checked(len).context("truncated ref label")?;
    *src = tail;
    Ok(Some(std::str::from_utf8(value)?.to_owned()))
}

fn decode_rows(wire: Vec<Value>, expected: usize) -> Result<Vec<Row>> {
    ensure!(
        expected >= wire.len() && expected - wire.len() <= MAX_REFS,
        "invalid reference count"
    );
    let mut out = Vec::with_capacity(expected.min(MAX_REFS));
    let empty = Row::new(MessageRole::Assistant, vec![]);
    let mut remaining = LABEL_BUDGET;
    let mut count = 0;
    let mut buf = Vec::new();
    for value in wire {
        let Value::String(encoded) = value else {
            let row: Row = super::decode(value)?;
            ensure!(!row.metadata.is_history_ref(), "mixed reference encodings");
            out.push(row);
            continue;
        };
        ensure!(
            !encoded.is_empty()
                && encoded.len() <= 4 * (MAX_PAGE * MIN_BYTES + remaining).div_ceil(3),
            "bad ref page size"
        );
        buf.clear();
        STANDARD.decode_vec(encoded, &mut buf)?;
        let mut bytes = buf.as_slice();
        let mut page = 0;
        while !bytes.is_empty() {
            page += 1;
            count += 1;
            ensure!(
                page <= MAX_PAGE && count <= MAX_REFS && out.len() < expected,
                "oversized ref page"
            );
            let id = MessageId::from_bytes(take(&mut bytes)?);
            let [role, phase] = take(&mut bytes)?;
            let mut row = empty.clone().with_id(id);
            row.role = match role {
                0 => MessageRole::Assistant,
                1 => MessageRole::Tool,
                _ => bail!("invalid reference role"),
            };
            row.phase = match phase {
                0 => None,
                1 => Some(MessagePhase::Commentary),
                2 => Some(MessagePhase::FinalAnswer),
                _ => bail!("invalid reference phase"),
            };
            let digest = take::<32>(&mut bytes)?;
            row.name = label(&mut bytes, &mut remaining)?;
            row.tool_call_id = label(&mut bytes, &mut remaining)?;
            // Keep the pinned SDK's checked metadata constructor.
            let mut hex = String::with_capacity(64);
            const DIGITS: &[u8; 16] = b"0123456789abcdef";
            for b in digest {
                hex.push(DIGITS[(b >> 4) as usize] as char);
                hex.push(DIGITS[(b & 15) as usize] as char);
            }
            let mut metadata = serde_json::Map::new();
            metadata.insert(HISTORY_REF_KEY.to_owned(), Value::String(hex));
            row.metadata = Value::Object(metadata).into();
            out.push(row);
        }
    }
    ensure!(
        out.len() == expected && super::history_runs::eligible(&out),
        "invalid ref page opening"
    );
    Ok(out)
}

pub(super) fn take_rows(params: &mut Value, path: &str) -> Result<Vec<Row>> {
    let count = params
        .as_object_mut()
        .and_then(|p| p.remove("ref_pages"))
        .and_then(|n| n.as_u64())
        .context("invalid ref page count")?;
    let wire = params
        .pointer_mut(path)
        .and_then(Value::as_array_mut)
        .context("missing ref page history")?;
    decode_rows(std::mem::take(wire), usize::try_from(count)?)
}

pub(super) fn workflow(mut params: Value, allowed: bool) -> Result<ProcessWorkflowInput> {
    if params.get("ref_pages").is_none() {
        return super::decode(params);
    }
    ensure!(allowed, "workflow.ref_pages.v1 was not negotiated");
    let history = take_rows(&mut params, "/history")?;
    let mut input: ProcessWorkflowInput = super::decode(params)?;
    ensure!(
        input.runtime.continuation.is_none(),
        "unexpected continuation with ref pages"
    );
    input.history = history;
    Ok(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record() -> Vec<u8> {
        let mut bytes = vec![7; 16];
        bytes.extend([1, 2]);
        bytes.extend([0xab; 32]);
        bytes.extend(u32::MAX.to_le_bytes());
        bytes.extend(4u32.to_le_bytes());
        bytes.extend("🦀".as_bytes());
        bytes
    }
    fn page(bytes: &[u8]) -> Value {
        Value::String(STANDARD.encode(bytes))
    }

    #[test]
    fn pages_keep_insertions_repeated_ids_empty_names_and_unicode() {
        let bytes = record();
        let mut other = bytes[..50].to_vec();
        other[16] = 0;
        other[17] = 1;
        other.extend(0u32.to_le_bytes());
        other.extend(u32::MAX.to_le_bytes());
        let visible = Row::text(MessageRole::User, "не архивировать");
        let rows = decode_rows(
            vec![
                page(&bytes.repeat(MAX_PAGE)),
                page(&bytes),
                json!(visible),
                page(&other),
            ],
            MAX_PAGE + 3,
        )
        .unwrap();
        let mut expected = Row::new(MessageRole::Tool, vec![])
            .with_id(MessageId::from_bytes([7; 16]))
            .with_tool_call_id("🦀".into());
        expected.phase = Some(MessagePhase::FinalAnswer);
        expected.metadata = json!({(HISTORY_REF_KEY):"ab".repeat(32)}).into();
        assert!(rows[..=MAX_PAGE].iter().all(|r| r == &expected));
        assert_eq!(rows[MAX_PAGE + 1], visible);
        expected.role = MessageRole::Assistant;
        expected.phase = Some(MessagePhase::Commentary);
        expected.name = Some(String::new());
        expected.tool_call_id = None;
        assert_eq!(rows[MAX_PAGE + 2], expected);
    }

    #[test]
    fn ref_pages_reject_bad_lengths_tags_text_and_unnegotiated_requests() {
        let bytes = record();
        let good = bytes.repeat(32);
        assert!(decode_rows(vec![page(&good)], 32).is_ok());
        for size in [0, 31, 33, usize::MAX] {
            assert!(decode_rows(vec![page(&good)], size).is_err());
        }
        for cut in 0..bytes.len() {
            assert!(decode_rows(vec![page(&good[..bytes.len() * 31 + cut])], 32).is_err());
        }
        for index in [16, 17, 54, 58] {
            let mut bad = good.clone();
            bad[index] = 0xfe;
            assert!(decode_rows(vec![page(&bad)], 32).is_err());
        }
        for bad in [json!(""), json!("#"), json!(null), json!({}), json!(false)] {
            assert!(decode_rows(vec![bad, page(&good)], 33).is_err());
        }
        assert!(decode_rows(vec![page(&bytes.repeat(MAX_PAGE + 1))], MAX_PAGE + 1).is_err());
        let row = decode_rows(vec![page(&good)], 32).unwrap().pop().unwrap();
        assert!(decode_rows(vec![page(&good), json!(row)], 33).is_err());
        let unoffered = json!({"history":[page(&good)],"ref_pages":32});
        assert!(
            workflow(unoffered, false)
                .unwrap_err()
                .to_string()
                .contains("not negotiated")
        );
    }
}
