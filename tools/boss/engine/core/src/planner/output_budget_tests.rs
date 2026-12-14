use super::*;

fn tool_input(response: &mut Value) -> &mut Value {
    &mut response["content"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|block| block["type"] == "tool_use")
        .unwrap()["input"]
}

/// A large task graph whose trailing required fields (`notes`, `confidence`)
/// are missing. `merge_order_hints` is omitted too; it has a serde default, so
/// schema validation fails on the required trailing fields.
fn large_breakdown_missing_trailing_fields_response(stop_reason: Option<&str>, output_tokens: Option<u32>) -> Value {
    let mut response = tool_use_response();
    let max_tasks = sample_input().max_tasks;
    let template = tool_input(&mut response)["tasks"][0].clone();
    let tasks: Vec<Value> = (0..max_tasks)
        .map(|i| {
            let mut task = template.clone();
            task["handle"] = json!(format!("task-{i}"));
            task["name"] = json!(format!("Implement component {i}"));
            task["ordinal"] = json!(i);
            task
        })
        .collect();
    let edges: Vec<Value> = (1..max_tasks)
        .map(|i| {
            json!({
                "dependent": format!("task-{i}"),
                "prerequisite": format!("task-{}", i - 1),
            })
        })
        .collect();
    *tool_input(&mut response) = json!({
        "tasks": tasks,
        "edges": edges,
        "breakdown_found": true,
    });
    match stop_reason {
        Some(reason) => response["stop_reason"] = json!(reason),
        None => {
            response.as_object_mut().unwrap().remove("stop_reason");
        }
    }
    match output_tokens {
        Some(tokens) => response["usage"] = json!({ "output_tokens": tokens }),
        None => {
            response.as_object_mut().unwrap().remove("usage");
        }
    }
    response
}

async fn plan_mock_response(response: Value) -> (PlannerOutcome, usize) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .mount(&server)
        .await;
    let outcome = plan_with_call(&mock_call(&server.uri()), &sample_input()).await;
    let requests = server.received_requests().await.expect("requests recorded").len();
    server.verify().await;
    (outcome, requests)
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
async fn maximum_breakdown_parsing_smoke_check() {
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
    // Parsing smoke check for a detailed graph at the task cap. This mock
    // does not measure tokenization, thinking usage, or live generation latency,
    // and cannot establish that arbitrary task descriptions fit the budget.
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

#[test]
fn output_budget_exhausted_from_stop_reason() {
    let response = response_from(json!({
        "content": [],
        "stop_reason": "max_tokens",
        "usage": { "output_tokens": 12 }
    }));
    assert!(output_budget_exhausted(&response));
}

#[test]
fn output_budget_exhausted_from_output_size_when_stop_reason_absent() {
    let response = response_from(json!({
        "content": [],
        "usage": { "output_tokens": PLANNER_MAX_TOKENS }
    }));
    assert!(output_budget_exhausted(&response));
}

#[test]
fn output_budget_not_exhausted_for_complete_tool_use_at_cap() {
    let response = response_from(json!({
        "content": [],
        "stop_reason": "tool_use",
        "usage": { "output_tokens": PLANNER_MAX_TOKENS }
    }));
    assert!(!output_budget_exhausted(&response));
}

#[test]
fn output_budget_not_exhausted_when_neither_signal_is_present() {
    let with_small_complete = response_from(json!({
        "content": [],
        "stop_reason": "tool_use",
        "usage": { "output_tokens": 400 }
    }));
    assert!(!output_budget_exhausted(&with_small_complete));
    let with_no_stop_reason_below_cap = response_from(json!({
        "content": [],
        "usage": { "output_tokens": PLANNER_MAX_TOKENS - 1 }
    }));
    assert!(!output_budget_exhausted(&with_no_stop_reason_below_cap));
    let with_no_metadata = response_from(json!({ "content": [] }));
    assert!(!output_budget_exhausted(&with_no_metadata));
}

#[tokio::test]
async fn large_breakdown_missing_trailing_fields_is_truncation_from_stop_reason_and_output_size() {
    let (outcome, requests) = plan_mock_response(large_breakdown_missing_trailing_fields_response(
        Some("max_tokens"),
        Some(PLANNER_MAX_TOKENS),
    ))
    .await;
    assert!(matches!(outcome, PlannerOutcome::Truncated(_)), "{outcome:?}");
    assert_eq!(outcome.tag(), "truncated_output");
    let detail = outcome.detail();
    assert!(detail.contains("stop_reason=max_tokens"), "{detail}");
    assert!(
        detail.contains(&format!("output_tokens={PLANNER_MAX_TOKENS}")),
        "{detail}"
    );
    assert_eq!(requests, 1, "truncation must not enter the schema retry loop");
}

#[tokio::test]
async fn large_breakdown_missing_trailing_fields_is_truncation_from_output_size_when_stop_reason_absent() {
    let (outcome, requests) = plan_mock_response(large_breakdown_missing_trailing_fields_response(
        None,
        Some(PLANNER_MAX_TOKENS),
    ))
    .await;
    assert!(matches!(outcome, PlannerOutcome::Truncated(_)), "{outcome:?}");
    assert_eq!(outcome.tag(), "truncated_output");
    let detail = outcome.detail();
    assert!(detail.contains("stop_reason=unknown"), "{detail}");
    assert!(
        detail.contains(&format!("output_tokens={PLANNER_MAX_TOKENS}")),
        "{detail}"
    );
    assert_eq!(requests, 1, "output-size confirmation must not schema-retry");
}

#[tokio::test]
async fn missing_trailing_fields_with_small_output_remain_schema_errors() {
    let (outcome, requests) = plan_mock_response(large_breakdown_missing_trailing_fields_response(
        Some("tool_use"),
        Some(400),
    ))
    .await;
    assert!(matches!(outcome, PlannerOutcome::InvalidOutput(_)), "{outcome:?}");
    assert_eq!(outcome.tag(), "invalid_output");
    let detail = outcome.detail();
    assert!(detail.contains("stop_reason=tool_use"), "{detail}");
    assert!(detail.contains("output_tokens=400"), "{detail}");
    assert!(
        detail.contains("missing field") && (detail.contains("`notes`") || detail.contains("`confidence`")),
        "schema error must name a trailing required field: {detail}"
    );
    assert_eq!(
        requests, PLANNER_VALIDATION_ATTEMPTS as usize,
        "a genuine schema miss still uses the validation retry"
    );
}

#[tokio::test]
async fn missing_trailing_fields_without_stop_reason_or_output_size_cannot_confirm_truncation() {
    let (outcome, requests) = plan_mock_response(large_breakdown_missing_trailing_fields_response(None, None)).await;
    assert!(matches!(outcome, PlannerOutcome::InvalidOutput(_)), "{outcome:?}");
    assert_eq!(outcome.tag(), "invalid_output");
    let detail = outcome.detail();
    assert!(detail.contains("stop_reason=unknown"), "{detail}");
    assert!(detail.contains("output_tokens=unknown"), "{detail}");
    assert_eq!(
        requests, PLANNER_VALIDATION_ATTEMPTS as usize,
        "without stop reason or output size the cause stays an unconfirmed schema miss"
    );
}
