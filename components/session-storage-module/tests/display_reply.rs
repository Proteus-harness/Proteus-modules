//! Exact SDK Value bytes and ownership for the owned-reply encoder.
//! Resume and ReadCommittedTurn cover the retained baseline; live writer
//! replies for those operations are tested at the StorageService boundary.
#[path = "../src/display_reply.rs"]
mod display_reply;
use display_reply::{
    Route::{Cancellable, Writer},
    into_value, writer_history_into_value,
};

use proteus_contracts::{
    contracts::{
        SessionLocator, SessionStorageResponse, StorageConversation, StorageDisplaySnapshot,
        StorageRecordPage, StorageResumeState, StorageRevision, StorageSnapshot,
    },
    domain::{SessionUsageSnapshot, new_record_id, new_session_id},
    model_standard::{CanonicalMessage, ContentPart, MessageRole},
    storage::journal::{
        HistoryMutated, HistoryMutationKind, JOURNAL_SCHEMA_VERSION, JournalEntry, JournalRecord,
    },
};
use serde_json::{Map, Value};

fn compact(bytes: usize) -> String {
    let mut text = "é🦀\"\n\t\0".to_owned();
    text.extend(std::iter::repeat_n('x', bytes - text.len()));
    let text = text.into_boxed_str().into_string();
    assert_eq!(text.capacity(), bytes);
    text
}

// Compare exact serialized bytes as well as the ownership assertions at each call site.
#[track_caller]
fn check_wire(reply: SessionStorageResponse) -> Value {
    let expected = serde_json::to_value(&reply).unwrap();
    let actual = into_value(reply, Cancellable).unwrap();
    assert_eq!(
        serde_json::to_vec(&actual).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
    actual
}

#[derive(Clone, Copy)]
enum Reply {
    Display,
    Records,
    Conversation,
    Resumed,
    Committed,
    Ack,
    Status,
    Tail(bool),
}

impl Reply {
    fn wrap(self, messages: Vec<CanonicalMessage>) -> SessionStorageResponse {
        let session_id = new_session_id();
        let revision = StorageRevision {
            session_seq: 1,
            history_revision: 1,
        };
        let snapshot = StorageSnapshot {
            session: SessionLocator {
                session_id,
                key: "fixture-only".into(),
            },
            snapshot_id: "fixture-snapshot".into(),
            revision,
            content_sha256: "0".repeat(64),
        };
        let conversation = || StorageConversation {
            messages,
            revision,
            model_context: vec![],
        };
        let record = |messages| JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: 1,
            timestamp_ms: 42,
            session_id,
            execution_id: None,
            thread_id: None,
            turn_id: None,
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 0,
                new_revision: 1,
                mutation: HistoryMutationKind::Append,
                messages,
                compaction: None,
                tool_results: vec![],
            }),
        };
        match self {
            Self::Ack | Self::Status => {
                let record = record(conversation().messages);
                let ack = proteus_contracts::contracts::session_storage::StorageCommitAck {
                    operation_id: record.record_id,
                    revision,
                    record,
                };
                if matches!(self, Self::Ack) {
                    SessionStorageResponse::Committed { ack }
                } else {
                    SessionStorageResponse::CommitStatus { ack: Some(ack) }
                }
            }
            Self::Resumed => SessionStorageResponse::Resumed {
                state: StorageResumeState {
                    conversation: conversation(),
                    usage: SessionUsageSnapshot {
                        session_id,
                        revision: 23,
                        latest_turn_id: None,
                        requests: vec![],
                    },
                    last_history_turn: None,
                    interrupted_turns: vec![],
                },
            },
            Self::Committed => SessionStorageResponse::CommittedTurn {
                state: proteus_contracts::contracts::StorageCommittedTurn {
                    messages: conversation().messages,
                    revision,
                    changed_compactions: 5,
                },
            },
            Self::Display => SessionStorageResponse::DisplaySnapshot {
                projection: Some(StorageDisplaySnapshot {
                    snapshot,
                    state: StorageResumeState {
                        conversation: conversation(),
                        usage: SessionUsageSnapshot {
                            session_id,
                            revision: 0,
                            latest_turn_id: None,
                            requests: vec![],
                        },
                        last_history_turn: None,
                        interrupted_turns: vec![],
                    },
                }),
            },
            Self::Conversation => SessionStorageResponse::Conversation {
                conversation: conversation(),
            },
            Self::Tail(source_matches) => SessionStorageResponse::DisplayTail {
                records: vec![record(conversation().messages)],
                source_matches,
            },
            Self::Records => SessionStorageResponse::Records {
                page: StorageRecordPage {
                    snapshot,
                    records: vec![record(conversation().messages)],
                    next_after_seq: None,
                },
            },
        }
    }

    fn messages(self, wire: &Value) -> &Value {
        match self {
            Self::Ack | Self::Status => &wire["ack"]["record"]["entry"]["payload"]["messages"],
            Self::Resumed => &wire["state"]["conversation"]["messages"],
            Self::Committed => &wire["state"]["messages"],
            Self::Display => &wire["projection"]["state"]["conversation"]["messages"],
            Self::Records => &wire["page"]["records"][0]["entry"]["payload"]["messages"],
            Self::Conversation => &wire["conversation"]["messages"],
            Self::Tail(_) => &wire["records"][0]["entry"]["payload"]["messages"],
        }
    }
}

#[test]
fn file_reference_content_moves_only_when_already_compact() {
    for reply in [
        Reply::Records,
        Reply::Conversation,
        Reply::Display,
        Reply::Tail(false),
        Reply::Tail(true),
    ] {
        let long = compact(4096);
        let pointer = long.as_ptr();
        let mut spare = compact(8192);
        spare.reserve(16384);
        let response = reply.wrap(vec![CanonicalMessage::new(
            MessageRole::User,
            [
                None,
                Some(String::new()),
                Some(compact(4095)),
                Some(long),
                Some(spare),
            ]
            .into_iter()
            .map(|content| ContentPart::FileRef {
                path: "relative/🦀-сессия.txt".into(),
                content,
            })
            .collect(),
        )]);
        let expected = serde_json::to_vec(&serde_json::to_value(&response).unwrap()).unwrap();
        let actual = into_value(response, Cancellable).unwrap();
        assert_eq!(serde_json::to_vec(&actual).unwrap(), expected);
        let parts = &reply.messages(&actual)[0]["parts"];
        let stored = parts[3]["payload"]["FileRef"]["content"].as_str().unwrap();
        assert_eq!(stored.as_ptr(), pointer);
        let Value::String(compacted) = &parts[4]["payload"]["FileRef"]["content"] else {
            panic!()
        };
        assert_eq!(compacted.capacity(), compacted.len());
    }
}

#[test]
fn reasoning_reply_moves_only_compact_strings_and_preserves_exact_wire() {
    for reply in [
        Reply::Display,
        Reply::Records,
        Reply::Conversation,
        Reply::Tail(true),
        Reply::Tail(false),
        Reply::Resumed,
        Reply::Committed,
        Reply::Ack,
        Reply::Status,
    ] {
        let text = compact(4096);
        let signature = compact(8192);
        let signature_only = compact(4096);
        let summary = compact(4096);
        let short = compact(4095);
        let mut spare = compact(8192);
        spare.reserve_exact(4096);
        assert!(spare.capacity() > spare.len());
        let plain = compact(48);
        let mut spare_plain = compact(512);
        spare_plain.reserve_exact(8192);
        let opaque = compact(4096);
        let leaves = [
            (0, "Reasoning", "text", text.as_ptr(), true),
            (0, "Reasoning", "signature", signature.as_ptr(), true),
            (1, "Reasoning", "signature", signature_only.as_ptr(), true),
            (2, "ReasoningSummary", "text", summary.as_ptr(), true),
            (3, "Reasoning", "text", short.as_ptr(), false),
            (4, "Reasoning", "signature", spare.as_ptr(), false),
            (5, "Text", "text", plain.as_ptr(), true),
            (8, "Text", "text", spare_plain.as_ptr(), false),
        ];
        let mut opaque_data = Map::new();
        opaque_data.insert("type".into(), Value::String("compaction".into()));
        let opaque_pointer = opaque.as_ptr();
        opaque_data.insert("encrypted_content".into(), Value::String(opaque));
        let response = reply.wrap(vec![CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Reasoning {
                    text,
                    signature: Some(signature),
                },
                ContentPart::Reasoning {
                    text: String::new(),
                    signature: Some(signature_only),
                },
                ContentPart::ReasoningSummary { text: summary },
                ContentPart::Reasoning {
                    text: short,
                    signature: None,
                },
                ContentPart::Reasoning {
                    text: String::new(),
                    signature: Some(spare),
                },
                ContentPart::Text { text: plain },
                ContentPart::Opaque {
                    format: "openai.responses.compaction.v1".into(),
                    data: Value::Object(opaque_data),
                },
                ContentPart::Reasoning {
                    text: String::new(),
                    signature: Some(String::new()),
                },
                ContentPart::Text { text: spare_plain },
            ],
        )]);
        let actual = check_wire(response);

        let parts = &reply.messages(&actual)[0]["parts"];
        for (index, variant, field, original, moved) in leaves {
            let string = parts[index]["payload"][variant][field].as_str().unwrap();
            assert_eq!(string.as_ptr() == original, moved, "{variant}.{field}");
        }
        let data = &parts[6]["payload"]["Opaque"]["data"];
        assert_eq!(
            data["encrypted_content"].as_str().unwrap().as_ptr(),
            opaque_pointer
        );
        assert!(parts[3]["payload"]["Reasoning"]["signature"].is_null());
        assert_eq!(parts[7]["payload"]["Reasoning"]["signature"], "");
    }
}

#[test]
fn raw_tool_arguments_keep_exact_provider_bytes_without_retaining_spare_capacity() {
    use proteus_contracts::domain::ToolCall;
    for reply in [
        Reply::Display,
        Reply::Records,
        Reply::Conversation,
        Reply::Tail(true),
        Reply::Tail(false),
        Reply::Resumed,
        Reply::Committed,
    ] {
        let mut spare = compact(4096);
        spare.reserve_exact(16384);
        let big = compact(4096);
        let ptr = big.as_ptr();
        let parts = [
            None,
            Some(String::new()),
            Some(compact(4095)),
            Some(big),
            Some(spare),
        ]
        .into_iter()
        .map(|raw_arguments| {
            let mut call = ToolCall::new(
                "fixture",
                "offline",
                serde_json::json!({"query": "preserved"}),
            );
            call.raw_arguments = raw_arguments;
            ContentPart::ToolCall { call }
        })
        .collect();
        let response = reply.wrap(vec![CanonicalMessage::new(MessageRole::Assistant, parts)]);
        let wire = check_wire(response);
        let parts = &reply.messages(&wire)[0]["parts"];
        let raw = |i: usize| &parts[i]["payload"]["ToolCall"]["call"]["raw_arguments"];
        assert_eq!(raw(3).as_str().unwrap().as_ptr(), ptr);
        let Value::String(saved) = raw(4) else {
            panic!()
        };
        assert_eq!(saved.capacity(), saved.len());
    }
}

#[test]
fn model_exchange_acks_move_messages_without_changing_wire() {
    use proteus_contracts::{
        contracts::{ModelCallOrigin, OperationOwner},
        domain::{ModelRef, new_exchange_id},
        model_standard::{CanonicalModelRequest, CanonicalModelResponse, FinishReason},
        storage::journal::{ModelRequestRecorded, ModelResponseOutcome, ModelResponseRecorded},
    };
    for (reply, route) in [(Reply::Ack, Writer), (Reply::Status, Cancellable)] {
        for request in [true, false] {
            let text = compact(8192);
            let original = text.as_ptr();
            let mut result = reply.wrap(vec![]);
            let ack = match &mut result {
                SessionStorageResponse::Committed { ack }
                | SessionStorageResponse::CommitStatus { ack: Some(ack) } => ack,
                _ => unreachable!(),
            };
            let exchange_id = new_exchange_id();
            ack.record.entry = if request {
                JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                    exchange_id,
                    origin: ModelCallOrigin::Direct,
                    owner: OperationOwner::Workflow,
                    request: CanonicalModelRequest::new(
                        ModelRef::new("offline", "fixture"),
                        vec![CanonicalMessage::text(MessageRole::User, text)],
                    ),
                })
            } else {
                JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                    exchange_id,
                    outcome: ModelResponseOutcome::Response {
                        response: CanonicalModelResponse::new(
                            CanonicalMessage::text(MessageRole::Assistant, text),
                            vec![],
                            FinishReason::Stop,
                        ),
                    },
                })
            };
            let expected = serde_json::to_vec(&serde_json::to_value(&result).unwrap()).unwrap();
            let actual = into_value(result, route).unwrap();
            assert_eq!(serde_json::to_vec(&actual).unwrap(), expected);
            let payload = &actual["ack"]["record"]["entry"]["payload"];
            let model = if request {
                &payload["request"]
            } else {
                &payload["outcome"]["response"]
            };
            let stored = &model["messages"][0]["parts"][0]["payload"]["Text"]["text"];
            assert_eq!(stored.as_str().unwrap().as_ptr(), original);
        }
    }
}

#[test]
fn ack_and_status_move_the_same_record_payloads_as_pages() {
    use proteus_contracts::{
        domain::{ToolCall, ToolResult, new_exchange_id},
        storage::journal::{
            ModelMessageRecorded, ToolCallRecordPhase, ToolCallRecorded, ToolResultRecorded,
        },
    };
    for (reply, route) in [(Reply::Ack, Writer), (Reply::Status, Cancellable)] {
        for case in 0..4 {
            let mut response = reply.wrap(vec![]);
            let ack = match &mut response {
                SessionStorageResponse::Committed { ack }
                | SessionStorageResponse::CommitStatus { ack: Some(ack) } => ack,
                _ => unreachable!(),
            };
            let text = compact(4096);
            let ptr = text.as_ptr();
            ack.record.entry = match case {
                0 => JournalEntry::ModelMessageRecorded(ModelMessageRecorded {
                    exchange_id: new_exchange_id(),
                    message: CanonicalMessage::text(MessageRole::Assistant, text),
                }),
                1 => JournalEntry::ToolCallRecorded(ToolCallRecorded {
                    call: ToolCall::new("test", "offline", Value::String(text)),
                    phase: ToolCallRecordPhase::ApprovalRequested {
                        reason: "test".into(),
                    },
                }),
                _ => {
                    let row = ToolResultRecorded {
                        result: ToolResult::ok("test".into(), text),
                    };
                    if case == 2 {
                        JournalEntry::ToolResultRecorded(row)
                    } else {
                        JournalEntry::ToolEffectRecorded(row)
                    }
                }
            };
            let expected = serde_json::to_value(&response).unwrap();
            let wire = into_value(response, route).unwrap();
            assert_eq!(
                serde_json::to_vec(&wire).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            let payload = &wire["ack"]["record"]["entry"]["payload"];
            let moved = match case {
                0 => &payload["message"]["parts"][0]["payload"]["Text"]["text"],
                1 => &payload["call"]["args"],
                _ => &payload["result"]["output"],
            };
            assert_eq!(moved.as_str().unwrap().as_ptr(), ptr);
        }
    }
}

#[test]
fn recorded_model_response_moves_messages_without_changing_wire() {
    use proteus_contracts::{
        domain::new_exchange_id,
        model_standard::{
            CanonicalModelResponse, FinishReason, ModelFailure, ModelFailureKind, TokenUsage,
        },
        storage::journal::{ModelResponseOutcome, ModelResponseRecorded},
    };
    use serde_json::json;
    let wrap = |outcome| {
        let mut reply = Reply::Records.wrap(vec![]);
        let SessionStorageResponse::Records { page } = &mut reply else {
            unreachable!()
        };
        page.records[0].entry = JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: new_exchange_id(),
            outcome,
        });
        reply
    };
    let answer = compact(512 * 1024);
    let reason = compact(128 * 1024);
    let pointers = [answer.as_ptr(), reason.as_ptr()];
    for (index, messages) in [
        vec![
            CanonicalMessage::text(MessageRole::Assistant, answer),
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::Reasoning {
                    text: reason,
                    signature: Some(String::new()),
                }],
            ),
        ],
        vec![],
    ]
    .into_iter()
    .enumerate()
    {
        let response = CanonicalModelResponse::from_messages(messages, vec![], FinishReason::Stop)
            .with_usage(TokenUsage::new(11, 5))
            .with_end_turn(false)
            .with_provider_metadata(json!({"z":[null, "quoted \"ёж\""],"a":{"empty":[]}}));
        let actual = check_wire(wrap(ModelResponseOutcome::Response { response }));
        let outcome = &actual["page"]["records"][0]["entry"]["payload"]["outcome"];
        assert_eq!(outcome["status"], "response");
        let messages = outcome["response"]["messages"].as_array().unwrap();
        if index == 0 {
            let text = messages[0]["parts"][0]["payload"]["Text"]["text"]
                .as_str()
                .unwrap();
            let reasoning = &messages[1]["parts"][0]["payload"]["Reasoning"];
            assert_eq!(reasoning["signature"], "");
            let genuine = [
                text.as_ptr() == pointers[0],
                reasoning["text"].as_str().unwrap().as_ptr() == pointers[1],
            ];
            assert_eq!(genuine, [true, true]);
        } else {
            assert!(messages.is_empty());
        }
    }
    let actual = check_wire(wrap(ModelResponseOutcome::Error {
        failure: ModelFailure::new(ModelFailureKind::Other, "fixture unavailable 🦀"),
    }));
    let outcome = &actual["page"]["records"][0]["entry"]["payload"]["outcome"];
    assert_eq!(outcome["status"], "error");
    assert!(outcome.get("response").is_none());
    let text = compact(8192);
    let ptr = text.as_ptr();
    let actual = check_wire(wrap(ModelResponseOutcome::Error {
        failure: ModelFailure::new(ModelFailureKind::StreamDisconnected, "after progress")
            .with_completed_messages(vec![CanonicalMessage::text(MessageRole::Assistant, text)]),
    }));
    let failure = &actual["page"]["records"][0]["entry"]["payload"]["outcome"]["failure"];
    let moved = &failure["completed_messages"][0]["parts"][0]["payload"]["Text"]["text"];
    assert_eq!(moved.as_str().unwrap().as_ptr(), ptr);
    #[cfg(unix)]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let row = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::FileRef {
                path: OsString::from_vec(vec![255]).into(),
                content: Some("fixture".into()),
            }],
        );
        let invalid = wrap(ModelResponseOutcome::Response {
            response: CanonicalModelResponse::new(row, vec![], FinishReason::Stop),
        });
        let expected = serde_json::to_value(&invalid).unwrap_err().to_string();
        assert_eq!(
            into_value(invalid, Cancellable).unwrap_err().to_string(),
            expected
        );
    }
}

#[test]
fn recorded_model_request_moves_messages_and_keeps_exact_wire() {
    use proteus_contracts::{
        contracts::{ModelCallOrigin, OperationOwner},
        domain::{ModelRef, new_exchange_id},
        model_standard::{CanonicalModelRequest, InstructionBlock, InstructionKind},
        storage::journal::ModelRequestRecorded,
    };
    use serde_json::json;
    for empty in [false, true] {
        let text = compact(512 * 1024);
        let reason = compact(128 * 1024);
        let pointers = [text.as_ptr(), reason.as_ptr()];
        let messages = if empty {
            Vec::new()
        } else {
            vec![
                CanonicalMessage::text(MessageRole::User, text),
                CanonicalMessage::new(
                    MessageRole::Assistant,
                    vec![
                        ContentPart::Reasoning {
                            text: reason,
                            signature: Some(String::new()),
                        },
                        ContentPart::Opaque {
                            format: "fixture/untouched".into(),
                            data: json!({"z":["é",null],"a":true}),
                        },
                    ],
                ),
            ]
        };
        let request = CanonicalModelRequest::new(ModelRef::new("offline", "fixture"), messages)
            .with_instructions(vec![InstructionBlock::new(
                InstructionKind::System,
                "fixture-check ☃",
                1,
            )])
            .with_metadata(json!({"z":["preserve order",1],"a":{"nested":null}}));
        let mut response = Reply::Records.wrap(vec![]);
        let SessionStorageResponse::Records { page } = &mut response else {
            unreachable!()
        };
        page.records[0].entry = JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id: new_exchange_id(),
            origin: ModelCallOrigin::Direct,
            owner: OperationOwner::Workflow,
            request,
        });
        let expected = serde_json::to_value(&response).unwrap();
        let actual = into_value(response, Cancellable).unwrap();
        assert_eq!(
            serde_json::to_vec(&expected).unwrap(),
            serde_json::to_vec(&actual).unwrap()
        );
        let messages = actual["page"]["records"][0]["entry"]["payload"]["request"]["messages"]
            .as_array()
            .unwrap();
        if empty {
            assert!(messages.is_empty());
        } else {
            let text = &messages[0]["parts"][0]["payload"]["Text"]["text"];
            let reason = &messages[1]["parts"][0]["payload"]["Reasoning"];
            assert_eq!(reason["signature"], "");
            assert!(text.as_str().unwrap().as_ptr() == pointers[0]);
            assert!(reason["text"].as_str().unwrap().as_ptr() == pointers[1]);
        }
    }
}

#[test]
fn context_reply_moves_only_compact_content_and_preserves_exact_wire() {
    use proteus_contracts::domain::{ContextChunk, ContextRenderMode};
    use serde_json::json;

    for reply in [
        Reply::Display,
        Reply::Records,
        Reply::Conversation,
        Reply::Resumed,
        Reply::Committed,
        Reply::Ack,
        Reply::Status,
    ] {
        let mut spare = compact(8192);
        spare.reserve_exact(4096);
        let mut contents = [
            compact(32 * 1024),
            compact(4096),
            compact(4095),
            spare,
            String::new(),
        ];
        let addresses = contents.each_ref().map(|text| text.as_ptr());
        let parts = contents
            .iter_mut()
            .enumerate()
            .map(|(i, text)| {
                let mode = if i == 0 {
                    ContextRenderMode::Verbatim
                } else {
                    ContextRenderMode::SourceAnnotated
                };
                ContentPart::Context {
                    chunk: ContextChunk::new("fixture", std::mem::take(text))
                        .with_path("сюда/🦀".into())
                        .with_metadata(json!({"z":[null,"é"],"a":1}))
                        .with_render_mode(mode),
                }
            })
            .collect();
        let response = reply.wrap(vec![CanonicalMessage::new(MessageRole::User, parts)]);
        let expected = serde_json::to_vec(&serde_json::to_value(&response).unwrap()).unwrap();
        let actual = into_value(response, Cancellable).unwrap();
        assert_eq!(serde_json::to_vec(&actual).unwrap(), expected);
        let parts = &reply.messages(&actual)[0]["parts"];
        for (i, original) in addresses.into_iter().take(4).enumerate() {
            let content = parts[i]["payload"]["Context"]["chunk"]["content"]
                .as_str()
                .unwrap();
            assert_eq!(content.as_ptr() == original, i < 2, "context part {i}");
        }
        assert_eq!(parts[4]["payload"]["Context"]["chunk"]["content"], "");
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_context_path_keeps_serde_error() {
    use proteus_contracts::domain::ContextChunk;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    for reply in [
        Reply::Display,
        Reply::Records,
        Reply::Conversation,
        Reply::Resumed,
        Reply::Committed,
        Reply::Ack,
        Reply::Status,
    ] {
        let chunk = ContextChunk::new("fixture", compact(4096))
            .with_path(OsString::from_vec(vec![255]).into());
        let response = reply.wrap(vec![CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::Context { chunk }],
        )]);
        let expected = serde_json::to_value(&response).unwrap_err().to_string();
        assert_eq!(
            into_value(response, Cancellable).unwrap_err().to_string(),
            expected
        );
    }
}

#[test]
fn completed_stream_message_uses_the_same_owned_part_encoding_as_history() {
    use proteus_contracts::{domain::new_exchange_id, storage::journal::ModelMessageRecorded};
    // Retained and fallback arms both keep exact SDK Value bytes.

    for reply in [Reply::Records, Reply::Tail(false), Reply::Tail(true)] {
        for (n, kind) in [(0usize, 0), (4095, 1), (4096, 1), (4096, 2), (1 << 20, 1)] {
            let mut text = if n == 0 { String::new() } else { compact(n) };
            if kind == 2 {
                text.reserve_exact(1024);
            }
            let ptr = text.as_ptr();
            let row = CanonicalMessage::new(
                MessageRole::Assistant,
                vec![
                    ContentPart::ReasoningSummary { text },
                    ContentPart::Text {
                        text: "роль, кавычки \" и 🦀".to_string(),
                    },
                ],
            );
            let mut response = reply.wrap(vec![]);
            let records = match &mut response {
                SessionStorageResponse::Records { page } => &mut page.records,
                SessionStorageResponse::DisplayTail { records, .. } => records,
                _ => unreachable!(),
            };
            records[0].entry = JournalEntry::ModelMessageRecorded(ModelMessageRecorded {
                exchange_id: new_exchange_id(),
                message: row,
            });
            let expected = serde_json::to_vec(&serde_json::to_value(&response).unwrap()).unwrap();
            let wire = into_value(response, Cancellable).unwrap();
            assert_eq!(serde_json::to_vec(&wire).unwrap(), expected);
            let rec = if let Reply::Records = reply {
                &wire["page"]["records"][0]
            } else {
                &wire["records"][0]
            };
            let observed = rec["entry"]["payload"]["message"]["parts"][0]["payload"]["ReasoningSummary"]["text"].as_str().unwrap();
            if n > 0 {
                assert_eq!(
                    observed.as_ptr() == ptr,
                    kind == 1 && n >= 4096,
                    "{kind} / {n}"
                );
            }
        }
    }
    #[cfg(unix)]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let mut response = Reply::Records.wrap(Vec::new());
        let SessionStorageResponse::Records { page } = &mut response else {
            unreachable!()
        };
        page.records[0].entry = JournalEntry::ModelMessageRecorded(ModelMessageRecorded {
            exchange_id: new_exchange_id(),
            message: CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::FileRef {
                    path: OsString::from_vec(vec![255]).into(),
                    content: Some("synthetic".repeat(1024)),
                }],
            ),
        });
        assert_eq!(
            serde_json::to_value(&response).unwrap_err().to_string(),
            into_value(response, Cancellable).unwrap_err().to_string()
        );
    }
}

#[test]
fn metadata_ack_moves_text_without_retaining_array_slack() {
    use proteus_contracts::contracts::session_storage::StorageMetadataDocument;
    for array in [false, true] {
        let text = compact(4096);
        let original = text.as_ptr();
        let mut fields = Map::new();
        fields.insert("text".into(), Value::String(text));
        if array {
            let mut rows = Vec::with_capacity(256);
            rows.push(Value::Null);
            fields.insert("rows".into(), Value::Array(rows));
        }
        let response = SessionStorageResponse::Metadata {
            document: Some(StorageMetadataDocument {
                etag: "a".repeat(64),
                value: Value::Object(fields),
            }),
        };
        let expected = serde_json::to_value(&response).unwrap();
        let actual = into_value(response, Writer).unwrap();
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        let value = &actual["document"]["value"];
        if array {
            let rows = value["rows"].as_array().unwrap();
            assert_eq!(rows.capacity(), rows.len());
        } else {
            assert_eq!(value["text"].as_str().unwrap().as_ptr(), original);
        }
    }
}

#[test]
fn recorded_tool_call_keeps_original_spelling_and_moves_only_tight_large_strings() {
    use proteus_contracts::{
        domain::ToolCall,
        storage::journal::{ToolCallRecordPhase, ToolCallRecorded},
    };
    for reply in [Reply::Records, Reply::Tail(false), Reply::Tail(true)] {
        let mut response = reply.wrap(vec![]);
        let records = match &mut response {
            SessionStorageResponse::Records { page } => &mut page.records,
            SessionStorageResponse::DisplayTail { records, .. } => records,
            _ => unreachable!(),
        };
        let mut spare = compact(4096);
        spare.reserve_exact(8192);
        let original = compact(4096);
        let ptr = original.as_ptr();
        let template = records.pop().unwrap();
        for raw in [
            None,
            Some(String::new()),
            Some(compact(4095)),
            Some(original),
            Some(spare),
        ] {
            let mut call =
                ToolCall::new("call", "offline", serde_json::json!({"input": ["Ж", null]}));
            call.raw_arguments = raw;
            let mut row = template.clone();
            row.entry = JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call,
                phase: ToolCallRecordPhase::ApprovalRequested {
                    reason: "test".into(),
                },
            });
            records.push(row);
        }
        let actual = check_wire(response);
        let rows = if matches!(reply, Reply::Records) {
            &actual["page"]["records"]
        } else {
            &actual["records"]
        };
        let raw = |n: usize| &rows[n]["entry"]["payload"]["call"]["raw_arguments"];
        assert_eq!(raw(3).as_str().unwrap().as_ptr(), ptr);
        let Value::String(saved) = raw(4) else {
            panic!()
        };
        assert_eq!(saved.capacity(), saved.len());
    }
}

#[test]
fn parsed_tool_text_moves_independently_in_messages_and_journal_rows() {
    use proteus_contracts::{
        domain::ToolCall,
        storage::journal::{ToolCallRecordPhase, ToolCallRecorded},
    };
    for reply in [Reply::Records, Reply::Tail(false), Reply::Tail(true)] {
        let parsed = compact(4096);
        let original = compact(8192);
        let pointers = (parsed.as_ptr(), original.as_ptr());
        let mut fields = Map::with_capacity(256);
        fields.insert("patch/~🦀".into(), Value::String(parsed));
        let part = ContentPart::ToolCall {
            call: ToolCall::new("a", "offline", Value::Object(fields)).with_raw_arguments(original),
        };
        let mut response = reply.wrap(vec![CanonicalMessage::new(
            MessageRole::Assistant,
            vec![part],
        )]);
        let records = match &mut response {
            SessionStorageResponse::Records { page } => &mut page.records,
            SessionStorageResponse::DisplayTail { records, .. } => records,
            _ => unreachable!(),
        };
        let bare = compact(4096);
        let bare_ptr = bare.as_ptr();
        let mut spare = compact(4096);
        spare.reserve_exact(8192);
        for args in [
            Value::String(bare),
            Value::String(spare),
            serde_json::json!({"z": [compact(4096)], "a": null}),
            serde_json::json!({"only": {"nested": true}}),
        ] {
            let mut row = records[0].clone();
            row.entry = JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: ToolCall::new("b", "offline", args),
                phase: ToolCallRecordPhase::ApprovalRequested {
                    reason: "test".into(),
                },
            });
            records.push(row);
        }
        let actual = check_wire(response);
        let part = &reply.messages(&actual)[0]["parts"][0]["payload"]["ToolCall"]["call"];
        assert_eq!(
            part["args"]["patch/~🦀"].as_str().unwrap().as_ptr(),
            pointers.0
        );
        assert_eq!(part["raw_arguments"].as_str().unwrap().as_ptr(), pointers.1);
        let rows = if matches!(reply, Reply::Records) {
            &actual["page"]["records"]
        } else {
            &actual["records"]
        };
        let arg = |i: usize| &rows[i]["entry"]["payload"]["call"]["args"];
        assert_eq!(arg(1).as_str().unwrap().as_ptr(), bare_ptr);
        let Value::String(saved) = arg(2) else {
            panic!()
        };
        assert_eq!(saved.len(), saved.capacity());
    }
}

// Inert DTO parity: never invokes a tool, provider, or subprocess.
#[test]
fn transfers_only_owned_compact_tool_leaves_on_existing_reply_routes() {
    use proteus_contracts::{
        domain::{ToolContent, ToolResult},
        storage::journal::ToolResultRecorded,
    };
    use serde_json::json;

    fn tool(id: &str, output: String, error: Option<String>) -> ToolResult {
        ToolResult::new(
            id.to_owned(),
            error.is_none(),
            output,
            vec![ToolContent::Text {
                text: "inert structured content".into(),
            }],
            error,
            json!({ "z": ["unchanged", 1], "a": {"fixture": true} }),
        )
    }

    let compact_output = compact(4096);
    let compact_error = compact(8192);
    let mut spare_output = compact(8192);
    spare_output.reserve_exact(4096);
    assert!(spare_output.capacity() > spare_output.len());
    let short = compact(4095);
    let history_output = compact(8192);
    let history_error = compact(4096);
    let addresses = [
        compact_output.as_ptr(),
        compact_error.as_ptr(),
        spare_output.as_ptr(),
        short.as_ptr(),
        history_output.as_ptr(),
        history_error.as_ptr(),
    ];
    // The typed DTO already owns these large, compact media strings.
    let image = "QUJD".repeat(128 * 1024).into_boxed_str().into_string();
    let binary = "REVG".repeat(64 * 1024).into_boxed_str().into_string();
    let media_only = "TU5P".repeat(16 * 1024).into_boxed_str().into_string();
    assert!(
        [&image, &binary, &media_only]
            .iter()
            .all(|s| s.capacity() == s.len())
    );
    let mut spare = "R0hJ".repeat(1024);
    spare.reserve_exact(4096);
    let short_media = "SktM".repeat(1023);
    let media_pointers = [
        image.as_ptr(),
        binary.as_ptr(),
        media_only.as_ptr(),
        spare.as_ptr(),
        short_media.as_ptr(),
    ];
    let mut media = tool("sample-one", compact_output, None);
    media.content.extend([
        ToolContent::Image {
            mime_type: "image/png".into(),
            data: image,
        },
        ToolContent::Json {
            value: json!({"z":0,"a":[null,"é"]}),
        },
        ToolContent::Binary {
            mime_type: "application/octet-stream".into(),
            data: short_media,
        },
        ToolContent::Image {
            mime_type: "image/png".into(),
            data: spare,
        },
        ToolContent::Binary {
            mime_type: "application/octet-stream".into(),
            data: String::new(),
        },
        ToolContent::Binary {
            mime_type: "application/octet-stream".into(),
            data: binary,
        },
    ]);
    let mut nested = tool("sample-three", short, Some(String::new()));
    nested.content.push(ToolContent::Binary {
        mime_type: "application/octet-stream".into(),
        data: media_only,
    });
    let entries = [
        JournalEntry::ToolResultRecorded(ToolResultRecorded { result: media }),
        JournalEntry::ToolEffectRecorded(ToolResultRecorded {
            result: tool("sample-two", spare_output, Some(compact_error)),
        }),
        JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Append,
            messages: vec![
                CanonicalMessage::new(
                    MessageRole::Tool,
                    vec![ContentPart::ToolResult { result: nested }],
                ),
                CanonicalMessage::new(
                    MessageRole::Tool,
                    vec![ContentPart::ToolResult {
                        result: tool("sample-four", history_output, Some(history_error)),
                    }],
                ),
            ],
            compaction: None,
            tool_results: vec![],
        }),
    ];
    let session_id = new_session_id();
    let response = SessionStorageResponse::Records {
        page: StorageRecordPage {
            snapshot: StorageSnapshot {
                session: SessionLocator {
                    session_id,
                    key: "fixture".into(),
                },
                snapshot_id: "fixture-handle".into(),
                revision: StorageRevision {
                    session_seq: 3,
                    history_revision: 1,
                },
                content_sha256: "0".repeat(64),
            },
            records: entries
                .into_iter()
                .enumerate()
                .map(|(i, entry)| JournalRecord {
                    schema_version: JOURNAL_SCHEMA_VERSION,
                    record_id: new_record_id(),
                    session_seq: i as u64 + 1,
                    timestamp_ms: 42,
                    session_id,
                    execution_id: None,
                    thread_id: None,
                    turn_id: None,
                    entry,
                })
                .collect(),
            next_after_seq: None,
        },
    };
    let actual = check_wire(response);

    let records = &actual["page"]["records"];
    let first = &records[0]["entry"]["payload"]["result"];
    let second = &records[1]["entry"]["payload"]["result"];
    let messages = &records[2]["entry"]["payload"]["messages"];
    let short_result = &messages[0]["parts"][0]["payload"]["ToolResult"]["result"];
    let long_result = &messages[1]["parts"][0]["payload"]["ToolResult"]["result"];
    assert!(first["error"].is_null());
    assert_eq!(short_result["error"], "");
    assert_eq!(first["content"][5]["data"], "");
    let media_leaves = [
        (&first["content"][1]["data"], true),
        (&first["content"][6]["data"], true),
        (&short_result["content"][1]["data"], true),
        (&first["content"][4]["data"], false),
        (&first["content"][3]["data"], false),
    ];
    for ((leaf, moved), original) in media_leaves.into_iter().zip(media_pointers) {
        assert_eq!(leaf.as_str().unwrap().as_ptr() == original, moved);
    }
    let leaves = [
        (&first["output"], true),
        (&second["error"], true),
        (&second["output"], false),
        (&short_result["output"], false),
        (&long_result["output"], true),
        (&long_result["error"], true),
    ];
    for ((leaf, moved), original) in leaves.into_iter().zip(addresses) {
        assert_eq!(leaf.as_str().unwrap().as_ptr() == original, moved);
    }
}

#[test]
fn pinned_writer_reply_matches_the_owned_encoder() {
    for reply in [Reply::Resumed, Reply::Committed, Reply::Conversation] {
        for count in [0, 1, 16] {
            let rows = (0..count)
                .map(|n| {
                    let mut row = CanonicalMessage::text(MessageRole::User, compact(4096 + n));
                    row.metadata =
                        serde_json::json!({"nested":[null,{"data":compact(400)}]}).into();
                    row
                })
                .collect();
            let mut shell = reply.wrap(rows);
            let expected = into_value(shell.clone(), Writer).unwrap();
            let rows = match &mut shell {
                SessionStorageResponse::Resumed { state } => {
                    std::mem::take(&mut state.conversation.messages)
                }
                SessionStorageResponse::CommittedTurn { state } => {
                    std::mem::take(&mut state.messages)
                }
                SessionStorageResponse::Conversation { conversation } => {
                    std::mem::take(&mut conversation.messages)
                }
                _ => unreachable!("writer reply fixture"),
            };
            let borrowed = writer_history_into_value(shell, &rows).unwrap();
            assert_eq!(
                serde_json::to_vec(&borrowed).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            assert_eq!(reply.messages(&borrowed).as_array().unwrap().len(), count);
        }
    }
}

#[test]
fn attachment_reply_moves_tight_base64_without_retaining_slack() {
    use proteus_contracts::contracts::StorageBlobRef;
    const BLOCKS: usize = 1024 * 1024;
    for extra_capacity in [0, 1024 * 1024] {
        let mut data_base64 = "YWJj".repeat(BLOCKS);
        assert_eq!(data_base64.len(), data_base64.capacity());
        data_base64.reserve_exact(extra_capacity);
        let original = data_base64.as_ptr();
        let reply = SessionStorageResponse::BlobData {
            blob: StorageBlobRef {
                sha256: "a".repeat(64),
                bytes: (3 * BLOCKS) as u64,
            },
            data_base64,
        };
        let value = check_wire(reply);
        let Value::String(text) = &value["data_base64"] else {
            panic!("attachment response lost its Base64 string");
        };
        assert_eq!(text.capacity(), 4 * BLOCKS);
        assert_eq!(text.as_ptr() == original, extra_capacity == 0);
    }
}

#[test]
fn recorded_provider_text_moves_only_compact_visible_leaves_on_pages_and_acknowledgements() {
    use proteus_contracts::{
        domain::new_exchange_id,
        model_standard::{CanonicalModelResponse, FinishReason},
        storage::journal::{ModelResponseOutcome, ModelResponseRecorded},
    };
    use serde_json::json;
    for route in [
        Reply::Records,
        Reply::Tail(false),
        Reply::Ack,
        Reply::Status,
    ] {
        for responses in [false, true] {
            let visible = compact(128 * 1024);
            let visible_ptr = visible.as_ptr();
            let mut spare = compact(32 * 1024);
            spare.reserve_exact(16_384);
            let spare_ptr = spare.as_ptr();
            let unrecognized = compact(8 * 1024);
            let other_ptr = unrecognized.as_ptr();
            let mut parts = vec![Value::Null; 260];
            let kind = if responses { "output_text" } else { "text" };
            for (i, part_kind, text) in [
                (0, kind, visible),
                (1, kind, spare),
                (2, "future-kind", unrecognized),
                (258, kind, compact(8 * 1024)),
            ] {
                parts[i] = json!({"type":part_kind,"text":null,"unknown":{"a":[null, 42]}});
                parts[i]["text"] = Value::String(text);
            }
            let beyond_ptr = parts[258]["text"].as_str().unwrap().as_ptr();
            let metadata = if responses {
                let mut metadata = json!({"output":[{"type":"message","role":"assistant","content":null}],"future":null});
                metadata["output"][0]["content"] = Value::Array(parts);
                metadata
            } else {
                let mut metadata = json!({"type":"message","content":null,"future":null});
                metadata["content"] = Value::Array(parts);
                metadata
            };
            let mut envelope = route.wrap(vec![]);
            let record = match &mut envelope {
                SessionStorageResponse::Records { page } => &mut page.records[0],
                SessionStorageResponse::DisplayTail { records, .. } => &mut records[0],
                SessionStorageResponse::Committed { ack }
                | SessionStorageResponse::CommitStatus { ack: Some(ack) } => &mut ack.record,
                _ => unreachable!(),
            };
            record.entry = JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                exchange_id: new_exchange_id(),
                outcome: ModelResponseOutcome::Response {
                    response: CanonicalModelResponse::new(
                        CanonicalMessage::text(MessageRole::Assistant, "visible answer"),
                        vec![],
                        FinishReason::Stop,
                    )
                    .with_provider_metadata(metadata),
                },
            });
            let actual = check_wire(envelope);
            let row = match route {
                Reply::Records => &actual["page"]["records"][0],
                Reply::Tail(_) => &actual["records"][0],
                _ => &actual["ack"]["record"],
            };
            let metadata = &row["entry"]["payload"]["outcome"]["response"]["provider_metadata"];
            let parts = if responses {
                &metadata["output"][0]["content"]
            } else {
                &metadata["content"]
            };
            assert_eq!(parts[0]["text"].as_str().unwrap().as_ptr(), visible_ptr);
            for (i, before) in [(1, spare_ptr), (2, other_ptr), (258, beyond_ptr)] {
                let Value::String(text) = &parts[i]["text"] else {
                    panic!("expected text")
                };
                assert_ne!(text.as_ptr(), before);
                assert_eq!(text.capacity(), text.len());
            }
        }
    }
}
