use super::*;
use indexed::exchange;

const STEPS: &str = "proteus/step_usage_v1";

fn text(message: &CanonicalMessage) -> &str {
    let ContentPart::Context { chunk } = &message.parts[0].payload else {
        panic!("expected a marker")
    };
    &chunk.content
}

#[test]
fn only_the_last_call_of_a_complete_batch_drives_the_marker_and_budget() {
    let s = Session::new();
    let mut req = request(&[CanonicalMessage::text(MessageRole::User, "go")]);
    req.metadata = json!({"proteus/per_result_projection_v1":true, (STEPS):{}});
    measured(&s, &req);
    let [a, x] = exchange("a", "one");
    let [b, y] = exchange("b", "two");
    req.metadata[STEPS] = json!({
        (a.id.to_string()): {"input":100,"cached":null},
        (b.id.to_string()): {"input":17000,"cached":16000},
        (y.id.to_string()): {"input":200,"cached":null}
    });
    req.metadata["previous_model_usage"] = json!({"resultId":y.id,"inputTokens":60000});
    req.messages.extend([a, b, x, y]);
    let rows = measured(&s, &req);
    assert_eq!(&rows[1..6], &req.messages);
    assert_eq!(rows.len(), 7);
    assert_eq!(
        text(&rows[6]),
        "Previous input=17000/64000 (26.6%), cached=16000 (94.1%)."
    );
    let meter = s.json("meter.json");
    assert_eq!(meter["stepMeters"], 1);
    assert_eq!(
        meter["projectedInputTokens"],
        17000 + meter["estimatedGrowthTokens"].as_u64().unwrap()
    );
    assert_eq!(meter["softBatchTokens"], 40000);
    assert!(!s.path("step-usage.json").exists());

    req.messages[4].metadata = json!({"running":true}).into();
    assert_eq!(measured(&s, &req).len(), 6);
    // Rolling back a result invalidates the whole batch, even with its receipt.
    req.messages.pop();
    assert_eq!(measured(&s, &req).len(), 5);
    assert_eq!(s.json("meter.json")["stepMeters"], 0);
}

#[test]
fn missing_or_invalid_journal_entries_never_revive_legacy_hints() {
    let s = Session::new();
    let rows = conversation();
    let mut req = request(&rows[..3]);
    req.metadata = json!({"proteus/per_result_projection_v1":true,
        "previous_model_usage":{"resultId":rows[2].id,"inputTokens":60000}});
    let stale = json!({(rows[2].id.to_string()):{"input":999,"cached":0},
        (rows[0].id.to_string()):{"input":123,"cached":null}});
    fs::write(s.path("step-usage.json"), stale.to_string()).unwrap();
    let owner = rows[1].id.to_string();
    let owner = owner.as_str();
    for usage in [
        json!({}),
        Value::Null,
        json!({(rows[2].id.to_string()):{"input":5,"cached":null}}),
        json!({(owner):{"input":0,"cached":null}}),
        json!({(owner):{"input":5,"cached":6}}),
        json!({(owner):{"input":5,"cached":"0"}}),
        json!({(owner):{"input":5,"cached":null,"other":true}}),
        json!({(owner):{"input":4294967296u64,"cached":null}}),
    ] {
        let mut prefix = request(&rows[..1]);
        prefix.metadata = json!({"proteus/per_result_projection_v1":true,(STEPS):{}});
        measured(&s, &prefix);
        req.metadata[STEPS] = usage;
        assert_eq!(&measured(&s, &req)[1..], &rows[..3]);
        let meter = s.json("meter.json");
        assert_eq!(meter["projectedInputTokens"], meter["estimatedInputTokens"]);
        assert!(meter["previousUsage"].is_null());
        assert_eq!(s.json("step-usage.json"), stale);
    }
}

#[test]
fn notes_follow_the_historical_marker_and_restore_with_its_group() {
    let s = Session::new();
    let [a, x] = exchange("a", "one");
    let [b, y] = exchange("b", "two");
    let mut req = request(&[CanonicalMessage::text(MessageRole::User, "go"), a, x, b, y]);
    req.metadata = json!({"proteus/per_result_projection_v1":true,(STEPS):{
        (req.messages[1].id.to_string()):{"input":123,"cached":null},
        (req.messages[3].id.to_string()):{"input":456,"cached":0}
    }});
    measured(&s, &req);
    s.edit(|m| m["notes"] = json!("save"));
    let rows = measured(&s, &req);
    assert_eq!(text(&rows[4]), "Previous input=123/64000 (0.2%).");
    assert!(text(&rows[5]).starts_with("Saved notes"));
    assert_eq!(
        text(&rows[8]),
        "Previous input=456/64000 (0.7%), cached=0 (0.0%)."
    );
    s.edit(|m| m["exclude"] = json!([s.first()["id"]]));
    let hidden = measured(&s, &req);
    assert_eq!(hidden.len(), 6);
    assert_eq!(text(&hidden[2]), text(&rows[5]));
    assert_eq!(text(&hidden[5]), text(&rows[8]));
    s.edit(|m| m["exclude"] = json!([]));
    let restored = measured(&s, &req);
    assert_eq!(text(&restored[4]), text(&rows[4]));
    assert!(!s.path("step-usage.json").exists());
}

#[test]
fn pruning_cannot_complete_a_broken_exchange() {
    let s = Session::new();
    let [a, x] = exchange("a", "one");
    let [b, y] = exchange("b", "two");
    let mut req = request(&[
        CanonicalMessage::text(MessageRole::User, "go"),
        a,
        CanonicalMessage::text(MessageRole::Assistant, "gap"),
        b,
        x,
        y,
        CanonicalMessage::text(MessageRole::User, "next"),
    ]);
    req.metadata = json!({"proteus/per_result_projection_v1":true,(STEPS):{
        (req.messages[3].id.to_string()):{"input":123,"cached":null}
    }});
    measured(&s, &req);
    s.edit(|m| m["exclude"] = json!([s.first()["id"]]));
    let rows = measured(&s, &req);
    assert_eq!(rows.len(), 7);
    assert!(blocks::completed_tail(&rows[..6]));
    assert_eq!(s.json("meter.json")["stepMeters"], 0);
}
