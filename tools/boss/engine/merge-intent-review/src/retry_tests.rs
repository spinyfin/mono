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
    RangeDiff::new(
        source::parse_diff(&patch("approved"), "approved").unwrap(),
        source::parse_diff(&patch("repaired"), "repaired").unwrap(),
    )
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
async fn persistent_malformed_replies_hold_without_exposing_model_output() {
    for (malformed, error) in [
        (reply(" \n ", &["feature.rs"]), "one-line verdict"),
        (reply(" Safe ", &[]), "affected files"),
        (reply(" Safe ", &["outside.rs"]), "outside the PR: outside.rs"),
        (
            StructuredCallOutcome::InvalidOutput("missing tool".into()),
            "missing tool",
        ),
    ] {
        let model = Reviewer {
            replies: Mutex::new(VecDeque::from(vec![malformed; 3])),
            prompts: Mutex::new(vec![]),
        };
        let Decision::StructuredNeedsReview(review) = assess_comparison(&comparison(), &model).await.unwrap() else {
            panic!("malformed output must never authorize a merge")
        };
        assert_eq!(review.summary, "Automatic review could not produce a usable result.");
        assert_eq!(review.items[0].file, "feature.rs");
        let wire = serde_json::to_string(&review).unwrap();
        assert!(!wire.contains("Unvalidated model"));
        assert!(!wire.contains("verdict"));
        assert!(model.prompts.lock().unwrap()[1].contains(error));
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
                    file: "feature.rs".into(),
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
- `feature.rs` — Behavior change: Changes behavior

Primary concern:
Enrollment no longer matches the original PR change.

Files:
- `feature.rs`";
    assert_eq!(
        assess_comparison(&comparison(), &model).await.unwrap(),
        Decision::StructuredNeedsReview(MergeRepairReview {
            summary: expected.lines().next().unwrap().into(),
            primary_concern: Some("Enrollment no longer matches the original PR change.".into()),
            items: vec![MergeRepairReviewItem {
                file: "feature.rs".into(),
                description: "Changes behavior".into(),
            }],
            detail: String::new(),
        })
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
fn schema_constrains_verdict_and_files() {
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
            "reversed_owner_decision",
            "other"
        ])
    );
    assert_eq!(properties["files"]["minItems"], 1);
    assert_eq!(properties["verdict"]["maxLength"], 180);
}

#[tokio::test]
async fn prose_partial_and_overlong_replies_fail_closed_without_raw_details() {
    let base = json!({
        "decision": "needs_review", "verdict": "The conflict fix changes enrollment and needs review.",
        "differences": [{"kind": "behavior_change", "file": "feature.rs", "detail": "Enrolls every driver"}],
        "primary_concern": "Enrollment changed", "files": ["feature.rs"]
    });
    assert!(
        serde_json::from_value::<Reply>(json!({
            "decision": "equivalent", "verdict": "Safe", "files": ["feature.rs"]
        }))
        .is_err(),
        "partial replies cannot approve a merge"
    );
    let valid: Reply = serde_json::from_value(base.clone()).unwrap();
    let Decision::StructuredNeedsReview(review) = parse_decision(&valid, &comparison()).unwrap() else {
        panic!("structured review")
    };
    assert_eq!(review.items[0].file, "feature.rs");
    assert_eq!(review.items[0].description, "Enrolls every driver");
    for raw in [
        "The AFTER patch changed everything. ".repeat(100),
        json!({"decision": "needs_review", "verdict": "Changed behavior"}).to_string(),
        {
            let mut value = base.clone();
            value["differences"][0]["detail"] = json!("Long clause ".repeat(100));
            value.to_string()
        },
        {
            let mut value = base.clone();
            value["differences"][0]["file"] = json!("outside.rs");
            value.to_string()
        },
    ] {
        let outcome = match serde_json::from_str::<Reply>(&raw) {
            Ok(reply) => StructuredCallOutcome::Success(reply),
            Err(_) => StructuredCallOutcome::InvalidOutput(raw.clone()),
        };
        let reviewer = Reviewer {
            replies: Mutex::new(VecDeque::from(vec![outcome; 3])),
            prompts: Mutex::new(vec![]),
        };
        let Decision::StructuredNeedsReview(review) = assess_comparison(&comparison(), &reviewer).await.unwrap() else {
            panic!("invalid reply must require review")
        };
        assert!(review.is_valid());
        assert_eq!(review.items[0].file, "feature.rs");
        assert!(!review.detail.contains(&raw));
        assert!(!review.detail.contains("decision"));
        assert_eq!(reviewer.prompts.lock().unwrap().len(), 3);
    }
}

#[test]
fn ordinary_verdicts_preserve_equivalence_and_per_file_evidence() {
    for verdict in [
        "The fix preserves feature.rs behaviour.",
        "The fix preserves `feature.rs` and v1.2 behaviour.",
        "The fix preserves `feature.rs. Compatible` behaviour.",
        "The fix: preserves feature.rs behaviour.",
        "The conflict fix changes enrollment; it admits every driver.",
        "The conflict fix changes enrollment. It also admits every driver.",
        "The AFTER patch changed behaviour.",
        &"Long verdict ".repeat(100),
    ] {
        let StructuredCallOutcome::Success(mut reply) = reply(verdict, &["feature.rs"]) else {
            unreachable!()
        };
        assert!(matches!(
            parse_decision(&reply, &comparison()).unwrap(),
            Decision::Equivalent(_)
        ));
        reply.decision = Verdict::NeedsReview;
        reply.differences = vec![Difference {
            file: "feature.rs".into(),
            kind: DifferenceKind::BehaviorChange,
            detail: "Changes enrollment".into(),
        }];
        let Decision::StructuredNeedsReview(review) = parse_decision(&reply, &comparison()).unwrap() else {
            panic!("per-file evidence must survive");
        };
        assert_eq!(review.items.len(), 1);
        assert_eq!(review.items[0].file, "feature.rs");
        assert!(review.is_valid());
        if review.summary == verdict {
            assert!(
                !review.detail.contains(verdict.trim()),
                "detail must not repeat the verdict: {}",
                review.detail
            );
        } else {
            assert!(review.summary.contains("1 files"), "{}", review.summary);
            assert!(
                review.detail.contains(verdict.trim()),
                "replaced verdict must remain in detail: {}",
                review.detail
            );
        }
    }
}

#[tokio::test]
async fn retained_review_fields_validate_and_overlong_clauses_are_corrected() {
    // A conflict fix can retain review fields that the approved PR removed.
    // Valid repository paths must survive correction of an overlong clause.
    let paths = [
        "tools/boss/protocol/src/types/task.rs",
        "tools/boss/app-macos/Sources/Models.swift",
        "tools/boss/app-macos/Sources/WorkCardStatus.swift",
        "tools/boss/engine/work-db/src/merge_popover.rs",
        "tools/boss/engine/work-db/src/merge_popover_tests.rs",
        "tools/boss/engine/merge-intent-review/src/omitted_patch_tests.rs",
    ];
    let patch = |content| {
        json!({"merge_base_commit": {"sha": "base"}, "files": paths.iter().map(|path|
        json!({"filename": path, "status": "modified", "patch": format!("@@ -1 +1 @@\n-old\n+{content}"), "additions": 1, "deletions": 1})
    ).collect::<Vec<_>>()})
    };
    let comparison = RangeDiff::new(
        source::parse_diff(&patch("approved"), "approved").unwrap(),
        source::parse_diff(&patch("repaired"), "repaired").unwrap(),
    );
    let reply = Reply {
        decision: Verdict::NeedsReview,
        verdict: "The conflict fix retains the `repair_review` field on `MergePopoverStatus` and structured review rendering logic from main that the approved PR removed.".into(),
        differences: paths.iter().enumerate().map(|(index, path)| Difference {
            file: (*path).into(), kind: if index < 4 { DifferenceKind::BehaviorChange } else { DifferenceKind::ChangedTest },
            detail: "Keeps the structured repair review that the approved PR removed".into(),
        }).collect(),
        primary_concern: "The conflict fix kept main’s repair review field and rendering, which this PR removed.".into(),
        files: paths.iter().map(|path| (*path).into()).collect(),
    };
    let Decision::StructuredNeedsReview(expected) = parse_decision(&reply, &comparison).unwrap() else {
        panic!("valid repository paths and compact descriptions must survive")
    };
    assert_eq!(expected.items.len(), 6);
    let mut long = reply.clone();
    long.differences[0].detail = "Retains the repair review field and its structured rendering. ".repeat(3);
    let reviewer = Reviewer {
        replies: Mutex::new(VecDeque::from([
            StructuredCallOutcome::Success(long),
            StructuredCallOutcome::Success(reply),
        ])),
        prompts: Mutex::new(vec![]),
    };
    assert_eq!(
        assess_comparison(&comparison, &reviewer).await.unwrap(),
        Decision::StructuredNeedsReview(expected)
    );
    let prompts = reviewer.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains(paths[0]));
    assert!(prompts[1].contains("at most 140 characters (received 186)"));
}
