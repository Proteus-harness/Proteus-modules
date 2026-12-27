use super::*;

fn start(s: &Session) -> CanonicalModelRequest {
    // Just below the first ordinary crossing, with 50k selectable tokens.
    let mut req = request(&[
        CanonicalMessage::text(MessageRole::User, "u".repeat(272_000)),
        CanonicalMessage::text(MessageRole::Assistant, "a".repeat(200_000)),
        CanonicalMessage::text(MessageRole::User, "next"),
    ]);
    req.limits.max_input_tokens = None;
    req.metadata = json!({"proteus/per_result_projection_v1":true});
    assert_eq!(&measured(s, &req)[1..], &req.messages);
    req
}

fn append(req: &mut CanonicalModelRequest, input: u32, cached: u32, bytes: usize) {
    let id = req.messages.len().to_string();
    req.messages
        .extend(indexed::exchange(&id, &"x".repeat(bytes)));
    req.metadata["previous_model_usage"] = json!({
        "resultId":req.messages.last().unwrap().id, "inputTokens":input, "cachedInputTokens":cached
    });
}

#[test]
fn slow_cached_growth_defers_one_band_without_renumbering_or_repeating() {
    let s = Session::new();
    let mut req = start(&s);
    let memory = s.json("work/memory.json");
    let header = measured(&s, &req)[0].parts[0].payload.clone();
    for (input, cached, band, expected) in [
        (120_000, 108_000, 0, false),
        (140_000, 136_000, 2, true),
        (160_000, 158_000, 2, false),
        (160_000, 0, 3, true),
        (161_000, 158_000, 3, false),
    ] {
        append(&mut req, input, cached, 8_000);
        let messages = measured(&s, &req);
        assert_eq!(messages[0].parts[0].payload, header);
        let text = serde_json::to_string(messages.last().unwrap()).unwrap();
        assert_eq!(text.contains("Working budget"), expected);
        assert_eq!(text.contains("Leave notes unchanged"), expected);
        let meter = s.json("meter.json");
        assert_eq!(meter["targetBand"], band);
        assert_eq!(
            meter["softBatchTokens"],
            if cached == 0 { 20_000 } else { 40_000 }
        );
        let growth = meter["estimatedGrowthTokens"].as_u64().unwrap();
        assert!((2000..2100).contains(&growth));
        assert_eq!(meter["projectedInputTokens"], u64::from(input) + growth);
        let retry = measured(&s, &req);
        assert!(
            !serde_json::to_string(retry.last().unwrap())
                .unwrap()
                .contains("Working budget")
        );
        assert_eq!(s.json("meter.json"), meter);
    }
    assert_eq!(s.json("work/memory.json"), memory);
    assert_eq!(fs::read_dir(s.path("archive/blocks")).unwrap().count(), 0);
}

#[test]
fn only_a_matching_recent_high_hit_and_slow_growth_widen_the_soft_step() {
    for case in [
        "model", "revision", "window", "prefix", "gap", "stale", "missing", "invalid", "low",
        "fast",
    ] {
        let s = Session::new();
        let mut req = start(&s);
        if case == "gap" {
            append(&mut req, 120_000, 120_000, 100);
        }
        append(
            &mut req,
            120_000,
            120_000,
            if case == "fast" { 24_000 } else { 8_000 },
        );
        let usage = &mut req.metadata["previous_model_usage"];
        match case {
            "model" => req.model = ModelRef::new("test", "other"),
            "revision" => s.edit(|m| m["notes"] = json!("explicit progress")),
            "window" => req.limits.max_input_tokens = Some(250_000),
            "prefix" => req.messages[2] = CanonicalMessage::text(MessageRole::User, "new"),
            "stale" => usage["resultId"] = json!(req.messages[0].id),
            "missing" => usage["cachedInputTokens"] = Value::Null,
            "invalid" => usage["cachedInputTokens"] = json!(120_001),
            "low" => usage["cachedInputTokens"] = json!(107_999),
            "gap" | "fast" => (),
            _ => unreachable!(),
        }
        let messages = measured(&s, &req);
        let meter = s.json("meter.json");
        assert_eq!(meter["softBatchTokens"], 20_000, "{case}");
        assert!(
            serde_json::to_string(messages.last().unwrap())
                .unwrap()
                .contains("Working budget"),
            "{case}"
        );
        if matches!(
            case,
            "model" | "revision" | "window" | "prefix" | "stale" | "invalid"
        ) {
            assert_eq!(
                meter["projectedInputTokens"], meter["estimatedInputTokens"],
                "{case}"
            );
        }
    }
}

#[test]
fn cached_input_still_crosses_every_window_warning_with_little_to_remove() {
    let s = Session::new();
    let mut req = request(&[CanonicalMessage::text(MessageRole::User, "start")]);
    req.limits.max_input_tokens = Some(200_000);
    measured(&s, &req);
    for (input, level) in [(160_000, 1), (170_000, 2), (180_000, 3)] {
        append(&mut req, input, input, 10);
        let messages = measured(&s, &req);
        assert!(
            serde_json::to_string(messages.last().unwrap())
                .unwrap()
                .contains(&format!("{}% full", 75 + 5 * level))
        );
        let meter = s.json("meter.json");
        assert_eq!(meter["softBatchTokens"], 40_000);
        assert_eq!(meter["atLeast80Percent"], true);
        assert_eq!(meter["warningBand"], level);
        assert_eq!(meter["targetBand"], 0);
        measured(&s, &req);
        assert_eq!(s.json("meter.json"), meter);
    }
}

#[test]
fn a_pinned_floor_requires_a_full_batch_but_never_an_unreachable_goal() {
    let previous: advice::Previous = serde_json::from_value(json!({
        "targetTokens": DEFAULT_TARGET, "estimatedInputTokens": 150_000
    }))
    .unwrap();
    let budget = |growth: u32, selectable: u32| {
        previous.budget(
            None,
            DEFAULT_TARGET,
            advice::Baseline::Measured {
                input: 150_000,
                high_cache: true,
            },
            150_000 + growth,
            selectable,
        )
    };
    assert!(budget(5_000, 39_999).notice.is_none());
    assert!(budget(5_000, 40_000).notice.unwrap().contains("~115000"));
    assert_eq!(budget(5_001, 20_000).batch, 20_000);
    assert_eq!(budget(0, 20_000).batch, 20_000);
}

#[test]
fn hot_large_prefix_needs_meaningful_savings_even_on_a_fast_step() {
    let previous: advice::Previous = serde_json::from_value(json!({
        "targetTokens": DEFAULT_TARGET, "estimatedInputTokens": 244_000
    }))
    .unwrap();
    let budget = |window, high_cache, selectable| {
        previous.budget(
            window,
            DEFAULT_TARGET,
            advice::Baseline::Measured {
                input: 260_001,
                high_cache,
            },
            260_000,
            selectable,
        )
    };
    let deferred = budget(None, true, 65_000);
    assert_eq!(deferred.batch, 65_001);
    assert_eq!(deferred.target_band, 0);
    assert!(deferred.notice.is_none());
    assert!(budget(None, true, 65_001).notice.is_some());
    assert_eq!(budget(None, false, 20_000).batch, 20_000);
    let hard = budget(Some(300_000), true, 0);
    assert_eq!(hard.window_band, 3);
    assert!(hard.notice.unwrap().contains("90% full"));
}

#[test]
fn excluding_a_large_block_rearms_the_soft_budget_at_the_remaining_size() {
    for (remaining, band, next) in [
        (119_000, 0, 120_000),
        (121_000, 1, 160_000),
        (141_000, 2, 180_000),
    ] {
        let s = Session::new();
        let rows = [
            CanonicalMessage::text(MessageRole::User, "first"),
            CanonicalMessage::text(
                MessageRole::Assistant,
                "x".repeat(4 * (221_000 - remaining)),
            ),
            CanonicalMessage::text(MessageRole::User, "next"),
            CanonicalMessage::text(MessageRole::Assistant, "y".repeat(4 * remaining)),
            CanonicalMessage::text(MessageRole::User, "continue"),
        ];
        let mut req = request(&rows);
        req.limits.max_input_tokens = Some(300_000);
        measured(&s, &req);
        assert_eq!(s.json("meter.json")["targetBand"], 6);
        s.edit(|m| m["exclude"] = json!([s.first()["id"]]));
        for _ in 0..2 {
            let view = measured(&s, &req);
            assert_eq!(view.last(), rows.last());
            assert_eq!(s.json("meter.json")["targetBand"], band, "{remaining}");
        }
        append(&mut req, next, next - 100, 200);
        let view = measured(&s, &req);
        assert!(
            serde_json::to_string(view.last().unwrap())
                .unwrap()
                .contains("Working budget")
        );
        assert_eq!(s.json("meter.json")["warningBand"], 0);
    }
}
