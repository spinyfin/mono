use super::*;
use serde_json::json;
use std::sync::Mutex;

struct Reviewer {
    outcome: StructuredCallOutcome<Reply>,
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl SemanticReviewer for Reviewer {
    async fn review(&self, prompt: String) -> StructuredCallOutcome<Reply> {
        self.prompts.lock().unwrap().push(prompt);
        self.outcome.clone()
    }
}

fn reviewer(decision: &str, summary: &str, files: &[&str]) -> Reviewer {
    let verdict = match decision {
        "equivalent" => Verdict::Equivalent,
        _ => Verdict::NeedsReview,
    };
    Reviewer {
        outcome: StructuredCallOutcome::Success(Reply {
            decision: verdict,
            summary: summary.to_owned(),
            files: files.iter().map(|path| (*path).to_owned()).collect(),
        }),
        prompts: Mutex::new(vec![]),
    }
}

fn diff(base: &str, patch: &str) -> serde_json::Value {
    json!({"merge_base_commit": {"sha": base}, "files": [{
        "filename": "src/feature.rs", "status": "modified", "patch": patch,
        "additions": patch.lines().filter(|s| s.starts_with('+')).count(),
        "deletions": patch.lines().filter(|s| s.starts_with('-')).count()
    }]})
}

#[test]
fn review_request_forces_the_typed_tool_schema() {
    let spec = review_spec("claude-sonnet-4-6", "prompt".into());
    let body = serde_json::to_value(boss_engine_structured_call::build_request(&spec)).expect("serialises");
    assert_eq!(body["tool_choice"]["type"], "tool");
    assert_eq!(body["tool_choice"]["name"], TOOL_NAME);
    assert_eq!(body["tools"][0]["name"], TOOL_NAME);
    assert_eq!(
        body["tools"][0]["input_schema"]["required"],
        json!(["decision", "summary", "files"])
    );
    assert_eq!(
        body["tools"][0]["input_schema"]["properties"]["decision"]["enum"],
        json!(["equivalent", "needs_review"])
    );
}

#[tokio::test]
async fn pure_rebase_compares_each_pr_patch_and_does_not_review_main_changes() {
    let comparison = RangeDiff {
        before: source::parse_diff(&diff("old-main", "@@ -1 +1 @@ fn feature\n-old\n+approved"), "approved").unwrap(),
        after: source::parse_diff(
            &diff("new-main", "@@ -100 +100 @@ fn feature\n-old\n+approved"),
            "rebased",
        )
        .unwrap(),
    };
    let model = reviewer("needs_review", "must not be called", &["src/feature.rs"]);
    assert!(matches!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn structural_reconciliation_reviews_both_actual_pr_patches() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!("fixtures/experiment_focus.json")).unwrap();
    let comparison = RangeDiff {
        before: source::parse_diff(&fixture["before"], "e2544cf").unwrap(),
        after: source::parse_diff(&fixture["after"], "7503502").unwrap(),
    };
    assert_ne!(comparison.before.merge_base, comparison.after.merge_base);
    assert_ne!(comparison.before.files, comparison.after.files);
    let model = reviewer(
        "equivalent",
        "Groups related parameters into a struct and adapts callers without changing either behavior.",
        &[
            "tools/boss/engine/feature-flags/src/experiments.rs",
            "tools/boss/engine/core/src/cost_report/outcomes.rs",
            "tools/boss/engine/app/src/app/cost.rs",
        ],
    );
    let decision = assess_comparison(&comparison, &model).await.unwrap();
    assert!(
        matches!(decision, Decision::Equivalent(ref detail) if detail.contains("Groups related parameters") && detail.contains("outcomes.rs"))
    );
    let prompts = model.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains(&comparison.before.merge_base));
    assert!(prompts[0].contains(&comparison.after.merge_base));
    assert!(prompts[0].contains("Grouping related parameters into a struct"));
    assert!(
        !prompts[0].contains("grouping main's primary_stage"),
        "prompt must not use the incident-specific example"
    );
    // Distinctive fixture-only patch text: this identifier is in the checked-in
    // hunks and is not part of the generic prompt.
    assert!(prompts[0].contains("build_experiment_outcomes_for_drivers"));
    assert!(prompts[0].contains("954a8ee24ea6d4cefc240cffd1d9885117f6248d"));
}

#[tokio::test]
async fn changed_behavior_returns_files_and_plain_explanation() {
    let comparison = RangeDiff {
        before: source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+filter(driver)"), "approved").unwrap(),
        after: source::parse_diff(
            &diff("new-base", "@@ -1 +1 @@\n-old\n+enroll_every_driver()"),
            "repaired",
        )
        .unwrap(),
    };
    let model = reviewer(
        "needs_review",
        "Enrolls every driver instead of only the approved drivers.",
        &["src/feature.rs"],
    );
    assert_eq!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::NeedsReview("Enrolls every driver instead of only the approved drivers. (src/feature.rs)".into())
    );
}

#[tokio::test]
async fn incomplete_or_invalid_model_output_needs_review() {
    let comparison = RangeDiff {
        before: source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+approved"), "approved").unwrap(),
        after: source::parse_diff(&diff("new-base", "@@ -1 +1 @@\n-old\n+repaired"), "repaired").unwrap(),
    };
    let model = Reviewer {
        outcome: StructuredCallOutcome::InvalidOutput("model did not call the emit_repair_review tool".into()),
        prompts: Mutex::new(vec![]),
    };
    assert!(matches!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::NeedsReview(ref detail) if detail.contains("emit_repair_review")
    ));
    assert_eq!(
        parse_decision(
            Reply {
                decision: Verdict::Equivalent,
                summary: String::new(),
                files: vec!["src/feature.rs".into()],
            },
            &comparison,
        ),
        Decision::NeedsReview("Repair review did not give a one-line explanation.".into())
    );
    assert_eq!(
        parse_decision(
            Reply {
                decision: Verdict::Equivalent,
                summary: "Safe".into(),
                files: vec![],
            },
            &comparison,
        ),
        Decision::NeedsReview("Repair review did not identify the affected files.".into())
    );
    assert_eq!(
        parse_decision(
            Reply {
                decision: Verdict::Equivalent,
                summary: "Safe".into(),
                files: vec!["unrelated.rs".into()],
            },
            &comparison,
        ),
        Decision::NeedsReview("Repair review named a file outside the PR: unrelated.rs".into())
    );
}

#[tokio::test]
async fn oversized_comparison_needs_review_without_calling_the_model() {
    let huge = format!("@@ -1 +1 @@\n-old\n+{}", "x".repeat(MAX_COMPARISON_BYTES));
    let comparison = RangeDiff {
        before: source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+approved"), "approved").unwrap(),
        after: source::parse_diff(&diff("new-base", &huge), "repaired").unwrap(),
    };
    let model = reviewer("equivalent", "must not be called", &["src/feature.rs"]);
    assert!(matches!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::NeedsReview(ref detail) if detail.contains("too large")
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn transient_model_failure_is_not_a_review_verdict() {
    let comparison = RangeDiff {
        before: source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+approved"), "approved").unwrap(),
        after: source::parse_diff(&diff("new-base", "@@ -1 +1 @@\n-old\n+repaired"), "repaired").unwrap(),
    };
    let model = Reviewer {
        outcome: StructuredCallOutcome::Transport("timeout".into()),
        prompts: Mutex::new(vec![]),
    };
    let err = assess_comparison(&comparison, &model).await.unwrap_err();
    assert_eq!(err.0, "timeout");
}

#[test]
fn missing_or_truncated_github_evidence_is_incomplete() {
    let mut value = diff("base", "@@ -1 +1 @@\n-old\n+new");
    value["files"][0]["additions"] = json!(2);
    assert!(matches!(
        source::parse_diff(&value, "head"),
        Err(SourceError::Incomplete(_))
    ));
    value["files"][0]["patch"] = serde_json::Value::Null;
    assert!(matches!(
        source::parse_diff(&value, "head"),
        Err(SourceError::Incomplete(_))
    ));
    value["files"] = json!(vec![diff("base", "+x")["files"][0].clone(); 300]);
    assert!(matches!(
        source::parse_diff(&value, "head"),
        Err(SourceError::Incomplete(_))
    ));
    assert!(matches!(
        source::parse_diff(&json!({}), "head"),
        Err(SourceError::Incomplete(_))
    ));
}

#[test]
fn incomplete_evidence_needs_review_and_fetch_failures_are_transient() {
    assert!(matches!(
        from_source_error(SourceError::Incomplete("truncated patch for src/feature.rs".into())),
        Ok(Decision::NeedsReview(ref detail)) if detail.contains("truncated")
    ));
    assert!(matches!(
        from_source_error(SourceError::Fetch("gh api failed".into())),
        Err(TransientFailure(ref detail)) if detail.contains("gh api")
    ));
}

#[test]
fn a_content_preserving_rename_retains_both_paths_even_without_patch_text() {
    let mut value = diff("base", "");
    value["files"][0]["status"] = json!("renamed");
    value["files"][0]["previous_filename"] = json!("old/feature.rs");
    value["files"][0]["patch"] = serde_json::Value::Null;
    let parsed = source::parse_diff(&value, "head").unwrap();
    assert_eq!(parsed.files[0].path, "src/feature.rs");
    assert_eq!(parsed.files[0].previous_path.as_deref(), Some("old/feature.rs"));
    assert_eq!(parsed.files[0].status, "renamed");
}
