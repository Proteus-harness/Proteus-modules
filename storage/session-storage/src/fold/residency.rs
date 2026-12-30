//! Disposable per-fold state. A row is measured while hot; unchanged prefixes
//! need neither page reads nor another traversal on the next append.
use super::*;
use proteus_contracts::{
    domain::{HostedToolActivity, ToolContent},
    model_standard::{HistoryPages, MessageRole},
};
use proteus_session_semantics::session_preview::canonical;

#[derive(Default)]
pub(crate) struct Residency {
    #[cfg(all(unix, feature = "private-conversation"))]
    pub(crate) restart: std::sync::Mutex<
        Option<proteus_contracts::contracts::session_storage::resume_prefix::PrefixReceipt>,
    >,
    #[cfg(all(unix, feature = "nano-standby"))]
    pub(super) image: Option<Box<super::park::Image>>,
    #[cfg(all(unix, feature = "nano-standby"))]
    pub(super) declined: Option<usize>,
    pages: Option<HistoryPages>,
    // Cumulative byte lower bounds, indexed by the last included row.
    sizes: Vec<usize>,
    pending: usize,
    // Cumulative payload already considered by the last paging pass.
    pending_base: usize,
    preview: Option<(usize, String)>,
    preview_end: usize,
}

impl Residency {
    pub(super) fn retain_prefix(&mut self, len: usize) {
        if len == 0 {
            // A replacement may retire the entire page file. Older read pins
            // keep their own backing alive until the reply has been encoded.
            *self = Self::default();
        } else {
            #[cfg(all(unix, feature = "private-conversation"))]
            self.restart.get_mut().unwrap().take_if(|p| p.rows > len);
            #[cfg(all(unix, feature = "nano-standby"))]
            {
                self.image.take_if(|p| p.rows > len);
                self.declined.take_if(|n| *n > len);
            }
            if len < self.sizes.len() {
                self.sizes.truncate(len);
                // The replaced suffix will be measured again, including
                // any captured results carried to a new position. Charge
                // at most the retained bytes since the last paging pass.
                // The bound is conservative when that prefix has cold rows.
                let retained = self.measured();
                self.pending_base = self.pending_base.min(retained);
                self.pending = self.pending.min(retained - self.pending_base);
            }
            self.preview_end = self.preview_end.min(len);
            if self
                .preview
                .as_ref()
                .is_some_and(|(index, _)| *index >= len)
            {
                self.preview = None;
                self.preview_end = 0;
            }
        }
    }

    fn measured(&self) -> usize {
        self.sizes.last().copied().unwrap_or_default()
    }

    // Choose the same bounded excerpt as session_preview::canonical before
    // paging. Only a user row can supersede an earlier fallback.
    fn observe_preview(&mut self, history: &[CanonicalMessage]) {
        if self
            .preview
            .as_ref()
            .is_some_and(|(i, _)| history[*i].role == MessageRole::User)
        {
            return;
        }
        for (index, row) in history.iter().enumerate().skip(self.preview_end) {
            let user = row.role == MessageRole::User;
            if (user || self.preview.is_none())
                && let Some(text) = canonical(std::slice::from_ref(row))
            {
                self.preview = Some((index, text));
                if user {
                    break;
                }
            }
        }
        self.preview_end = history.len();
    }
}

impl Fold {
    pub(crate) fn evict_history(&mut self) {
        self.page_after(SESSION_STORAGE_PAGE_BYTE_BUDGET / 2);
    }

    /// Short-lived readers normally discard the decoded history. Only spill
    /// if the fold has grown beyond a complete display/working-state budget.
    pub(super) fn page_replay(&mut self) {
        use proteus_contracts::contracts::session_storage::SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES;
        self.page_after(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES);
    }

    fn page_after(&mut self, threshold: usize) {
        let resident = &mut self.residency;
        let history = self.validation.history();
        let start = resident.sizes.len();
        for message in &history[start..] {
            let bytes = payload_bytes(message);
            if !message.parts.is_cold() {
                resident.pending = resident.pending.saturating_add(bytes);
            }
            let total = resident.measured().saturating_add(bytes);
            resident.sizes.push(total);
        }
        // HistoryPages budgets recent rows per slice. Batch small appends,
        // then let one pass enforce the budget across the entire conversation.
        let due = resident.pending >= threshold;
        if due || (resident.pages.is_some() && start < history.len()) {
            resident.observe_preview(history);
        }
        if !due {
            return;
        }
        // Even a partial paging pass can move previously inline bodies out
        // of RAM. A subsequent thaw must not recreate those hot bodies.
        #[cfg(all(unix, feature = "nano-standby"))]
        {
            resident.image = None;
            resident.declined = None;
        }
        resident.pending = 0;
        resident.pending_base = resident.measured();
        // Paging is an optimization. A full temporary filesystem must never
        // change the outcome of an already accepted commit or erase its ACK.
        if let Ok(bytes) = self
            .validation
            .evict_history(resident.pages.get_or_insert_default())
        {
            crate::service::note_eviction(bytes);
        }
    }

    #[cfg(all(unix, feature = "private-conversation"))]
    pub(crate) fn can_keep_paged(&self) -> bool {
        // Never extend the lifetime of an oversized replay just because one
        // page succeeded (for example if the scratch disk filled mid-pass).
        let history = self.validation.history();
        // A restored checkpoint prefix owns its own pages. The local spill
        // file is lazy, so only the rows themselves prove what is cold.
        if self.residency.sizes.len() != history.len() {
            return false;
        }
        let mut previous = 0;
        let mut hot = 0;
        let mut paged = false;
        for (row, &end) in history.iter().zip(&self.residency.sizes) {
            if row.parts.is_cold() {
                paged = true;
            } else if end - previous >= 1024 {
                // HistoryPages never spills smaller rows; they are not a
                // sign of a failed paging pass.
                hot += end - previous;
                if hot > SESSION_STORAGE_PAGE_BYTE_BUDGET {
                    return false;
                }
            }
            previous = end;
        }
        paged
    }

    pub(crate) fn preview(&self) -> Option<String> {
        if self.residency.pages.is_some() {
            self.residency
                .preview
                .as_ref()
                .map(|(_, text)| text.clone())
        } else {
            canonical(self.validation.history())
        }
    }

    /// The new tail may still be hot during a transactional checkpoint.
    /// Do not read the preceding pages merely to refuse an oversized write.
    pub(crate) fn payload_at_least(&self, minimum: usize) -> bool {
        self.payload_bytes_up_to(minimum) == minimum
    }

    pub(crate) fn payload_bytes_up_to(&self, limit: usize) -> usize {
        let remaining = limit.saturating_sub(self.residency.measured());
        if remaining == 0 {
            return limit;
        }
        let tail = &self.validation.history()[self.residency.sizes.len()..];
        limit - remaining_payload_bytes(tail, remaining)
    }
}

// Count only strings guaranteed to occur in the canonical JSON. Escaping,
// envelopes, metadata and unknown variants can only increase the real size.
pub(super) fn payload_bytes(row: &CanonicalMessage) -> usize {
    count_payload_bytes::<false>(row, usize::MAX)
}

/// Threshold probes need no exact count after reaching the ceiling. This is
/// only a lower-bound size estimate over typed parts, not journal validation.
pub(super) fn payload_bytes_up_to(row: &CanonicalMessage, limit: usize) -> usize {
    count_payload_bytes::<true>(row, limit)
}

fn count_payload_bytes<const BOUNDED: bool>(row: &CanonicalMessage, limit: usize) -> usize {
    if let Some(bytes) = row.parts.stored_plain_body_bytes() {
        return if BOUNDED { bytes.min(limit) } else { bytes };
    }
    row.parts.with_parts(|parts| {
        let mut total = 0;
        for part in parts {
            let remaining = if BOUNDED { limit - total } else { usize::MAX };
            let bytes = part_payload_bytes::<BOUNDED>(&part.payload, remaining);
            if BOUNDED && bytes >= remaining {
                return limit;
            }
            total += bytes;
        }
        total
    })
}

fn part_payload_bytes<const BOUNDED: bool>(part: &ContentPart, remaining: usize) -> usize {
    match part {
        ContentPart::Text { text } | ContentPart::ReasoningSummary { text } => text.len(),
        ContentPart::Reasoning { text, signature } => {
            text.len() + signature.as_ref().map_or(0, String::len)
        }
        ContentPart::Context { chunk } => {
            let body = chunk.content.len();
            if BOUNDED && body >= remaining {
                return body;
            }
            body + json_strings(&chunk.metadata)
        }
        ContentPart::HostedToolActivity {
            activity: HostedToolActivity::FileSearch { results, .. },
        } => results
            .iter()
            .map(|r| r.text.as_ref().map_or(0, String::len) + json_strings(&r.attributes))
            .sum(),
        ContentPart::FileRef {
            content: Some(text),
            ..
        } => text.len(),
        ContentPart::Patch { patch } => patch.content.len(),
        ContentPart::Opaque { data, .. } => json_strings(data),
        ContentPart::ToolCall { call } => {
            json_strings(&call.args) + call.raw_arguments.as_ref().map_or(0, String::len)
        }
        ContentPart::ToolResult { result } => {
            let body = result.output.len() + result.error.as_ref().map_or(0, String::len);
            if BOUNDED && body >= remaining {
                return body;
            }
            body + json_strings(&result.metadata)
                + result
                    .content
                    .iter()
                    .map(|content| match content {
                        ToolContent::Text { text } => text.len(),
                        ToolContent::Json { value } => json_strings(value),
                        ToolContent::Image { data, .. } | ToolContent::Binary { data, .. } => {
                            data.len()
                        }
                        _ => 0,
                    })
                    .sum::<usize>()
        }
        _ => 0,
    }
}

fn json_strings(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::String(text) => text.len(),
        Value::Array(values) => values.iter().map(json_strings).sum(),
        Value::Object(object) => object.values().map(json_strings).sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;
    use proteus_contracts::domain::{ContextChunk, ToolResult};
    use proteus_contracts::model_standard::MessageRole;
    use serde_json::json;

    #[test]
    fn threshold_counts_multibyte_text_and_nested_tool_content_exactly() {
        let mut result = ToolResult::ok("partial".to_owned(), "é🦀");
        result.error = Some("error".into());
        result.metadata = json!({ "not counted": [null, ["Ж", 5], {"nested":"a"}] });
        result.content.push(ToolContent::Text { text: "xy".into() });
        result.content.push(ToolContent::Json {
            value: json!({"key": "🦀"}),
        });
        let mut chunk = ContextChunk::new(
            "file", "文
",
        );
        chunk.metadata = json!([{"source-only key":"ß"}]);
        let messages = [
            CanonicalMessage::text(MessageRole::User, "é"),
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![
                    ContentPart::Context { chunk },
                    ContentPart::ToolResult { result },
                    ContentPart::Text { text: "z".into() },
                ],
            ),
        ];
        let expected = "é".len()
            + "文
ß"
            .len()
            + "é🦀errorЖaxy🦀".len()
            + "z".len();
        assert_eq!(messages.iter().map(payload_bytes).sum::<usize>(), expected);
        for ceiling in 0..=expected + 2 {
            assert_eq!(
                super::super::remaining_payload_bytes(&messages, ceiling),
                ceiling.saturating_sub(expected),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::WorkflowToolResultBinding,
        domain::{
            AgentTask, ToolCall, new_execution_id, new_record_id, new_session_id, new_thread_id,
            new_turn_id,
        },
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION, TurnOpened},
    };

    #[test]
    fn rebased_history_does_not_count_a_carried_result_twice_for_paging() {
        use proteus_contracts::{
            contracts::OperationOwner,
            domain::{ToolCallResolution, ToolResult},
            storage::journal::{ToolCallRecordPhase, ToolCallRecorded, ToolResultRecorded},
        };
        let id = new_session_id();
        let thread_id = Some(new_thread_id());
        let turn_id = Some(new_turn_id());
        let execution_id = new_execution_id();
        let record = |session_seq, entry| JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq,
            timestamp_ms: 123,
            session_id: id,
            execution_id: (!matches!(&entry, JournalEntry::HistoryMutated(_)))
                .then_some(execution_id),
            thread_id,
            turn_id,
            entry,
        };
        let mut fold = Fold::default();
        fold.apply(
            id,
            &record(
                1,
                JournalEntry::TurnOpened(TurnOpened {
                    task: AgentTask::new("editing a long checkpoint", "/tmp/workspace".into()),
                    intent: None,
                    base_history_revision: 0,
                    module_epoch: 0,
                    config_snapshot: serde_json::json!({}),
                }),
            ),
        )
        .unwrap();
        let call = ToolCall::new("captured", "read_file", serde_json::json!({}));
        let binding = WorkflowToolResultBinding::new(call.clone());
        let keep = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall { call: call.clone() }],
        );
        let mutation = |sequence, previous_revision, mutation, messages| {
            record(
                sequence,
                JournalEntry::HistoryMutated(HistoryMutated {
                    previous_revision,
                    new_revision: previous_revision + 1,
                    mutation,
                    messages,
                    compaction: None,
                    tool_results: vec![binding.clone()],
                }),
            )
        };
        fold.apply(
            id,
            &mutation(2, 0, HistoryMutationKind::Checkpoint, vec![keep.clone()]),
        )
        .unwrap();
        fold.evict_history();
        for (sequence, phase) in [
            (
                3,
                ToolCallRecordPhase::Requested {
                    owner: OperationOwner::Workflow,
                },
            ),
            (
                4,
                ToolCallRecordPhase::Resolved {
                    resolution: ToolCallResolution::Allowed,
                },
            ),
        ] {
            fold.apply(
                id,
                &record(
                    sequence,
                    JournalEntry::ToolCallRecorded(ToolCallRecorded {
                        call: call.clone(),
                        phase,
                    }),
                ),
            )
            .unwrap();
        }
        let threshold = SESSION_STORAGE_PAGE_BYTE_BUDGET / 2;
        let result_bytes = threshold * 7 / 8;
        fold.apply(
            id,
            &record(
                5,
                JournalEntry::ToolResultRecorded(ToolResultRecorded {
                    result: ToolResult::ok("captured".into(), "o".repeat(result_bytes)),
                }),
            ),
        )
        .unwrap();
        fold.evict_history();
        assert_eq!(fold.residency.pending, result_bytes);
        assert!(fold.residency.pages.is_none());
        let captured = fold.validation.history()[1].clone();

        let next = crate::tests::text("x");
        let rebase = mutation(
            6,
            2,
            HistoryMutationKind::CheckpointRebase { prefix_len: 1 },
            vec![next.clone()],
        );
        fold.apply(id, &rebase).unwrap();
        fold.evict_history();
        assert!(
            fold.residency.pages.is_none(),
            "same result counted twice toward paging"
        );
        assert_eq!(fold.residency.pending, result_bytes + 1);
        assert_eq!(
            fold.validation.history(),
            &[keep.clone(), next.clone(), captured.clone()]
        );

        let more = crate::tests::text(&"m".repeat(threshold / 8));
        let rebase = mutation(
            7,
            3,
            HistoryMutationKind::CheckpointRebase { prefix_len: 2 },
            vec![more.clone()],
        );
        fold.apply(id, &rebase).unwrap();
        fold.evict_history();
        assert!(
            fold.residency.pages.is_some(),
            "new bytes must still cross the paging threshold"
        );
        assert_eq!(fold.residency.pending, 0);
        assert_eq!(fold.validation.history(), &[keep, next, more, captured]);
    }

    #[test]
    fn restored_cold_prefix_survives_suffix_binding_rebase_and_duplicate_checks() {
        let id = new_session_id();
        let thread_id = Some(new_thread_id());
        let turn_id = Some(new_turn_id());
        let record = |session_seq, entry| JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq,
            timestamp_ms: 123,
            session_id: id,
            execution_id: None,
            thread_id,
            turn_id,
            entry,
        };
        let call = ToolCall::new("pending", "read", serde_json::json!({}));
        let binding = WorkflowToolResultBinding::new(call.clone());
        let mut fold = Fold::default();
        let mut open = record(
            1,
            JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new("paging", std::path::PathBuf::from("/tmp/workspace")),
                intent: None,
                base_history_revision: 0,
                module_epoch: 0,
                config_snapshot: serde_json::json!({}),
            }),
        );
        open.execution_id = Some(new_execution_id());
        fold.apply(id, &open).unwrap();
        let mutation = |previous_revision, mutation, messages| {
            record(
                previous_revision + 2,
                JournalEntry::HistoryMutated(HistoryMutated {
                    previous_revision,
                    new_revision: previous_revision + 1,
                    mutation,
                    messages,
                    compaction: None,
                    tool_results: vec![binding.clone()],
                }),
            )
        };
        let large = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Text {
                    text: "r".repeat(3 << 20),
                },
                ContentPart::ToolCall { call },
            ],
        );
        let first = mutation(0, HistoryMutationKind::Checkpoint, vec![large.clone()]);
        fold.apply(id, &first).unwrap();
        let bytes = serde_json::to_vec(&fold).unwrap();
        fold.evict_history();
        assert!(fold.validation.history()[0].parts.is_cold());
        assert!(fold.checkpoint_json(Vec::new(), 2 << 20).unwrap().is_none());
        assert_eq!(
            fold.checkpoint_json(Vec::new(), bytes.len())
                .unwrap()
                .unwrap(),
            bytes
        );
        assert!(fold.validation.history()[0].parts.is_cold());

        // Deserialization drops the in-process ID index and all paging hints.
        let mut restored: Fold = serde_json::from_slice(&bytes).unwrap();
        restored.evict_history();
        let suffix = mutation(
            1,
            HistoryMutationKind::CheckpointSuffix { prefix_len: 1 },
            vec![],
        );
        restored.apply(id, &suffix).unwrap();
        let rebase = mutation(
            2,
            HistoryMutationKind::CheckpointRebase { prefix_len: 1 },
            vec![crate::tests::text("new")],
        );
        restored.apply(id, &rebase).unwrap();
        restored.evict_history();
        assert!(restored.validation.history()[0].parts.is_cold());
        assert!(restored.payload_at_least(3 << 20));
        assert_eq!(restored.preview().as_deref(), Some("new"));
        let duplicate = crate::tests::text("duplicate").with_id(large.id);
        let rebase = mutation(
            3,
            HistoryMutationKind::CheckpointRebase { prefix_len: 2 },
            vec![duplicate],
        );
        let error = restored.apply(id, &rebase).unwrap_err();
        assert!(error.to_string().contains("duplicate message id"));
    }
}
