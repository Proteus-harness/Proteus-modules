use super::*;
use proteus_contracts::model_standard::{
    CanonicalMessage, CanonicalModelResponse, FinishReason, MessagePhase, MessageRole, ModelFailure,
};
use serde_json::json;

fn make_answer(text: String) -> ProcessModelOutput {
    let rows = vec![
        CanonicalMessage::text(MessageRole::Assistant, "Обсуждение")
            .with_phase(MessagePhase::Commentary),
        CanonicalMessage::text(MessageRole::Assistant, text)
            .with_phase(MessagePhase::FinalAnswer)
            .with_metadata(json!({"names":["a",null],"fixture":"display-only"})),
    ];
    ProcessModelOutput {
        event_count: 0,
        terminal: ProcessModelTerminal::Response {
            response: CanonicalModelResponse::from_messages(rows, vec![], FinishReason::Stop)
                .with_end_turn(true)
                .with_provider_metadata(json!({"fixture":{"latency":42,"labels":["пример",null]}})),
        },
    }
}

fn final_text(output: &Value) -> &String {
    match &output["terminal"]["response"]["messages"][1]["parts"][0]["payload"]["Text"]["text"] {
        Value::String(text) => text,
        _ => panic!("ordinary text slot changed"),
    }
}

#[test]
fn model_terminal_moves_only_compact_text_in_the_existing_slot() {
    let text = "строка со знаком 🧪 и кавычкой \"\r\n"
        .repeat(4000)
        .into_boxed_str()
        .into_string();
    let ptr = text.as_ptr();
    let output = make_answer(text);
    let expected = serde_json::to_value(&output).unwrap();
    let actual = encode_model_output(output).unwrap();
    assert!(serde_json::to_vec(&actual).unwrap() == serde_json::to_vec(&expected).unwrap());
    assert_eq!(final_text(&actual).as_ptr(), ptr);
    assert_eq!(final_text(&actual).capacity(), final_text(&actual).len());
}

#[test]
fn model_terminal_preserves_shared_parts_slack_and_errors() {
    let body = "Полезный ответ 🐣".repeat(4096);
    let mut slack = String::with_capacity(body.len() * 3);
    slack.push_str(&body);
    let output = make_answer(slack);
    let observer = output.clone();
    let expected = serde_json::to_value(&output).unwrap();
    let actual = encode_model_output(output).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(final_text(&actual).capacity(), body.len());
    assert_eq!(serde_json::to_value(observer).unwrap(), expected);

    let output = make_answer(body.into_boxed_str().into_string());
    let observer = output.clone(); // exercise the SDK's existing COW page
    let expected = serde_json::to_value(&output).unwrap();
    assert_eq!(encode_model_output(output).unwrap(), expected);
    assert_eq!(serde_json::to_value(observer).unwrap(), expected);

    let output = ProcessModelOutput {
        event_count: 17,
        terminal: ProcessModelTerminal::StreamError {
            failure: ModelFailure::other("test: unchanged"),
        },
    };
    let expected = serde_json::to_value(&output).unwrap();
    assert_eq!(encode_model_output(output).unwrap(), expected);
}

#[cfg(unix)]
#[test]
fn model_stream_terminal_crosses_the_pinned_sdk_with_the_same_response() {
    use proteus_contracts::{
        contracts::{
            ModelCatalog, ModelQuotaSnapshot, PROCESS_MODEL_CONTRACT_VERSION,
            PROCESS_MODEL_STREAM_METHOD, ProcessComponentInitialize, ProcessModelDescriptor,
            ProcessModelInput, ProcessModuleComposition,
        },
        domain::ModelRef,
        model_standard::CanonicalModelRequest,
        process_module::{ModelModuleHost, ProcessModuleResult},
    };
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixStream,
        sync::Arc,
        thread,
        time::Duration,
    };

    struct Probe(Arc<Mutex<Option<ProcessModelOutput>>>);
    impl ModelModule for Probe {
        fn catalog(&self, _: &dyn ModelModuleHost) -> ProcessModuleResult<Option<ModelCatalog>> {
            unreachable!("fixture only streams")
        }
        fn quota(
            &self,
            _: &dyn ModelModuleHost,
        ) -> ProcessModuleResult<Option<ModelQuotaSnapshot>> {
            unreachable!("fixture only streams")
        }
        fn describe(&self, _: ModelRef) -> ProcessModuleResult<ProcessModelDescriptor> {
            unreachable!("fixture only streams")
        }
        fn stream(
            &self,
            input: ProcessModelInput,
            host: &dyn ModelModuleHost,
        ) -> ProcessModuleResult<ProcessModelOutput> {
            assert!(input.stream);
            assert!(!host.is_cancelled());
            Ok(self.0.lock().unwrap().take().expect("one response"))
        }
    }
    let output = make_answer(
        "long local provider reply 🎧\r\n"
            .repeat(20_000)
            .into_boxed_str()
            .into_string(),
    );
    let expected = serde_json::to_value(&output).unwrap();
    let reply = Arc::new(Mutex::new(Some(output)));
    let (host, worker) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut writer = host.try_clone().unwrap();
    let mut reader = BufReader::new(host);
    let server = thread::spawn(move || {
        let out = worker.try_clone().unwrap();
        proteus_module_sdk::serve(BufReader::new(worker), out, |binding| {
            Ok(Box::new(ModuleExport::register(
                binding,
                |registry, binding| {
                    registry.register_model(
                        binding.module_id.clone(),
                        Box::new(Probe(Arc::clone(&reply))),
                    )?;
                    Ok(())
                },
                |_| None,
            )?))
        })
    });
    let mut exchange = |frame: Value| {
        writeln!(writer, "{frame}").unwrap();
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let binding = ProcessComponentExportInitialize::new(
        "model",
        "probe",
        PROCESS_MODEL_CONTRACT_VERSION,
        ProcessModuleComposition::SelectOne,
        json!({}),
        Vec::<String>::new(),
    );
    let ready = exchange(json!({
        "jsonrpc":"2.0","id":"h:1:0","method":"initialize",
        "params":ProcessComponentInitialize::new("model-output-wire", [binding]),
    }));
    assert_eq!(ready["result"]["exports"][0]["module_id"], "probe");
    let input = ProcessModelInput {
        request: CanonicalModelRequest::new(
            ModelRef::new("probe", "local"),
            vec![CanonicalMessage::text(MessageRole::User, "fixture request")],
        ),
        stream: true,
    };
    let response = exchange(json!({
        "jsonrpc":"2.0","id":"h:1:1","method":PROCESS_MODEL_STREAM_METHOD,
        "params":{"export":{"slot":"model","module_id":"probe"},
            "lineage":{"root_invocation_id":"h:1:1","parent_invocation_id":null,"depth":0},"params":input},
    }));
    assert_eq!(response["result"], expected);
    writer.shutdown(std::net::Shutdown::Both).unwrap();
    drop(reader);
    drop(writer);
    server.join().unwrap().unwrap();
}
