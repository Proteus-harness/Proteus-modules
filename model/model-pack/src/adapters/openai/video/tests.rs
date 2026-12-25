use super::super::{response::from_openai_response, stream_state::OpenAiStreamState};
use super::*;
use crate::model_standard::ModelStreamEvent;
const ID: &str = "pbg_private-test_0123456789abcdef0123456789abcdef";

fn request() -> Value {
    json!({"model":"gpt-6.3-astra", "tools":[{"type":"function", "name":READ,
        "parameters":{"properties":{"native":{"type":"string"}}}}], "include":[],
        "input":[{"type":"function_call", "call_id":"r", "name":RECORD},
        {"type":"function_call_output", "call_id":"r", "output":json!({"video_id":ID}).to_string()}]})
}

#[test]
fn recording_is_explicit_and_model_scoped() {
    for path in [
        "/model",
        "/tools/0/parameters/properties/native",
        "/input/0/name",
        "/input/1/call_id",
    ] {
        let mut wire = request();
        *wire.pointer_mut(path).unwrap() = Value::Null;
        let orig = wire.clone();
        attach(&mut wire);
        assert_eq!(wire, orig);
    }
    let mut wire = request();
    attach(&mut wire);
    assert_eq!(
        wire["tools"][0],
        json!({"type":"video_read","execution":"client"})
    );
    assert_eq!(wire["input"][2]["content"][0]["video_id"], ID);
    assert_eq!(wire["include"], json!(["reasoning.encrypted_content"]));
}

#[test]
fn replay_reads_preserves_calls_compression_and_order() {
    let meta = json!({"type":"video_metadata_call","id":"vm","call_id":"m","execution":"client","video_id":ID});
    let call = json!({"type":"video_read_call","id":"vr","call_id":"f","execution":"client","video_id":ID,
                  "status":"completed","frames":{"fps":2},"start_seconds":0,"end_seconds":1,"compression":0.05});
    let info =
        json!({"width":640,"height":480,"source_fps":15,"duration_seconds":2,"has_audio":false});
    let mut wire = request();
    let mut stream = OpenAiStreamState::default();
    for item in [&meta, &call] {
        let event = json!({"type":"response.output_item.done","item":item});
        assert!(matches!(
            stream.translate(&event.to_string()),
            Some(ModelStreamEvent::MessageCompleted { .. })
        ));
        let response = from_openai_response(json!({"output":[item]}), None).unwrap();
        let local = &response.tool_calls[0];
        assert_eq!(local.name, READ);
        assert_eq!(local.args["session"], "private-test");
        wire["input"].as_array_mut().unwrap().push(json!({"type":"function_call","name":READ,"arguments":local.args.to_string(),"call_id":local.id}));
    }
    wire["input"].as_array_mut().unwrap().extend([
        json!({"type":"function_call_output","call_id":"m","output":info.to_string()}),
        json!({"type":"function_call_output","call_id":"f","output":[
            {"type":"input_text","text":"{\"timestamps\":[0.0,0.5]}"},
            {"type":"input_image","image_url":"data:image/jpeg;base64,YQ=="},
            {"type":"input_image","image_url":"data:image/jpeg;base64,Yg=="}]}),
    ]);
    let mut failed = wire.clone();
    failed["input"][5]["output"] = json!("private error");
    attach(&mut failed);
    assert!(!failed.to_string().contains("private error"));
    attach(&mut wire);
    let input = &wire["input"];
    assert_eq!(input[3], meta);
    assert_eq!(input[4], call);
    assert_eq!(input[5]["output"], info);
    assert_eq!(input[5]["type"], "video_metadata_call_output");
    assert_eq!(input[6]["type"], "video_read_call_output");
    assert_eq!(
        input[6]["output"]["frames"][1],
        json!({"timestamp_seconds":0.5,"image_url":"data:image/jpeg;base64,Yg=="})
    );
    let mut bad = call;
    bad["status"] = json!("incomplete");
    assert!(client_call(&bad).is_err());
}

#[test]
fn canonical_recording_enables_video_on_first_request_and_retries_only() {
    use super::super::{OpenAiModelProfile, OpenAiPromptCacheConfig, request};
    use crate::domain::{ModelRef, ToolResult, ToolSafety, ToolSpec};
    use crate::model_standard::{
        CanonicalMessage, CanonicalModelRequest, ContentPart, MessageRole,
    };
    let declaration = ToolSpec::new(
        READ,
        "Read",
        json!({"type":"object","properties":{"native":{"type":"string"}}}),
        ToolSafety::RunsCommands,
    );
    let profile =
        OpenAiModelProfile::from_provider_config(&json!({"supports_image_input":true})).unwrap();
    let mut req = CanonicalModelRequest::new(
        ModelRef::new("test", "gpt-6.3-astra"),
        vec![
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new("r1", RECORD, json!({"window":11})),
                }],
            ),
            CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok(
                        "r1".to_string(),
                        json!({"video_id":ID,"has_audio":false}).to_string(),
                    ),
                }],
            ),
        ],
    )
    .with_tools(vec![declaration]);
    let cache = OpenAiPromptCacheConfig::default();
    let wire = request::encode_request(&mut req, &cache, &profile, true).unwrap();
    assert_eq!(wire["tools"][0]["type"], "video_read");
    assert_eq!(wire["input"][2]["content"][0]["video_id"], ID);
    assert_eq!(
        wire,
        request::encode_request(&mut req, &cache, &profile, false).unwrap()
    );
}
