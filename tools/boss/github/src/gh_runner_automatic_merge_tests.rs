use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

struct FakeRunner {
    response: Value,
    calls: Mutex<Vec<Value>>,
    status: Option<u16>,
    routes: HashMap<String, std::result::Result<Value, u16>>,
}

impl FakeRunner {
    fn new(response: Value) -> Self {
        Self {
            response,
            calls: Mutex::new(Vec::new()),
            status: None,
            routes: HashMap::new(),
        }
    }

    fn routed(routes: Vec<(&str, std::result::Result<Value, u16>)>) -> Self {
        Self {
            response: Value::Null,
            calls: Mutex::new(Vec::new()),
            status: None,
            routes: routes.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        }
    }

    fn result_for(&self, path: Option<&str>) -> std::result::Result<Value, GhRunnerError> {
        if let Some(path) = path
            && let Some(outcome) = self.routes.get(path)
        {
            return match outcome {
                Ok(body) => Ok(body.clone()),
                Err(status) => Err(GhRunnerError::with_status(*status, "request failed")),
            };
        }
        match self.status {
            Some(status) => Err(GhRunnerError::with_status(status, "request failed")),
            None => Ok(self.response.clone()),
        }
    }
}

#[async_trait]
impl GhRunner for FakeRunner {
    async fn graphql(
        &self,
        query: &str,
        vars: &[(&str, &str)],
        _: Option<&str>,
    ) -> std::result::Result<Value, GhRunnerError> {
        self.calls
            .lock()
            .unwrap()
            .push(serde_json::json!({"query": query, "vars": vars}));
        self.result_for(None)
    }

    async fn rest_get(&self, path: &str, _: Option<&str>) -> std::result::Result<GhResponse, GhRunnerError> {
        self.calls.lock().unwrap().push(serde_json::json!({"path": path}));
        self.result_for(Some(path)).map(|body| GhResponse { body })
    }

    async fn rest_post(
        &self,
        path: &str,
        body: &Value,
        _: Option<&str>,
    ) -> std::result::Result<GhResponse, GhRunnerError> {
        self.calls
            .lock()
            .unwrap()
            .push(serde_json::json!({"path": path, "body": body}));
        self.result_for(Some(path)).map(|body| GhResponse { body })
    }

    async fn rest_patch(
        &self,
        _: &str,
        _: &[(&str, &str)],
        _: Option<&str>,
    ) -> std::result::Result<GhResponse, GhRunnerError> {
        panic!("unexpected PATCH")
    }
}

#[tokio::test]
async fn status_publication_pins_head_and_preserves_unicode_description() {
    let runner = FakeRunner::new(serde_json::json!({}));
    post_commit_status(
        &runner,
        "acme/widget",
        "head-sha",
        AUTO_MERGE_AUTH_GATE_CONTEXT,
        "pending",
        &"é".repeat(141),
    )
    .await
    .unwrap();
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls[0]["path"], "repos/acme/widget/statuses/head-sha");
    assert_eq!(
        calls[0]["body"],
        serde_json::json!({
            "context": AUTO_MERGE_AUTH_GATE_CONTEXT, "state": "pending", "description": "é".repeat(140)
        })
    );
}

#[tokio::test]
async fn status_read_selects_latest_matching_context_and_propagates_failures() {
    let mut runner = FakeRunner::new(serde_json::json!({"statuses": [
        {"context": "other", "state": "success"},
        {"context": "gate", "state": "pending"},
        {"context": "gate", "state": "success"}
    ]}));
    assert_eq!(
        read_commit_status_state(&runner, "acme/widget", "sha", "gate")
            .await
            .unwrap()
            .as_deref(),
        Some("pending")
    );
    assert_eq!(
        read_commit_status_state(&runner, "acme/widget", "sha", "absent")
            .await
            .unwrap(),
        None
    );
    runner.status = Some(403);
    assert!(
        read_commit_status_state(&runner, "acme/widget", "sha", "gate")
            .await
            .is_err()
    );
    assert!(
        post_commit_status(&runner, "acme/widget", "sha", "gate", "success", "authorized")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn status_read_paginates_to_later_pages_and_rejects_missing_statuses() {
    let page1_statuses: Vec<Value> = (0..REST_PER_PAGE)
        .map(|i| serde_json::json!({"context": format!("other-{i}"), "state": "success"}))
        .collect();
    let runner = FakeRunner::routed(vec![
        (
            "repos/acme/widget/commits/sha/status?per_page=100&page=1",
            Ok(serde_json::json!({"statuses": page1_statuses})),
        ),
        (
            "repos/acme/widget/commits/sha/status?per_page=100&page=2",
            Ok(serde_json::json!({"statuses": [{"context": "gate", "state": "success"}]})),
        ),
    ]);
    assert_eq!(
        read_commit_status_state(&runner, "acme/widget", "sha", "gate")
            .await
            .unwrap()
            .as_deref(),
        Some("success")
    );
    assert_eq!(runner.calls.lock().unwrap().len(), 2);

    let failing_page2 = FakeRunner::routed(vec![
        (
            "repos/acme/widget/commits/sha/status?per_page=100&page=1",
            Ok(serde_json::json!({"statuses": page1_statuses})),
        ),
        ("repos/acme/widget/commits/sha/status?per_page=100&page=2", Err(502)),
    ]);
    assert!(
        read_commit_status_state(&failing_page2, "acme/widget", "sha", "gate")
            .await
            .is_err()
    );

    let missing_statuses = FakeRunner::new(serde_json::json!({"state": "pending"}));
    assert!(
        read_commit_status_state(&missing_statuses, "acme/widget", "sha", "gate")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn required_checks_support_rulesets_and_encode_branch_names() {
    let runner = FakeRunner::new(serde_json::json!([{
        "type": "required_status_checks", "parameters": {"required_status_checks": [{"context": "gate"}]}
    }]));
    assert!(
        branch_requires_status_check(&runner, "acme/widget", "release/stable", "gate")
            .await
            .unwrap()
    );
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]["path"],
        "repos/acme/widget/rules/branches/release%2Fstable?per_page=100&page=1"
    );
}

#[tokio::test]
async fn required_checks_ruleset_match_succeeds_even_when_classic_returns_403() {
    let runner = FakeRunner::routed(vec![
        (
            "repos/acme/widget/rules/branches/main?per_page=100&page=1",
            Ok(serde_json::json!([{
                "type": "required_status_checks",
                "parameters": {"required_status_checks": [{"context": "gate"}]}
            }])),
        ),
        (
            "repos/acme/widget/branches/main/protection/required_status_checks",
            Err(403),
        ),
    ]);
    assert!(
        branch_requires_status_check(&runner, "acme/widget", "main", "gate")
            .await
            .unwrap()
    );
    assert_eq!(runner.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn required_checks_paginates_rulesets_and_propagates_later_page_failure() {
    let page1_rules: Vec<Value> = (0..REST_PER_PAGE)
        .map(|i| serde_json::json!({"type": "deletion", "id": i}))
        .collect();
    let runner = FakeRunner::routed(vec![
        (
            "repos/acme/widget/rules/branches/main?per_page=100&page=1",
            Ok(Value::Array(page1_rules.clone())),
        ),
        (
            "repos/acme/widget/rules/branches/main?per_page=100&page=2",
            Ok(serde_json::json!([{
                "type": "required_status_checks",
                "parameters": {"required_status_checks": [{"context": "gate"}]}
            }])),
        ),
    ]);
    assert!(
        branch_requires_status_check(&runner, "acme/widget", "main", "gate")
            .await
            .unwrap()
    );
    assert_eq!(runner.calls.lock().unwrap().len(), 2);

    let failing_page2 = FakeRunner::routed(vec![
        (
            "repos/acme/widget/rules/branches/main?per_page=100&page=1",
            Ok(Value::Array(page1_rules)),
        ),
        ("repos/acme/widget/rules/branches/main?per_page=100&page=2", Err(500)),
        (
            "repos/acme/widget/branches/main/protection/required_status_checks",
            Err(404),
        ),
    ]);
    assert!(
        branch_requires_status_check(&failing_page2, "acme/widget", "main", "gate")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn required_checks_fail_closed_on_permission_errors() {
    let classic_runner = FakeRunner::routed(vec![
        (
            "repos/acme/widget/rules/branches/main?per_page=100&page=1",
            Ok(serde_json::json!([])),
        ),
        (
            "repos/acme/widget/branches/main/protection/required_status_checks",
            Ok(serde_json::json!({"checks": [{"context": "gate", "app_id": 1}]})),
        ),
    ]);
    assert!(
        branch_requires_status_check(&classic_runner, "acme/widget", "main", "gate")
            .await
            .unwrap()
    );
    assert_eq!(classic_runner.calls.lock().unwrap().len(), 2);

    let mut runner = FakeRunner::new(serde_json::json!([]));
    runner.status = Some(403);
    assert!(
        branch_requires_status_check(&runner, "acme/widget", "main", "gate")
            .await
            .is_err()
    );
    runner.status = Some(404);
    assert!(
        !branch_requires_status_check(&runner, "acme/widget", "main", "gate")
            .await
            .unwrap()
    );

    let classic_403_unconfirmed = FakeRunner::routed(vec![
        (
            "repos/acme/widget/rules/branches/main?per_page=100&page=1",
            Ok(serde_json::json!([])),
        ),
        (
            "repos/acme/widget/branches/main/protection/required_status_checks",
            Err(403),
        ),
    ]);
    assert!(
        branch_requires_status_check(&classic_403_unconfirmed, "acme/widget", "main", "gate")
            .await
            .is_err()
    );

    let rules_403_unconfirmed = FakeRunner::routed(vec![
        ("repos/acme/widget/rules/branches/main?per_page=100&page=1", Err(403)),
        (
            "repos/acme/widget/branches/main/protection/required_status_checks",
            Err(404),
        ),
    ]);
    assert!(
        branch_requires_status_check(&rules_403_unconfirmed, "acme/widget", "main", "gate")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn enqueue_binds_expected_head_and_requires_a_receipt() {
    let mut runner = FakeRunner::new(
        serde_json::json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {"id": "queue-entry"}}}}),
    );
    assert_eq!(
        enqueue_pull_request_for_head(&runner, "PR_node", "authorized-head")
            .await
            .unwrap(),
        "queue-entry"
    );
    {
        let calls = runner.calls.lock().unwrap();
        assert_eq!(
            calls[0]["vars"],
            serde_json::json!([["pr", "PR_node"], ["head", "authorized-head"]])
        );
        assert!(calls[0]["query"].as_str().unwrap().contains("expectedHeadOid: $head"));
    }
    runner.response["errors"] = serde_json::json!([{"message": "head changed"}]);
    assert!(
        enqueue_pull_request_for_head(&runner, "PR_node", "authorized-head")
            .await
            .is_err()
    );
    runner.response = serde_json::json!({"data": {"enqueuePullRequest": null}});
    assert!(
        enqueue_pull_request_for_head(&runner, "PR_node", "authorized-head")
            .await
            .is_err()
    );
    runner.status = Some(503);
    assert!(
        enqueue_pull_request_for_head(&runner, "PR_node", "authorized-head")
            .await
            .is_err()
    );
    runner.calls.lock().unwrap().clear();
    assert!(enqueue_pull_request_for_head(&runner, "PR_node", "").await.is_err());
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[test]
fn repository_identity_requires_complete_metadata() {
    let mut body = serde_json::json!({"number": 7, "changed_files": 2,
        "base": {"repo": {"full_name": "acme/widget", "default_branch": "main"}, "ref": "main", "sha": "base"},
        "head": {"repo": {"full_name": "contributor/widget"}, "sha": "head"}
    });
    let identity = parse_pr_repository_identity(&body).unwrap();
    assert_eq!(identity.base_repository, "acme/widget");
    assert_eq!(identity.head_repository, "contributor/widget");
    assert_eq!(
        (identity.base_sha.as_str(), identity.head_sha.as_str()),
        ("base", "head")
    );
    body["head"]["repo"] = Value::Null;
    assert!(parse_pr_repository_identity(&body).is_err());
    assert!(parse_latest_removed_from_merge_queue_event(&Value::Null).is_none());
}
