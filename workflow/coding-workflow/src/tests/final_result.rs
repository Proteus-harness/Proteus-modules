use super::*;

const PLACEHOLDER: &str = "<empty model response>";
const CURRENT_TOOL_OUTPUT: &str = "current-turn synthetic tool result";
const OLD_TOOL_OUTPUT: &str = "previous-turn synthetic tool result";
const FALLBACK_HEADER: &str =
    "Model returned an empty final response after the last tool call.\n\nLast tool result:\n";

#[derive(Clone, Copy)]
enum Export {
    Single,
    PlanReview,
    Codex,
}

fn stop(message: CanonicalMessage) -> CanonicalModelResponse {
    CanonicalModelResponse::new(message, Vec::new(), FinishReason::Stop)
}

fn check_result(
    export: Export,
    final_parts: Vec<ContentPart>,
    has_current_tool: bool,
    expected: &str,
) {
    let mut input = workflow_input("preview test");
    let prior_call = ToolCall::new("old-fixture", "fixture_only", json!({}));
    let prior_result =
        crate::history::tool_result_message(ToolResult::ok(prior_call.id.clone(), OLD_TOOL_OUTPUT));
    input.history.splice(
        0..0,
        [
            CanonicalMessage::text(MessageRole::User, "prior turn"),
            tool_call_response(prior_call).messages.remove(0),
            prior_result.clone(),
        ],
    );

    let tool = ToolSpec::new(
        "fixture_only",
        "Synthetic result; no tool implementation is used.",
        json!({"type": "object"}),
        ToolSafety::ReadOnly,
    );
    let call = ToolCall::new("current-fixture", "fixture_only", json!({}));
    let result = ToolResult::ok(call.id.clone(), CURRENT_TOOL_OUTPUT);
    let tool_response = tool_call_response(call.clone());
    let requested_tool_message = tool_response.messages[0].clone();
    let final_message = CanonicalMessage::new(MessageRole::Assistant, final_parts);
    let mut responses = Vec::new();
    if matches!(export, Export::PlanReview) {
        responses.push(stop(CanonicalMessage::text(MessageRole::Assistant, "plan")));
    }
    if has_current_tool {
        responses.push(tool_response);
    }
    if matches!(export, Export::PlanReview) {
        responses.push(stop(CanonicalMessage::text(
            MessageRole::Assistant,
            "draft",
        )));
    }
    responses.push(stop(final_message.clone()));
    let expected_requests = responses.len();
    let mut host = FakeHost::with_responses(responses)
        .with_tools(vec![tool.clone()], vec![tool])
        .with_tool_results(if has_current_tool {
            vec![result.clone()]
        } else {
            vec![]
        });
    // Use a full versioned canonical acknowledgment on each checkpoint.
    host.checkpoint_prefix = Some(input.history.clone());

    let output = match export {
        Export::Single => CodingSingleLoopWorkflow::default().run(input, &mut host),
        Export::PlanReview => CodingPlanExecuteReviewWorkflow.run(input, &mut host),
        Export::Codex => CodingCodexLoopWorkflow.run(input, &mut host),
    }
    .expect("in-memory workflow must finish");

    // The same caller path and accepted history must hold even on the red run.
    assert_eq!(
        host.executed_calls.lock().unwrap().as_slice(),
        if has_current_tool {
            std::slice::from_ref(&call)
        } else {
            &[]
        },
    );
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), expected_requests);
    assert!(host.responses.lock().unwrap().is_empty());
    assert!(host.tool_results.lock().unwrap().is_empty());
    assert!(requests[0].messages.contains(&prior_result));
    assert!(requests.last().unwrap().messages.contains(&prior_result));
    if matches!(export, Export::PlanReview) {
        assert!(requests.last().unwrap().tools.is_empty());
        assert_eq!(requests.last().unwrap().tool_choice, ToolChoice::None);
    }

    let checkpoints = host.checkpoints.lock().unwrap();
    let committed = &checkpoints.last().unwrap().history;
    assert_eq!(
        host.checkpoints_at_finish.lock().unwrap().as_slice(),
        &[checkpoints.len()]
    );
    assert_eq!(output.history_replacement, None);
    assert_eq!(output.compactions, committed.compactions);
    assert!(output.compactions.iter().all(|report| !report.changed));
    assert_eq!(output.new_messages, committed.new_messages);
    let mut canonical = Vec::new();
    if has_current_tool {
        let binding = checkpoints
            .iter()
            .flat_map(|checkpoint| &checkpoint.tool_results)
            .find(|binding| binding.execution_call == call)
            .expect("tool result bound before the fake completion");
        let canonical_result = binding.message(result);
        assert!(
            requests
                .last()
                .unwrap()
                .messages
                .contains(&canonical_result)
        );
        canonical.extend([requested_tool_message, canonical_result]);
    }
    canonical.push(final_message);
    assert_eq!(output.new_messages, canonical);
    let events = host.events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::TurnFinished { .. }))
            .count(),
        1,
    );
    assert!(matches!(
        events.last(),
        Some(Event::TurnFinished { output: emitted }) if emitted == &output.output
    ));
    assert_eq!(output.output.text, expected);
}

fn text(text: impl Into<String>) -> ContentPart {
    ContentPart::Text { text: text.into() }
}

fn check_alternate_export(export: Export) {
    check_result(
        export,
        vec![text("")],
        true,
        &format!("{FALLBACK_HEADER}{CURRENT_TOOL_OUTPUT}"),
    );
    check_result(export, vec![text("")], false, PLACEHOLDER);
    check_result(export, vec![text(" \t")], true, " \t");
    check_result(
        export,
        vec![text("one"), text(""), text("🦀")],
        true,
        "one\n\n🦀",
    );
    // This is the only case whose projected terminal text should change.
    check_result(export, vec![text(PLACEHOLDER)], true, PLACEHOLDER);
}

#[test]
fn single_loop_distinguishes_literal_from_missing_final_text() {
    check_alternate_export(Export::Single);
}

#[test]
fn plan_review_distinguishes_literal_from_missing_final_text() {
    check_alternate_export(Export::PlanReview);
}

#[test]
fn stock_codex_stays_strict_with_a_current_tool_result() {
    check_result(Export::Codex, vec![text("")], true, PLACEHOLDER);
    check_result(Export::Codex, vec![text(PLACEHOLDER)], true, PLACEHOLDER);
}

#[test]
fn empty_final_checkpoint_borrows_a_large_model_suffix_without_materializing_it() {
    use crate::{
        sampling::checkpoint_output_text,
        scaffold::{MODEL_MATERIALIZATIONS, TurnScaffold},
    };
    let mut input = workflow_input("inspect result");
    let user = input.history.pop().unwrap();
    input.history = (0..12_000)
        .map(|_| CanonicalMessage::text(MessageRole::Assistant, "history"))
        .chain([user])
        .collect();
    let mut host = FakeHost::default();
    let mut turn = TurnScaffold::begin(&mut host, &mut input).unwrap();
    turn.append_shared_messages([crate::history::tool_result_message(ToolResult::ok(
        "accepted".to_owned(),
        "canonical result",
    ))]);
    turn.append_private([crate::history::tool_result_message(ToolResult::ok(
        "local".to_owned(),
        "latest model-only result",
    ))]);
    MODEL_MATERIALIZATIONS.with(|count| count.set(0));
    let output = checkpoint_output_text(
        &mut turn,
        &mut host,
        stop(CanonicalMessage::new(MessageRole::Assistant, Vec::new())),
        Ok(None),
    )
    .unwrap();
    assert_eq!(output, format!("{FALLBACK_HEADER}latest model-only result"));
    assert_eq!(host.checkpoints.lock().unwrap().len(), 1);
    assert_eq!(
        host.checkpoints.lock().unwrap()[0]
            .history
            .new_messages
            .len(),
        2
    );
    MODEL_MATERIALIZATIONS.with(|count| assert_eq!(count.get(), 0));
}

#[test]
fn reversed_suffix_matches_projected_order_at_every_boundary() {
    use crate::scaffold::TurnScaffold;
    let mut input = workflow_input("query");
    let user = input.history.pop().unwrap();
    let row = |text| CanonicalMessage::text(MessageRole::Assistant, text);
    input.history = vec![row("older"), row("newer"), user];
    let mut host = FakeHost::default();
    let mut turn = TurnScaffold::begin_without_context(&mut host, &mut input).unwrap();
    turn.insert_model_rows(0, [row("prefix first"), row("prefix second")]);
    turn.insert_model_rows(3, [row("between")]);
    turn.append_private([row("trailing first"), row("trailing second")]);
    let materialized = turn.model_snapshot();
    for start in 0..=materialized.len() {
        assert!(
            turn.model_suffix_rev(start)
                .eq(materialized[start..].iter().rev())
        );
    }
}
