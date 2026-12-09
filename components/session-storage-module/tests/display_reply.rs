//! Exact SDK Value bytes and ownership for the installed reply adapter.
#[path = "../src/display_reply.rs"]
mod display_reply;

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

#[derive(Clone, Copy)]
enum Reply {
    Display,
    Records,
    Conversation,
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
            Self::Display => &wire["projection"]["state"]["conversation"]["messages"],
            Self::Records => &wire["page"]["records"][0]["entry"]["payload"]["messages"],
            Self::Conversation => &wire["conversation"]["messages"],
            Self::Tail(_) => &wire["records"][0]["entry"]["payload"]["messages"],
        }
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
        let opaque = compact(4096);
        let leaves = [
            (0, "Reasoning", "text", text.as_ptr(), true),
            (0, "Reasoning", "signature", signature.as_ptr(), true),
            (1, "Reasoning", "signature", signature_only.as_ptr(), true),
            (2, "ReasoningSummary", "text", summary.as_ptr(), true),
            (3, "Reasoning", "text", short.as_ptr(), false),
            (4, "Reasoning", "signature", spare.as_ptr(), false),
            (5, "Text", "text", plain.as_ptr(), true),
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
            ],
        )]);
        let expected = serde_json::to_value(&response).unwrap();
        let actual = display_reply::into_value(response).unwrap();
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );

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
    let check_wire = |reply| {
        let expected = serde_json::to_value(&reply).unwrap();
        let actual = display_reply::into_value(reply).unwrap();
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        actual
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
            display_reply::into_value(invalid).unwrap_err().to_string(),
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
        let actual = display_reply::into_value(response).unwrap();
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

    for reply in [Reply::Display, Reply::Records, Reply::Conversation] {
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
        let actual = display_reply::into_value(response).unwrap();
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

    for reply in [Reply::Display, Reply::Records, Reply::Conversation] {
        let chunk = ContextChunk::new("fixture", compact(4096))
            .with_path(OsString::from_vec(vec![255]).into());
        let response = reply.wrap(vec![CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::Context { chunk }],
        )]);
        let expected = serde_json::to_value(&response).unwrap_err().to_string();
        assert_eq!(
            display_reply::into_value(response).unwrap_err().to_string(),
            expected
        );
    }
}
