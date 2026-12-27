//! Optional hook fields cross the process boundary only after host negotiation.
use super::*;
use proteus_contracts::{
    contracts::{
        ContextPreparationInput, ContextPreparationOutput, ExecutionAttribution,
        HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE, HookEvent, HookInput, HookResponse,
        HookTurnStatus, PROCESS_HOOK_CONTRACT_VERSION, PROCESS_HOOK_INVOKE_METHOD,
        ProcessComponentInitialize, ProcessModuleComposition,
    },
    model_standard::{CanonicalMessage, MessageRole},
    process_module::{HookModule, HookModuleHost, ProcessModuleResult},
};
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    thread,
    time::Duration,
};

struct Probe;
impl HookModule for Probe {
    fn invoke_json(
        &self,
        input: String,
        _: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<String> {
        let input: HookInput = serde_json::from_str(&input).unwrap();
        let mut output = match input.event {
            HookEvent::BeforeContext { input, output, .. } => {
                assert_eq!(input.messages, output.messages);
                output
            }
            // Deliberately emit an invalid response for this event.
            _ => ContextPreparationOutput::unchanged(vec![]),
        };
        output.token_estimate = Some(42);
        Ok(
            serde_json::to_string(&HookResponse::ContextPreparationDiagnostics {
                diagnostics: output.diagnostics(),
            })
            .unwrap(),
        )
    }
}

fn before_context_input() -> HookInput {
    let messages = vec![CanonicalMessage::text(MessageRole::User, "history payload")];
    let mut output = ContextPreparationOutput::unchanged(messages.clone());
    output.metadata = json!({"custom": true});
    HookInput {
        event: HookEvent::BeforeContext {
            input: ContextPreparationInput::new(messages, None).with_reason("fixture"),
            output,
            model_capabilities: None,
            target: None,
        },
        attribution: ExecutionAttribution::detached(proteus_contracts::domain::new_execution_id()),
        cwd: "/fixture".into(),
        conversation: None,
    }
}

fn reuse_input_messages(input: &HookInput) -> Value {
    let mut value = json!(input);
    value["event"]["output"]["messages"] = json!([]);
    value["reuse_input_messages"] = json!(true);
    value
}

#[test]
fn hook_wire_features_preserve_results_and_old_hosts_receive_full_output() {
    for (diagnostics, shared_messages) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let (host, worker) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut writer = host.try_clone().unwrap();
        let mut reader = BufReader::new(host);
        let server = thread::spawn(move || {
            let out = worker.try_clone().unwrap();
            proteus_module_sdk::serve(BufReader::new(worker), out, move |binding| {
                Ok(Box::new(ModuleExport::register(
                    binding,
                    |modules, binding| {
                        modules.register_hook(binding.module_id.clone(), Box::new(Probe))?;
                        Ok(())
                    },
                    |_| None,
                )?))
            })
        });
        let features: Vec<_> = [
            (diagnostics, HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE),
            (shared_messages, HOOK_SHARED_CONTEXT_MESSAGES_FEATURE),
        ]
        .into_iter()
        .filter(|(enabled, _)| *enabled)
        .map(|(_, feature)| feature.to_owned())
        .collect();
        let binding = ProcessComponentExportInitialize::new(
            "hook",
            "diagnostics",
            PROCESS_HOOK_CONTRACT_VERSION,
            ProcessModuleComposition::OrderedMany,
            json!({}),
            features.clone(),
        );
        let mut exchange = |frame: Value| {
            writeln!(writer, "{frame}").unwrap();
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            serde_json::from_str::<Value>(&line).unwrap()
        };
        let initialized = exchange(json!({
            "jsonrpc":"2.0","id":"h:1:0","method":"initialize",
            "params":ProcessComponentInitialize::new("diagnostics-wire", [binding]),
        }));
        assert_eq!(
            initialized["result"]["exports"][0]["module_features"],
            json!(features)
        );
        let mut invoke = |id, params| {
            exchange(json!({
                "jsonrpc":"2.0","id":id,"method":PROCESS_HOOK_INVOKE_METHOD,
                "params":{"export":{"slot":"hook","module_id":"diagnostics"},
                    "lineage":{"root_invocation_id":id,"parent_invocation_id":null,"depth":0},
                    "params":params},
            }))
        };
        let mut input = before_context_input();
        if diagnostics != shared_messages {
            // Exercise both the legacy full response and the negotiated
            // compact reply over real SDK framing with a sizeable history.
            let HookEvent::BeforeContext {
                input: source,
                output,
                ..
            } = &mut input.event
            else {
                unreachable!()
            };
            source.messages.extend((0..24).map(|_| {
                CanonicalMessage::text(
                    MessageRole::Assistant,
                    "Previous result and пример 🦀 quoted\n".repeat(512),
                )
            }));
            output.messages.clone_from(&source.messages);
            input.conversation = Some(proteus_contracts::contracts::ConversationSnapshot {
                revision: 4,
                messages: source.messages.clone(),
                model_context: vec![],
            });
        }
        let full = invoke("h:1:1", json!(&input));
        let shared = invoke("h:1:2", reuse_input_messages(&input));
        if shared_messages {
            assert_eq!(shared["result"], full["result"]);
        } else {
            assert_eq!(shared["error"]["code"], -32000);
            assert!(
                shared["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("not negotiated")
            );
        }
        let response: HookResponse =
            serde_json::from_value(full["result"]["result"].clone()).unwrap();
        assert_eq!(
            matches!(response, HookResponse::ContextPreparationDiagnostics { .. }),
            diagnostics
        );
        let HookEvent::BeforeContext {
            input: source,
            output,
            ..
        } = proteus_contracts::contracts::apply_hook_response(&input.event, &response).unwrap()
        else {
            panic!()
        };
        assert_eq!(output.messages, source.messages);
        assert_eq!(output.token_estimate, Some(42));
        assert_eq!(output.metadata, json!({"custom": true}));
        let invalid = HookInput {
            event: HookEvent::TurnSettled {
                status: HookTurnStatus::Success,
                output: None,
                error: None,
            },
            ..input
        };
        let denied = invoke("h:1:3", json!(invalid));
        assert_eq!(denied["error"]["code"], -32000);
        assert!(
            denied["error"]["message"]
                .as_str()
                .unwrap()
                .contains("hook response is not allowed for this event")
        );
        writer.shutdown(std::net::Shutdown::Both).unwrap();
        drop(reader);
        drop(writer);
        server.join().unwrap().unwrap();
    }
}

#[test]
fn shared_hook_input_requires_an_unambiguous_unchanged_context() {
    let input = before_context_input();
    let shared = reuse_input_messages(&input);
    assert_eq!(decode_hook_input(shared.clone(), true).unwrap(), input);

    for marker in [json!(false), json!("true"), Value::Null] {
        let mut bad = shared.clone();
        bad["reuse_input_messages"] = marker;
        assert!(decode_hook_input(bad, true).is_err());
    }
    let mut populated = json!(&input);
    populated["reuse_input_messages"] = json!(true);
    assert!(decode_hook_input(populated, true).is_err());

    let mut changed = shared.clone();
    changed["event"]["output"]["changed"] = json!(true);
    assert!(decode_hook_input(changed, true).is_err());

    let mut empty = shared.clone();
    empty["event"]["input"]["messages"] = json!([]);
    assert!(decode_hook_input(empty, true).is_err());

    let mut wrong_event = shared.clone();
    wrong_event["event"] = json!(HookEvent::TurnSettled {
        status: HookTurnStatus::Success,
        output: None,
        error: None,
    });
    assert!(decode_hook_input(wrong_event, true).is_err());

    let mut missing = shared;
    missing["event"]["output"]
        .as_object_mut()
        .unwrap()
        .remove("messages");
    assert!(decode_hook_input(missing, true).is_err());
}

#[test]
fn owned_legacy_diagnostics_keep_exact_messages_and_validation() {
    use proteus_contracts::contracts::{
        ConversationSnapshot, ProcessHookResponse, expand_context_preparation_response,
    };

    let mut input = before_context_input();
    let HookEvent::BeforeContext {
        input: source,
        output,
        ..
    } = &mut input.event
    else {
        unreachable!()
    };
    source.messages.extend((0..24).map(|_| {
        CanonicalMessage::text(
            MessageRole::Assistant,
            "Проверка 🦀 \"JSON\"\n".repeat(4096),
        )
    }));
    output.messages.clone_from(&source.messages);
    input.conversation = Some(ConversationSnapshot {
        revision: 19,
        messages: source.messages.clone(),
        model_context: vec![],
    });
    let mut diagnostics = output.diagnostics();
    diagnostics.token_estimate = Some(213);
    let reply = HookResponse::ContextPreparationDiagnostics { diagnostics };
    let legacy = expand_context_preparation_response(&input.event, &reply).unwrap();

    let expected = serde_json::to_string(&ProcessHookResponse { result: legacy }).unwrap();
    let actual = finish_hook_response(input.clone(), reply.clone(), &[]).unwrap();
    assert_eq!(serde_json::to_string(&actual).unwrap(), expected);
    let expected = serde_json::to_string(&ProcessHookResponse {
        result: reply.clone(),
    })
    .unwrap();
    let negotiated = finish_hook_response(
        input,
        reply,
        &[HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE.to_owned()],
    )
    .unwrap();
    assert_eq!(serde_json::to_string(&negotiated).unwrap(), expected);

    let mut invalid = before_context_input();
    let HookEvent::BeforeContext { output, .. } = &mut invalid.event else {
        unreachable!()
    };
    output.messages = vec![CanonicalMessage::text(
        MessageRole::Assistant,
        "wrong mapping",
    )];
    let response = HookResponse::ContextPreparationDiagnostics {
        diagnostics: output.diagnostics(),
    };
    let original = expand_context_preparation_response(&invalid.event, &response).unwrap_err();
    let current = finish_hook_response(invalid, response, &[]).unwrap_err();
    assert_eq!(current.to_string(), original.to_string());
}

#[test]
fn instruction_only_peer_never_needs_the_original_model_messages_in_its_reply() {
    use proteus_contracts::{
        contracts::{ModelCallOrigin, ProcessHookResponse},
        model_standard::{CanonicalModelRequest, InstructionBlock, InstructionKind},
    };

    let message = CanonicalMessage::text(MessageRole::User, "Сохрани строку 🦀");
    let request = CanonicalModelRequest::new(
        proteus_contracts::domain::ModelRef::new("fake", "fixture"),
        vec![message.clone()],
    );
    let input = HookInput {
        event: HookEvent::BeforeModel {
            origin: ModelCallOrigin::Direct,
            request,
        },
        ..before_context_input()
    };
    let instructions = vec![InstructionBlock::new(
        InstructionKind::Developer,
        "Пример",
        3,
    )];
    let response = HookResponse::ModelInstructions {
        instructions: instructions.clone(),
    };
    let expected_new = serde_json::to_value(ProcessHookResponse {
        result: response.clone(),
    })
    .unwrap();
    let expected_old = serde_json::to_value(ProcessHookResponse {
        result: HookResponse::ModelContext {
            instructions,
            messages: vec![message],
        },
    })
    .unwrap();
    assert_eq!(
        serde_json::to_value(
            finish_hook_response(
                input.clone(),
                response.clone(),
                &[HOOK_MODEL_INSTRUCTIONS_FEATURE.to_owned()]
            )
            .unwrap()
        )
        .unwrap(),
        expected_new,
    );
    assert_eq!(
        serde_json::to_value(finish_hook_response(input, response.clone(), &[]).unwrap()).unwrap(),
        expected_old,
    );
    let invalid = finish_hook_response(
        before_context_input(),
        response,
        &[HOOK_MODEL_INSTRUCTIONS_FEATURE.to_owned()],
    )
    .unwrap_err();
    assert_eq!(
        invalid.to_string(),
        "model instructions are only allowed before a model call"
    );
}
