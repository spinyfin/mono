use super::*;

fn tool_input(response: &mut Value) -> &mut Value {
    &mut response["content"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|block| block["type"] == "tool_use")
        .unwrap()["input"]
}

#[tokio::test]
async fn token_limit_is_truncation_even_when_tool_input_is_valid() {
    // Some providers return a valid partial object at the output limit. Never
    // accept it or retry it as a missing-field error, even if serde accepts it.
    for input in [
        tool_input(&mut tool_use_response()).clone(),
        json!({"tasks": []}),
        Value::Null,
    ] {
        let server = MockServer::start().await;
        let mut response = tool_use_response();
        *tool_input(&mut response) = input;
        response["stop_reason"] = json!("max_tokens");
        response["usage"] = json!({"output_tokens": PLANNER_MAX_TOKENS});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(1)
            .mount(&server)
            .await;
        let outcome = plan_with_call(&mock_call(&server.uri()), &sample_input()).await;
        assert!(matches!(outcome, PlannerOutcome::Truncated(_)), "{outcome:?}");
        assert_eq!(outcome.tag(), "truncated_output");
        let detail = outcome.detail();
        assert!(detail.contains("stop_reason=max_tokens"));
        assert!(detail.contains(&format!("output_tokens={PLANNER_MAX_TOKENS}")));
        assert!(detail.contains("tool_input_bytes="));
        server.verify().await;
    }
}

#[tokio::test]
async fn maximum_breakdown_has_room_for_detailed_briefs_and_graph() {
    let input = sample_input();
    let mut response = tool_use_response();
    let graph = tool_input(&mut response);
    let template = graph["tasks"][0].clone();
    let tasks: Vec<Value> = (0..input.max_tasks).map(|i| {
        let mut task = template.clone();
        task["handle"] = json!(format!("task-{i}"));
        task["name"] = json!(format!("Implement component {i}"));
        task["ordinal"] = json!(i);
        task["description"] = json!(format!(
            "{}\n{}",
            "Implement the component and its public interface. Preserve existing callers, validate inputs, cover success and failure paths, and document the behavior. ".repeat(6),
            template["description"].as_str().unwrap(),
        ));
        task
    }).collect();
    let edges: Vec<Value> = (1..input.max_tasks)
        .flat_map(|i| {
            (i.saturating_sub(2)..i).map(move |j| {
                json!({
                    "dependent": format!("task-{i}"), "prerequisite": format!("task-{j}")
                })
            })
        })
        .collect();
    graph["tasks"] = json!(tasks);
    graph["edges"] = json!(edges);
    graph["notes"] = json!("Each implementation entry is preserved with its prerequisites and acceptance criteria.");
    // UTF-8 byte count is a conservative token upper bound for this ASCII
    // JSON fixture. No tokenizer approximation such as chars / 4 is needed.
    // Include pretty-print whitespace and reserve room for other output.
    let bytes = serde_json::to_string_pretty(graph).unwrap().len();
    let request = build_request_body(&input, PLANNER_MODEL);
    let budget = request["max_tokens"].as_u64().unwrap() as usize;
    assert!(bytes + 4_096 < budget, "{bytes} bytes plus headroom exceeds {budget}");
    response["stop_reason"] = json!("tool_use");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .expect(1)
        .mount(&server)
        .await;
    let outcome = plan_with_call(&mock_call(&server.uri()), &input).await;
    let PlannerOutcome::Success(output) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(output.tasks.len(), input.max_tasks);
    assert_eq!(output.confidence, Confidence::High);
    assert!(!output.notes.is_empty());
}
