use super::*;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Mutex;

struct Reviewer {
    replies: Mutex<VecDeque<StructuredCallOutcome<Reply>>>,
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl SemanticReviewer for Reviewer {
    async fn review(&self, prompt: String) -> StructuredCallOutcome<Reply> {
        self.prompts.lock().unwrap().push(prompt);
        self.replies.lock().unwrap().pop_front().expect("unexpected retry")
    }
}

fn reply(verdict: &str, files: &[&str]) -> StructuredCallOutcome<Reply> {
    StructuredCallOutcome::Success(Reply {
        decision: Verdict::Equivalent,
        verdict: verdict.into(),
        differences: vec![],
        primary_concern: String::new(),
        files: files.iter().map(|path| (*path).into()).collect(),
    })
}

fn comparison() -> RangeDiff {
    let patch = |content| {
        json!({"merge_base_commit": {"sha": "base"}, "files": [{
            "filename": "feature.rs", "status": "modified",
            "patch": format!("@@ -1 +1 @@\n-old\n+{content}"),
            "additions": 1, "deletions": 1
        }]})
    };
    RangeDiff {
        before: source::parse_diff(&patch("approved"), "approved").unwrap(),
        after: source::parse_diff(&patch("repaired"), "repaired").unwrap(),
    }
}

#[tokio::test]
async fn malformed_replies_retry_with_feedback_and_can_return_equivalent() {
    for (malformed, error) in [
        (reply("", &["feature.rs"]), "one-line verdict"),
        (reply("   ", &["feature.rs"]), "one-line verdict"),
        (reply("Safe\n", &["feature.rs"]), "one-line verdict"),
        (reply("Safe\nbut multiline", &["feature.rs"]), "one-line verdict"),
        (reply("Safe\rbut multiline", &["feature.rs"]), "one-line verdict"),
        (reply("Safe", &[]), "affected files"),
        (reply("Safe", &["outside.rs"]), "outside the PR"),
        (
            StructuredCallOutcome::InvalidOutput("missing tool".into()),
            "missing tool",
        ),
    ] {
        let model = Reviewer {
            replies: Mutex::new(VecDeque::from([
                malformed,
                reply("Preserves behavior", &["feature.rs"]),
            ])),
            prompts: Mutex::new(vec![]),
        };
        assert_eq!(
            assess_comparison(&comparison(), &model).await.unwrap(),
            Decision::Equivalent("Preserves behavior (feature.rs)".into())
        );
        let prompts = model.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains(error));
        assert!(prompts[1].starts_with(&prompts[0]));
    }
}

#[tokio::test]
async fn persistent_malformed_replies_hold_with_unvalidated_verdict() {
    for (malformed, error) in [
        (reply(" \n ", &["feature.rs"]), "one-line verdict"),
        (reply(" Safe ", &[]), "affected files"),
        (reply(" Safe ", &["outside.rs"]), "outside the PR: outside.rs"),
        (
            StructuredCallOutcome::InvalidOutput("missing tool".into()),
            "missing tool",
        ),
    ] {
        let decoded = matches!(malformed, StructuredCallOutcome::Success(_));
        let model = Reviewer {
            replies: Mutex::new(VecDeque::from(vec![malformed; 3])),
            prompts: Mutex::new(vec![]),
        };
        let Decision::NeedsReview(reason) = assess_comparison(&comparison(), &model).await.unwrap() else {
            panic!("malformed output must never authorize a merge")
        };
        assert!(reason.contains(error), "{reason}");
        if decoded {
            assert!(
                reason.contains("Unvalidated model reply: decision=equivalent"),
                "{reason}"
            );
            assert!(
                reason.contains("verdict=\"\"") || reason.contains("verdict=\"Safe\""),
                "{reason}"
            );
        }
        assert_eq!(model.prompts.lock().unwrap().len(), 3);
        assert!(model.replies.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn valid_needs_review_is_final_even_after_malformed_output() {
    let model = Reviewer {
        replies: Mutex::new(VecDeque::from([
            reply("", &["feature.rs"]),
            StructuredCallOutcome::Success(Reply {
                decision: Verdict::NeedsReview,
                verdict: "The conflict-fix result changes behavior the original PR change did not include.".into(),
                differences: vec![Difference {
                    kind: DifferenceKind::BehaviorChange,
                    detail: "Changes behavior".into(),
                }],
                primary_concern: "Enrollment no longer matches the original PR change.".into(),
                files: vec!["feature.rs".into()],
            }),
        ])),
        prompts: Mutex::new(vec![]),
    };
    let expected = "\
The conflict-fix result changes behavior the original PR change did not include.

Differences:
- Behavior change: Changes behavior

Primary concern:
Enrollment no longer matches the original PR change.

Files:
- `feature.rs`";
    assert_eq!(
        assess_comparison(&comparison(), &model).await.unwrap(),
        Decision::NeedsReview(expected.into())
    );
    assert_eq!(model.prompts.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn transport_and_rate_limit_failures_during_retry_stay_transient() {
    for outcome in [
        StructuredCallOutcome::Transport("timeout".into()),
        StructuredCallOutcome::ApiError {
            status: 429,
            snippet: "rate limit".into(),
        },
    ] {
        let model = Reviewer {
            replies: Mutex::new(VecDeque::from([reply("", &["feature.rs"]), outcome.clone()])),
            prompts: Mutex::new(vec![]),
        };
        assert_eq!(
            assess_comparison(&comparison(), &model).await.unwrap_err(),
            TransientFailure(outcome.detail())
        );
        assert_eq!(model.prompts.lock().unwrap().len(), 2);
    }
}

#[test]
fn schema_constrains_verdict_and_files_and_unvalidated_verdict_is_bounded() {
    let properties = &repair_review_schema()["properties"];
    assert_eq!(properties["verdict"]["minLength"], 1);
    assert_eq!(properties["verdict"]["pattern"], "^[^\\r\\n]+$");
    assert_eq!(
        properties["differences"]["items"]["properties"]["kind"]["enum"],
        json!([
            "removed_test",
            "changed_test",
            "reverted_docs",
            "behavior_change",
            "other"
        ])
    );
    assert_eq!(properties["files"]["minItems"], 1);
    let StructuredCallOutcome::Success(reply) = reply(&format!(" {} ", "é".repeat(400)), &[]) else {
        unreachable!()
    };
    let detail = unvalidated_reply(&reply);
    assert!(detail.contains(&"é".repeat(300)));
    assert!(!detail.contains(&"é".repeat(301)));
}
