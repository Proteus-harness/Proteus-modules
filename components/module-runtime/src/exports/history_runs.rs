//! Wire-only references to runs of v1 stubs. The bound sequence contains no
//! bodies. The sender can split a run around an insertion but cannot choose
//! a source offset, skip an entry or expand the same entry twice.
use anyhow::{Result, ensure};
use proteus_contracts::{
    contracts::HISTORY_REF_KEY,
    model_standard::{CanonicalMessage as Row, MessageRole},
};

const MIN_REFS: usize = 32;
pub(super) const MAX_REFS: usize = 32_768;

fn stub(row: &Row) -> bool {
    row.metadata.history_ref_digest().is_some()
        && row.parts.is_empty()
        && matches!(row.role, MessageRole::Assistant | MessageRole::Tool)
}

// One bounded slot per export. In addition to the row count, cap the
// variable-size names and call IDs retained by an idle hook process.
fn count_references(rows: &[Row], mut visit: impl FnMut(usize)) -> Option<usize> {
    if rows.len() < MIN_REFS {
        return None;
    }
    let mut count = 0;
    let mut remaining = 4 * 1024 * 1024usize;
    for (index, row) in rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.metadata.is_history_ref())
    {
        if !stub(row) {
            return None;
        }
        count += 1;
        let bytes = row.name.as_ref().map_or(0, |s| s.len())
            + row.tool_call_id.as_ref().map_or(0, |s| s.as_str().len());
        if count > MAX_REFS || bytes > remaining {
            return None;
        }
        remaining -= bytes;
        visit(index);
    }
    (count >= MIN_REFS).then_some(count)
}

pub(super) fn eligible(rows: &[Row]) -> bool {
    count_references(rows, |_| {}).is_some()
}

fn marker(first: &Row, count: usize) -> Row {
    let mut row = first.clone();
    row.metadata = serde_json::json!({(HISTORY_REF_KEY): {
        "run_v1": count, "first": first.metadata[HISTORY_REF_KEY]
    }})
    .into();
    row
}

pub(super) fn packed(rows: &[Row]) -> Option<Vec<Row>> {
    let mut adjacent = 0;
    let mut next = None;
    let refs = count_references(rows, |index| {
        adjacent += usize::from(next == Some(index));
        next = Some(index + 1);
    })?;

    // The pinned SDK skips checkpoint_input below 16 rows. Preserve at
    // least that many by limiting how many references we collapse. Count
    // references only, so request inserts cannot change the opening split.
    const CHECKPOINT_ROWS: usize = 16;
    let mut budget = refs - CHECKPOINT_ROWS;
    let removed = adjacent.min(budget);
    // Alternating user/assistant history may have thousands of stubs, but
    // isolated stubs cannot shrink a request. Do not clone a discarded page.
    if removed < MIN_REFS / 2 {
        return None;
    }
    let mut result = Vec::with_capacity(rows.len() - removed);
    let mut rest = rows;
    while let Some(first) = rest.first() {
        if budget == 0 {
            result.extend_from_slice(rest);
            break;
        }
        if !stub(first) {
            result.push(first.clone());
            rest = &rest[1..];
            continue;
        }
        let count = rest.iter().take(budget + 1).take_while(|r| stub(r)).count();
        budget -= count - 1;
        if count == 1 {
            result.push(first.clone());
        } else {
            result.push(marker(first, count));
        }
        rest = &rest[count..];
    }
    debug_assert_eq!(result.len(), rows.len() - removed);
    Some(result)
}

pub(super) fn has_runs(rows: &[Row]) -> bool {
    rows.iter().any(|r| {
        r.metadata.is_history_ref()
            && r.metadata.history_ref_digest().is_none()
            && r.metadata[HISTORY_REF_KEY].get("run_v1").is_some()
    })
}

pub(super) fn expanded(rows: &[Row], opening: &[Row]) -> Result<Vec<Row>> {
    let mut source = opening.iter().filter(|r| stub(r));
    let mut result = Vec::with_capacity(rows.len() + opening.len().min(MAX_REFS));
    let mut used = 0;
    for row in rows {
        if !row.metadata.is_history_ref() {
            result.push(row.clone());
            continue;
        }
        let first = source
            .next()
            .ok_or_else(|| anyhow::anyhow!("unknown history run"))?;
        if row == first {
            used += 1;
            result.push(first.clone());
            continue;
        }
        let count = row.metadata[HISTORY_REF_KEY]["run_v1"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (2..=MAX_REFS).contains(n))
            .ok_or_else(|| anyhow::anyhow!("invalid history run length"))?;
        used += count;
        ensure!(
            used <= MAX_REFS && *row == marker(first, count),
            "invalid history run anchor"
        );
        result.push(first.clone());
        for _ in 1..count {
            let next = source
                .next()
                .ok_or_else(|| anyhow::anyhow!("history run exceeds opening"))?;
            result.push(next.clone());
        }
    }
    ensure!(
        used <= MAX_REFS && source.next().is_none(),
        "incomplete history runs"
    );
    Ok(result)
}

// Optional wire feature. No new method or dependency on a newer SDK.
pub(super) const FEATURE: &str = "proteus.history_runs.v1";

// Optional alongside FEATURE; older hosts and the pinned SDK need no changes.
pub(super) const COMPACT_REFS: &str = "hook.compact_refs.v1";

// The handshake changes only the representation of existing v1 stubs.
// Consume the wire array before deserializing the tagged HookEvent: don't
// build a second untyped tree for the whole opening.
pub(super) fn take_opening(params: &mut serde_json::Value) -> Result<Vec<Row>> {
    use proteus_contracts::{
        domain::{CallId, MessageId},
        model_standard::MessagePhase,
    };
    use serde_json::Value;
    #[derive(serde::Deserialize)]
    struct Stub(
        MessageId,
        MessageRole,
        Option<MessagePhase>,
        Option<String>,
        Option<CallId>,
        String,
    );
    let field = params
        .pointer_mut("/event/input/messages")
        .ok_or_else(|| anyhow::anyhow!("missing compact hook input"))?;
    let Value::Array(wire) = field.take() else {
        anyhow::bail!("invalid compact hook input")
    };
    *field = Value::Array(Vec::new());
    let empty = Row::new(MessageRole::Assistant, vec![]);
    let mut rows = Vec::with_capacity(wire.len().min(MAX_REFS));
    let mut count = 0;
    for item in wire {
        if item.is_array() {
            count += 1;
            ensure!(count <= MAX_REFS, "too many compact references");
            let Stub(id, role, phase, name, call_id, digest) = serde_json::from_value(item)?;
            let mut row = empty.clone().with_id(id);
            row.role = role;
            row.phase = phase;
            row.name = name;
            row.tool_call_id = call_id;
            // One temporary metadata map at a time. The canonical type checks
            // the exact lowercase digest and retains only its compact form.
            let mut metadata = serde_json::Map::new();
            metadata.insert(HISTORY_REF_KEY.to_owned(), Value::String(digest));
            row.metadata = Value::Object(metadata).into();
            ensure!(stub(&row), "invalid compact reference");
            rows.push(row);
        } else {
            let row: Row = serde_json::from_value(item)?;
            ensure!(
                !row.metadata.is_history_ref(),
                "mixed history reference encodings"
            );
            rows.push(row);
        }
    }
    ensure!(
        count_references(&rows, |_| {}).is_some(),
        "invalid compact opening"
    );
    Ok(rows)
}

impl super::BoundModule {
    pub(super) fn workflow_runs(&self) -> bool {
        [
            FEATURE,
            super::workflow_tail::FEATURE,
            proteus_contracts::standard_process_authority::WORKFLOW_HISTORY_REFS,
        ]
        .iter()
        .all(|required| self.binding.host_features.iter().any(|f| f == required))
    }

    pub(super) fn hook_runs(&self) -> bool {
        [
            FEATURE,
            super::HOOK_SHARED_CONTEXT_MESSAGES_FEATURE,
            proteus_contracts::contracts::HOOK_INDEXED_HISTORY_FEATURE,
        ]
        .iter()
        .all(|required| self.binding.host_features.iter().any(|f| f == required))
    }
}

use proteus_contracts::contracts::{ExecutionAttribution, HookEvent, HookInput};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct HookHistory(Mutex<Option<(ExecutionAttribution, Arc<[Row]>)>>);

impl HookHistory {
    pub(super) fn restore(&self, input: &mut HookInput) -> Result<bool> {
        let (rows, output) = match &mut input.event {
            HookEvent::BeforeContext { input, output, .. } if !output.changed => {
                (&mut input.messages, Some(&mut output.messages))
            }
            HookEvent::BeforeModel { request, .. } => (&mut request.messages, None),
            _ => return Ok(true),
        };
        if !has_runs(rows) {
            if let Some(count) = count_references(rows, |_| {}) {
                // Admission counted these same immutable rows. An exact-length
                // iterator lets Arc collect straight into its final slice.
                let mut refs = rows.iter().filter(|r| stub(r));
                let cached: Arc<[Row]> = (0..count)
                    .map(|_| refs.next().expect("counted history reference").clone())
                    .collect();
                debug_assert!(refs.next().is_none());
                *self.0.lock().unwrap() = Some((input.attribution, cached));
            }
            return Ok(true);
        }
        let Some((_, source)) = self
            .0
            .lock()
            .unwrap()
            .clone()
            .filter(|(key, _)| *key == input.attribution)
        else {
            return Ok(false);
        };
        let full = expanded(rows, &source)?;
        if let Some(out) = output {
            ensure!(rows == out, "mismatched preparation runs");
            out.clone_from(&full);
        }
        *rows = full;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::{ContextPreparationInput, ContextPreparationOutput},
        domain::new_execution_id,
    };

    fn invocation(rows: Vec<Row>, attribution: ExecutionAttribution) -> HookInput {
        HookInput {
            event: HookEvent::BeforeContext {
                output: ContextPreparationOutput::unchanged(rows.clone()),
                input: ContextPreparationInput::new(rows, None),
                model_capabilities: None,
                target: None,
            },
            attribution,
            cwd: "/synthetic".into(),
            conversation: None,
        }
    }

    #[test]
    fn packed_opening_stays_reusable_with_large_visible_rows_and_insertions() {
        use proteus_contracts::contracts::WorkflowCheckpointPrefix;
        let mut opening: Vec<_> = (0..96)
            .map(|i| {
                let mut row = Row::new(MessageRole::Assistant, vec![]);
                row.metadata = serde_json::json!({(HISTORY_REF_KEY):format!("{i:064x}")}).into();
                row
            })
            .collect();
        let mut visible = Row::text(MessageRole::User, "q".repeat(128 * 1024));
        visible.metadata = serde_json::json!({"score": -0.0}).into();
        opening.push(visible);
        let short = packed(&opening).unwrap();
        assert!(short.len() >= 16 && short.len() < 32);
        assert_eq!(expanded(&short, &opening).unwrap(), opening);
        let prefix = WorkflowCheckpointPrefix::of(&short).unwrap();
        let mut rows = opening.clone();
        rows.insert(0, Row::text(MessageRole::Developer, "context"));
        rows.push(Row::text(MessageRole::Assistant, "tail"));
        assert!(prefix.matches(&packed(&rows).unwrap()[1..]));
        rows[opening.len()].metadata["score"] = serde_json::json!(0.0);
        assert!(!prefix.matches(&packed(&rows).unwrap()[1..]));
    }

    fn compact_params(input: &HookInput) -> serde_json::Value {
        use serde_json::json;
        let mut params = json!(input);
        params["compact_refs"] = json!(true);
        params["reuse_input_messages"] = json!(true);
        params["event"]["output"]["messages"] = json!([]);
        for row in params["event"]["input"]["messages"].as_array_mut().unwrap() {
            if let Some(digest) = row["metadata"].get(HISTORY_REF_KEY) {
                *row = json!([
                    row["id"],
                    row["role"],
                    row["phase"],
                    row["name"],
                    row["tool_call_id"],
                    digest
                ]);
            }
        }
        params
    }

    #[test]
    fn compact_opening_preserves_visible_rows_and_rejects_noncanonical_stubs() {
        use super::super::decode_hook_input;
        use serde_json::{Value, json};
        let mut row = Row::new(MessageRole::Tool, vec![])
            .with_name("чтение")
            .with_tool_call_id("call_🙂".into());
        row.metadata = json!({(HISTORY_REF_KEY):"ab".repeat(32)}).into();
        let mut rows = vec![row; MIN_REFS];
        rows.insert(7, Row::text(MessageRole::User, "строка 🧭"));
        let expected = invocation(rows, ExecutionAttribution::detached(new_execution_id()));
        let params = compact_params(&expected);
        assert_eq!(decode_hook_input(params.clone(), true).unwrap(), expected);
        assert!(decode_hook_input(params.clone(), false).is_err());
        for (pointer, value) in [
            ("/reuse_input_messages", json!(false)),
            ("/compact_refs", Value::Null),
            ("/event/output/changed", json!(true)),
            ("/event/input/messages/0/1", json!("User")),
            ("/event/input/messages/0/5", json!("AB".repeat(32))),
            ("/event/input/messages/0/5", json!({"run_v1":2})),
            ("/event/input/messages/0", json!([])),
            (
                "/event/input/messages/0",
                json!(expected)["event"]["input"]["messages"][0].take(),
            ),
        ] {
            let mut bad = params.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(decode_hook_input(bad, true).is_err(), "{pointer}");
        }
        let mut bad = params;
        bad["event"]["input"]["messages"]
            .as_array_mut()
            .unwrap()
            .pop();
        assert!(decode_hook_input(bad, true).is_err());
    }

    // Deliberately independent fixture: this probe uses nameless, phase-less
    // assistant references around ordinary messages. Never page a visible row.
    #[cfg(unix)]
    fn paged_params(input: &HookInput) -> serde_json::Value {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use serde_json::json;
        let HookEvent::BeforeContext { input: context, .. } = &input.event else {
            unreachable!()
        };
        let mut params = json!(input);
        params["ref_pages"] = json!(context.messages.len());
        params["reuse_input_messages"] = json!(true);
        params["event"]["output"]["messages"] = json!([]);
        let mut wire = vec![];
        let mut page = Vec::new();
        for row in &context.messages {
            if let Some(digest) = row.metadata.history_ref_digest() {
                page.extend_from_slice(row.id.as_bytes());
                page.extend([0, 0]);
                page.extend_from_slice(digest);
                page.extend([0xff; 8]);
            } else {
                if !page.is_empty() {
                    wire.push(json!(STANDARD.encode(&page)));
                    page.clear();
                }
                wire.push(json!(row));
            }
        }
        if !page.is_empty() {
            wire.push(json!(STANDARD.encode(page)));
        }
        params["event"]["input"]["messages"] = wire.into();
        params
    }

    #[cfg(unix)]
    #[test]
    fn hook_history_cache_preserves_sdk_miss_learn_and_compact_roundtrip() {
        for negotiated in [false, true] {
            hook_roundtrip(negotiated, false);
            hook_roundtrip(negotiated, true);
        }
    }

    #[cfg(unix)]
    fn hook_roundtrip(negotiated: bool, pages: bool) {
        use crate::ModuleExport;
        use proteus_contracts::{
            contracts::{
                HOOK_INDEXED_HISTORY_FEATURE, HookResponse, PROCESS_HOOK_CONTRACT_VERSION,
                PROCESS_HOOK_INVOKE_METHOD, ProcessComponentExportInitialize,
                ProcessComponentInitialize, ProcessModuleComposition,
            },
            process_module::{HookModule, HookModuleHost, ProcessModuleResult},
        };
        use serde_json::{Value, json};
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixStream,
            thread,
            time::Duration,
        };

        struct Probe(HookInput);
        impl HookModule for Probe {
            fn indexes_history(&self) -> bool {
                true
            }
            fn invoke(
                &self,
                input: &HookInput,
                _: &mut dyn HookModuleHost,
            ) -> ProcessModuleResult<HookResponse> {
                assert_eq!(
                    serde_json::to_vec(input).unwrap(),
                    serde_json::to_vec(&self.0).unwrap()
                );
                Ok(HookResponse::Continue)
            }
            fn invoke_json(
                &self,
                _: String,
                _: &mut dyn HookModuleHost,
            ) -> ProcessModuleResult<String> {
                unreachable!("typed hook")
            }
        }

        let mut opening = Vec::new();
        for i in 0..130 {
            let mut row = Row::new(MessageRole::Assistant, vec![]);
            row.metadata = json!({(HISTORY_REF_KEY):format!("{i:064x}")}).into();
            opening.push(row);
            if i % 8 == 3 {
                opening.push(Row::text(MessageRole::User, "строка 🧭\r\n"));
            }
        }
        let short = packed(&opening).unwrap();
        let attribution = ExecutionAttribution::detached(new_execution_id());
        let full = invocation(opening, attribution);
        let compact = invocation(short, attribution);
        let (host, worker) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut writer = host.try_clone().unwrap();
        let mut reader = BufReader::new(host);
        let expected = full.clone();
        let server = thread::spawn(move || {
            let out = worker.try_clone().unwrap();
            proteus_module_sdk::serve(BufReader::new(worker), out, |binding| {
                Ok(Box::new(ModuleExport::register(
                    binding,
                    |registry, _| {
                        Ok(registry.register_hook(
                            "history-test".into(),
                            Box::new(Probe(expected.clone())),
                        )?)
                    },
                    |_| None,
                )?))
            })
        });
        let mut features = vec![
            HOOK_INDEXED_HISTORY_FEATURE.to_owned(),
            super::super::HOOK_SHARED_CONTEXT_MESSAGES_FEATURE.to_owned(),
            FEATURE.to_owned(),
        ];
        if negotiated {
            features.push(
                if pages {
                    super::super::ref_pages::HOOK
                } else {
                    COMPACT_REFS
                }
                .to_owned(),
            );
        }
        let binding = ProcessComponentExportInitialize::new(
            "hook",
            "history-test",
            PROCESS_HOOK_CONTRACT_VERSION,
            ProcessModuleComposition::OrderedMany,
            json!({}),
            features.clone(),
        );
        let mut exchange = |id: &str, method: &str, params: Value| {
            writeln!(
                writer,
                "{}",
                json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
            )
            .unwrap();
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            serde_json::from_str::<Value>(&line).unwrap()
        };
        let ready = exchange(
            "h:1:0",
            "initialize",
            json!(ProcessComponentInitialize::new(
                "cache-roundtrip",
                [binding]
            )),
        );
        assert_eq!(
            ready["result"]["exports"][0]["module_features"],
            json!(features)
        );
        let mut invoke = |id, input: Value| {
            exchange(
                id,
                PROCESS_HOOK_INVOKE_METHOD,
                json!({
                    "export":{"slot":"hook","module_id":"history-test"},
                    "lineage":{"root_invocation_id":id,"parent_invocation_id":null,"depth":0},
                    "params":input,
                }),
            )
        };
        assert_eq!(
            invoke("h:1:1", json!(compact))["result"]["result"],
            json!(HookResponse::RequireHistory)
        );
        let params = if pages {
            let params = paged_params(&full);
            for (field, value) in [
                ("compact_refs", json!(true)),
                ("ref_pages", json!(1)),
                ("reuse_input_messages", json!(false)),
            ] {
                let mut bad = params.clone();
                bad[field] = value;
                assert!(super::super::decode_hook_input(bad, true).is_err());
            }
            params
        } else {
            compact_params(&full)
        };
        let reply = invoke("h:1:2", params);
        let learned = if negotiated {
            reply
        } else {
            assert!(
                reply.get("error").is_some(),
                "unnegotiated opening accepted: {reply}"
            );
            assert_eq!(
                invoke("h:1:3", json!(compact))["result"]["result"],
                json!(HookResponse::RequireHistory)
            );
            invoke("h:1:4", json!(full))
        };
        assert_eq!(learned["result"]["result"], json!(HookResponse::Continue));
        assert_eq!(invoke("h:1:5", json!(compact))["result"], learned["result"]);
        writer.shutdown(std::net::Shutdown::Both).unwrap();
        drop(reader);
        drop(writer);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn cache_miss_before_invoke_and_replacement_never_reuse_another_turn() {
        let history = HookHistory::default();
        let a = ExecutionAttribution::detached(new_execution_id());
        let b = ExecutionAttribution::detached(new_execution_id());
        let mut opening: Vec<_> = (0..64)
            .map(|i| {
                let mut row = Row::new(MessageRole::Assistant, vec![]);
                row.metadata = serde_json::json!({(HISTORY_REF_KEY):format!("{i:064x}")}).into();
                row
            })
            .collect();
        opening.insert(32, Row::text(MessageRole::User, "visible"));
        let wire = packed(&opening).unwrap();
        let mut compact = invocation(wire.clone(), a);
        assert!(!history.restore(&mut compact).unwrap());
        assert!(
            history
                .restore(&mut invocation(opening.clone(), a))
                .unwrap()
        );
        {
            let cached = history.0.lock().unwrap();
            let refs = &cached.as_ref().unwrap().1;
            assert_eq!(refs.len(), 64);
            assert!(refs.iter().eq(opening.iter().filter(|row| stub(row))));
        }
        assert!(!history.restore(&mut invocation(wire.clone(), b)).unwrap());
        assert!(history.restore(&mut compact).unwrap());
        let HookEvent::BeforeContext { input, output, .. } = compact.event else {
            panic!()
        };
        assert_eq!(input.messages, opening);
        assert_eq!(output.messages, opening);
        let mut mismatch = invocation(wire.clone(), a);
        if let HookEvent::BeforeContext { output, .. } = &mut mismatch.event {
            output.messages.clear();
        }
        assert!(history.restore(&mut mismatch).is_err());
        assert!(history.restore(&mut invocation(opening, b)).unwrap());
        assert!(!history.restore(&mut invocation(wire, a)).unwrap());
    }
}

#[test]
fn mixed_history_only_allocates_the_rows_the_packer_can_keep() {
    fn mixed(adjacent: usize) -> Vec<Row> {
        let mut rows = Vec::new();
        for i in 0..80 {
            let mut row = Row::new(MessageRole::Assistant, vec![]);
            row.metadata = serde_json::json!({(HISTORY_REF_KEY):format!("{i:064x}")}).into();
            rows.push(row);
            if i >= adjacent {
                rows.push(Row::text(MessageRole::User, "visible"));
            }
        }
        rows
    }
    for adjacent in [0, 15, 16, 20, 79] {
        let rows = mixed(adjacent);
        assert!(
            eligible(&rows),
            "format admission remains independent of savings"
        );
        let result = packed(&rows);
        if adjacent < MIN_REFS / 2 {
            assert!(result.is_none());
            continue;
        }
        let result = result.unwrap();
        let removed = adjacent.min(80 - 16);
        assert_eq!(result.len(), rows.len() - removed);
        assert_eq!(result.capacity(), result.len());
        assert_eq!(expanded(&result, &rows).unwrap(), rows);
    }
}
