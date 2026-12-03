use super::*;

#[test]
fn sampling_uses_one_selection_snapshot_without_a_second_visibility_request() {
    for workflow in [
        Box::new(CodingSingleLoopWorkflow::default()) as Box<dyn WorkflowModule>,
        Box::new(CodingCodexLoopWorkflow),
        Box::new(CodingPlanExecuteReviewWorkflow),
    ] {
        let read = test_tool("read_file", "read", ToolSafety::ReadOnly);
        let hidden = test_tool("hidden_read", "hidden", ToolSafety::ReadOnly);
        let mut host = FakeHost::default().with_tools(vec![read.clone(), hidden], vec![read]);
        host.selection_metadata =
            json!({"selector":"fixture", "hidden":1, "nested":{"stable":true}});
        workflow.run(workflow_input("answer"), &mut host).unwrap();
        let requests = host.requests.lock().unwrap();
        assert!(!requests.is_empty());
        assert_eq!(host.tool_selections.lock().unwrap().len(), requests.len());
        assert_eq!(host.visible_tool_requests.load(Ordering::SeqCst), 0);
        for request in requests.iter() {
            assert_eq!(request.metadata["tool_selection"], host.selection_metadata);
            assert!(!request.tools.iter().any(|tool| tool.name == "hidden_read"));
        }
    }
}

#[test]
fn plan_hidden_detection_filters_candidate_safety_before_adding_meta_tools() {
    for hidden_safety in [ToolSafety::WritesFiles, ToolSafety::ReadOnly] {
        let read = test_tool("read_file", "read", ToolSafety::ReadOnly);
        let hidden = test_tool("hidden", "hidden", hidden_safety.clone());
        let mut host = FakeHost::default().with_tools(vec![read.clone(), hidden], vec![read]);
        CodingPlanExecuteReviewWorkflow
            .run(workflow_input("answer"), &mut host)
            .unwrap();
        let requests = host.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let names = |index: usize| {
            requests[index]
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(0).contains(&dynamic_tools::TOOL_SEARCH),
            matches!(hidden_safety, ToolSafety::ReadOnly)
        );
        assert!(!names(0).contains(&dynamic_tools::TOOL_CALL));
        assert!(names(1).contains(&dynamic_tools::TOOL_SEARCH));
        assert!(names(1).contains(&dynamic_tools::TOOL_CALL));
        assert!(
            !names(2)
                .iter()
                .any(|name| dynamic_tools::is_meta_tool(name))
        );
        assert_eq!(host.tool_selections.lock().unwrap().len(), 3);
        assert_eq!(host.visible_tool_requests.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn dynamic_tools_preserve_selected_specs_and_order_when_names_collide() {
    let selected = |name| test_tool(name, "selected schema", ToolSafety::ReadOnly);
    let search = selected(dynamic_tools::TOOL_SEARCH);
    let read = selected("read_file");
    let hidden = selected("hidden_read");
    let call = test_tool(
        dynamic_tools::TOOL_CALL,
        "selected mutating schema",
        ToolSafety::WritesFiles,
    );
    let mut host = FakeHost::default().with_tools(
        vec![search.clone(), read.clone(), call.clone(), hidden],
        vec![search.clone(), call.clone(), read.clone()],
    );
    CodingPlanExecuteReviewWorkflow
        .run(workflow_input("answer"), &mut host)
        .unwrap();

    let describe = dynamic_tools::meta_tool_specs_for_phase("plan")
        .into_iter()
        .find(|tool| tool.name == dynamic_tools::TOOL_DESCRIBE)
        .unwrap();
    let requests = host.requests.lock().unwrap();
    assert_eq!(
        requests[0].tools,
        [search.clone(), read.clone(), describe.clone()]
    );
    assert_eq!(requests[1].tools, [search, call, read, describe]);
    assert!(requests[2].tools.is_empty());
}

#[test]
fn no_hidden_candidates_omit_meta_tools_but_explicit_discovery_remains_fresh() {
    let read = test_tool("read_file", "read", ToolSafety::ReadOnly);
    let mut host = FakeHost::default().with_tools(vec![read.clone()], vec![read]);
    CodingSingleLoopWorkflow::default()
        .run(workflow_input("answer"), &mut host)
        .unwrap();
    assert!(
        !host.requests.lock().unwrap()[0]
            .tools
            .iter()
            .any(|tool| dynamic_tools::is_meta_tool(&tool.name))
    );
    assert_eq!(host.visible_tool_requests.load(Ordering::SeqCst), 0);

    // A later explicit lookup sees the current policy-visible set, never the
    // snapshot retained only to construct the earlier model request.
    *host.visible_tools.lock().unwrap() = vec![test_tool(
        "fresh_tool",
        "fresh capability",
        ToolSafety::ReadOnly,
    )];
    let input = workflow_input("discover");
    for (name, args) in [
        (
            dynamic_tools::TOOL_SEARCH,
            json!({"query":"fresh capability"}),
        ),
        (dynamic_tools::TOOL_DESCRIBE, json!({"name":"fresh_tool"})),
        (
            dynamic_tools::TOOL_CALL,
            json!({"name":"fresh_tool","args":{"path":"README.md"}}),
        ),
    ] {
        let result = dynamic_tools::handle_meta_tool_call(
            &host,
            &input,
            &ToolCall::new(new_call_id(), name, args),
            "execute",
        )
        .unwrap();
        assert!(result.ok, "{result:?}");
        assert!(result.output.contains("fresh_tool"));
    }
    assert_eq!(host.visible_tool_requests.load(Ordering::SeqCst), 3);
    assert_eq!(host.executed_calls.lock().unwrap()[0].name, "fresh_tool");
}
