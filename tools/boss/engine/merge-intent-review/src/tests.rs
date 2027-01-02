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

fn reviewer(decision: &str, verdict: &str, files: &[&str]) -> Reviewer {
    reviewer_with_differences(decision, verdict, vec![], "", files)
}

fn reviewer_with_differences(
    decision: &str,
    verdict: &str,
    differences: Vec<Difference>,
    primary_concern: &str,
    files: &[&str],
) -> Reviewer {
    let decision = match decision {
        "equivalent" => Verdict::Equivalent,
        _ => Verdict::NeedsReview,
    };
    Reviewer {
        outcome: StructuredCallOutcome::Success(Reply {
            decision,
            verdict: verdict.to_owned(),
            differences,
            primary_concern: primary_concern.to_owned(),
            files: files.iter().map(|path| (*path).to_owned()).collect(),
        }),
        prompts: Mutex::new(vec![]),
    }
}

fn difference(kind: DifferenceKind, detail: &str) -> Difference {
    Difference {
        file: "src/feature.rs".into(),
        kind,
        detail: detail.to_owned(),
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
        json!(["decision", "verdict", "differences", "primary_concern", "files"])
    );
    assert_eq!(
        body["tools"][0]["input_schema"]["properties"]["decision"]["enum"],
        json!(["equivalent", "needs_review"])
    );
}

#[tokio::test]
async fn out_of_scope_file_in_repair_escalates_to_owner_judgement() {
    let comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff(
                "base",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-a\n+c"),
                    ("src/unrelated.rs", "@@ -1 +1 @@\n-x\n+y"),
                ],
            ),
            "repaired",
        )
        .unwrap(),
    );
    // The Ready policy rejects the unexplained extra file without relying on
    // a model to report a behavior change in that file.
    assert!(matches!(
        ending::outside_scope(&comparison),
        Some(Decision::NeedsOwnerJudgement(_))
    ));
    let model = reviewer_with_differences(
        "needs_review",
        "The fix changed behavior and touched an extra file.",
        vec![
            difference(DifferenceKind::BehaviorChange, "Changed feature logic"),
            Difference {
                file: "src/unrelated.rs".into(),
                kind: DifferenceKind::BehaviorChange,
                detail: "Edited unrelated module".into(),
            },
        ],
        "The fix modified an unrelated module.",
        &["src/feature.rs", "src/unrelated.rs"],
    );
    let decision = assess_comparison_with_context(&comparison, &model, &RepairReviewContext::default(), true)
        .await
        .unwrap();
    let Decision::NeedsOwnerJudgement(escalation) = decision else {
        panic!("expected owner judgement escalation, got {decision:?}");
    };
    assert!(escalation.reason.contains("src/unrelated.rs"));
    let note = escalation.ending.unwrap();
    assert_eq!(note.reason, boss_protocol::MergeRequestEndReason::OutsideScope);
    assert_eq!(note.files, vec!["src/unrelated.rs"]);
    assert_eq!(note.approved_head, "approved");
    assert_eq!(note.repaired_head, "repaired");
    let comparison = note.comparison.unwrap();
    assert_eq!(comparison.approved_base, "base");
    assert!(
        comparison
            .files
            .iter()
            .any(|file| file.file == "src/unrelated.rs" && file.repaired_patch.contains("+y"))
    );
}

#[tokio::test]
async fn rebased_file_touched_by_main_is_not_flagged_out_of_scope() {
    let mut comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff(
                "base-new",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-a\n+c"),
                    ("src/caller.rs", "@@ -1 +1 @@\n-call_old()\n+call_new()"),
                ],
            ),
            "repaired",
        )
        .unwrap(),
    );
    comparison.current_main = Some(
        source::parse_diff(
            &files_diff("base-old", &[("src/caller.rs", "@@ -1 +1 @@\n-x\n+call_old()")]),
            "base-new",
        )
        .unwrap(),
    );
    assert!(ending::outside_scope(&comparison).is_none());
    let model = reviewer_with_differences(
        "needs_review",
        "The fix adjusted feature logic.",
        vec![difference(DifferenceKind::BehaviorChange, "Adjusted feature logic")],
        "Feature logic changed during conflict resolution.",
        &["src/feature.rs", "src/caller.rs"],
    );
    let decision = assess_comparison_with_context(&comparison, &model, &RepairReviewContext::default(), true)
        .await
        .unwrap();
    assert!(
        matches!(decision, Decision::StructuredNeedsReview(_)),
        "file touched by main for conflict reconciliation must stay StructuredNeedsReview, got {decision:?}"
    );
}

#[tokio::test]
async fn rebased_repair_without_current_main_flags_unrelated_files() {
    let comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff(
                "base-new",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-a\n+c"),
                    ("src/unrelated.rs", "@@ -1 +1 @@\n-x\n+y"),
                ],
            ),
            "repaired",
        )
        .unwrap(),
    );
    let model = reviewer_with_differences(
        "needs_review",
        "The fix changed behavior and touched an extra file.",
        vec![
            difference(DifferenceKind::BehaviorChange, "Changed feature logic"),
            Difference {
                file: "src/unrelated.rs".into(),
                kind: DifferenceKind::BehaviorChange,
                detail: "Edited unrelated module".into(),
            },
        ],
        "The fix modified an unrelated module.",
        &["src/feature.rs", "src/unrelated.rs"],
    );
    let decision = assess_comparison_with_context(&comparison, &model, &RepairReviewContext::default(), true)
        .await
        .unwrap();
    let Decision::NeedsOwnerJudgement(escalation) = decision else {
        panic!("expected owner judgement escalation when current_main is missing, got {decision:?}");
    };
    assert!(escalation.reason.contains("src/unrelated.rs"));
    let note = escalation.ending.unwrap();
    assert_eq!(note.reason, boss_protocol::MergeRequestEndReason::MissingMainSnapshot);
    let comparison = note.comparison.unwrap();
    assert_eq!(comparison.approved_base, "base-old");
    assert_eq!(comparison.repaired_base, "base-new");
}

#[tokio::test]
async fn reversed_owner_decision_escalates_to_owner_judgement() {
    let comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff("base", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+c")]),
            "repaired",
        )
        .unwrap(),
    );
    let model = reviewer_with_differences(
        "needs_review",
        "The fix switched back to linear backoff.",
        vec![difference(
            DifferenceKind::ReversedOwnerDecision,
            "Reverted exponential backoff chosen by owner",
        )],
        "Reverses the recorded owner decision to keep exponential backoff.",
        &["src/feature.rs"],
    );
    let ctx = RepairReviewContext {
        owner_decisions: vec!["Question: Keep exponential backoff? -> Owner answered: Yes".into()],
    };
    let decision = assess_comparison_with_context(&comparison, &model, &ctx, true)
        .await
        .unwrap();
    let Decision::NeedsOwnerJudgement(escalation) = decision else {
        panic!("expected owner judgement escalation, got {decision:?}");
    };
    assert!(escalation.reason.contains("exponential backoff"));
    assert_eq!(
        escalation.ending.unwrap().reason,
        boss_protocol::MergeRequestEndReason::ReversedOwnerDecision
    );
    assert!(
        model.prompts.lock().unwrap()[0].contains("RECORDED OWNER DECISIONS"),
        "prompt must include recorded owner decisions"
    );
}

#[tokio::test]
async fn pure_rebase_compares_each_pr_patch_and_does_not_review_main_changes() {
    let comparison = RangeDiff::new(
        source::parse_diff(
            &diff(
                "old-main",
                "@@ -1,3 +1,3 @@ fn feature\n old context\n-old\n+approved\n more",
            ),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &diff(
                "new-main",
                "@@ -100,3 +100,3 @@ fn moved\n new context\n-old\n+approved\n later",
            ),
            "rebased",
        )
        .unwrap(),
    );
    let model = reviewer("needs_review", "must not be called", &["src/feature.rs"]);
    assert!(matches!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

fn files_diff(base: &str, files: &[(&str, &str)]) -> serde_json::Value {
    json!({
        "merge_base_commit": {"sha": base},
        "files": files.iter().map(|(name, patch)| json!({
            "filename": name,
            "status": "modified",
            "patch": patch,
            "additions": patch.lines().filter(|s| s.starts_with('+')).count(),
            "deletions": patch.lines().filter(|s| s.starts_with('-')).count()
        })).collect::<Vec<_>>(),
    })
}

#[tokio::test]
async fn binary_inventory_survives_semantic_review_of_text_changes() {
    let value = |base, patch| {
        let mut value = diff(base, patch);
        value["files"].as_array_mut().unwrap().push(json!({
            "filename": "assets/icon", "status": "added", "sha": "blob",
            "binary": true, "size": 2048, "additions": 0, "deletions": 0
        }));
        value
    };
    let comparison = RangeDiff::new(
        source::parse_diff(&value("base", "@@ -1 +1 @@\n-old\n+approved"), "approved").unwrap(),
        source::parse_diff(&value("new-base", "@@ -1 +1 @@\n-old\n+changed"), "repaired").unwrap(),
    );
    let model = reviewer_with_differences(
        "needs_review",
        "Changes the approved behavior.",
        vec![difference(
            DifferenceKind::BehaviorChange,
            "Changes the approved behavior",
        )],
        "The text change needs review.",
        &["src/feature.rs"],
    );
    let Decision::StructuredNeedsReview(review) = assess_comparison(&comparison, &model).await.unwrap() else {
        panic!("expected text finding");
    };
    assert!(review.is_valid());
    assert!(
        review
            .items
            .iter()
            .any(|item| item.file == "assets/icon" && item.description == "Binary change (added, 2048 bytes)")
    );
    let prompts = model.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("assets/icon"));
    assert!(prompts[0].contains("size_bytes"));
}

#[tokio::test]
async fn lockfile_only_regeneration_does_not_need_review() {
    let source = "@@ -1 +1 @@\n-old\n+approved";
    let before = files_diff(
        "old-main",
        &[
            ("src/feature.rs", source),
            ("Cargo.lock", "@@ -1 +1 @@\n-old-lock\n+approved-lock"),
            ("MODULE.bazel.lock", "@@ -1 +1 @@\n-old-mod\n+approved-mod"),
        ],
    );
    let after = files_diff(
        "new-main",
        &[
            (
                "src/feature.rs",
                "@@ -40,3 +40,3 @@\n context\n-old\n+approved\n trailing",
            ),
            ("Cargo.lock", "@@ -8 +8 @@\n-regenerated-a\n+regenerated-b"),
        ],
    );
    let comparison = RangeDiff::new(
        source::parse_diff(&before, "approved").unwrap(),
        source::parse_diff(&after, "rebased").unwrap(),
    );
    let model = reviewer("needs_review", "must not be called", &["src/feature.rs"]);
    assert!(matches!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn authored_line_change_needs_review_and_names_the_files() {
    let comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff(
                "base",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-old\n+filter(driver)"),
                    ("Cargo.lock", "@@ -1 +1 @@\n-old-lock\n+new-lock"),
                ],
            ),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff(
                "new-base",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-old\n+enroll_every_driver()"),
                    ("Cargo.lock", "@@ -1 +1 @@\n-other-lock\n+repaired-lock"),
                ],
            ),
            "repaired",
        )
        .unwrap(),
    );
    let model = reviewer_with_differences(
        "needs_review",
        "Enrolls every driver instead of only the approved drivers.",
        vec![difference(
            DifferenceKind::BehaviorChange,
            "Enrolls every driver instead of only the approved drivers.",
        )],
        "Enrollment changed.",
        &["src/feature.rs"],
    );
    let decision = assess_comparison(&comparison, &model).await.unwrap();
    match decision {
        Decision::StructuredNeedsReview(review) => {
            assert_eq!(review.items[0].file, "src/feature.rs");
            assert_eq!(
                review.items[0].description,
                "Enrolls every driver instead of only the approved drivers."
            );
            assert!(!review.detail.contains("Cargo.lock"), "{}", review.detail);
        }
        other => panic!("expected needs_review, got {other:?}"),
    }
}

#[tokio::test]
async fn comparison_failure_needs_review_and_says_why() {
    let mut value = diff("base", "@@ -1 +1 @@\n-old\n+new");
    value.as_object_mut().unwrap().remove("merge_base_commit");
    assert!(matches!(
        source::parse_diff(&value, "head"),
        Err(SourceError::Incomplete(detail)) if detail.contains("merge base")
    ));
    assert!(matches!(
        from_source_error(SourceError::Incomplete("comparison has no merge base".into())),
        Ok(Decision::NeedsReview(detail)) if detail.contains("merge base")
    ));
    assert!(matches!(
        from_source_error(SourceError::Fetch("failed to fetch the approved head".into())),
        Err(TransientFailure(detail)) if detail.contains("failed to fetch")
    ));
}

#[tokio::test]
async fn structural_reconciliation_reviews_both_actual_pr_patches() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!("fixtures/experiment_focus.json")).unwrap();
    let comparison = RangeDiff::new(
        source::parse_diff(&fixture["before"], "e2544cf").unwrap(),
        source::parse_diff(&fixture["after"], "7503502").unwrap(),
    );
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
    assert!(!review_prompt("").contains("Grouping related parameters into a struct"));
    let prompt = review_prompt("");
    assert!(prompt.contains("original PR change"));
    assert!(prompt.contains("conflict-fix result"));
    assert!(!prompt.contains("BEFORE"));
    assert!(!prompt.contains("AFTER"));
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
    let comparison = RangeDiff::new(
        source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+filter(driver)"), "approved").unwrap(),
        source::parse_diff(
            &diff("new-base", "@@ -1 +1 @@\n-old\n+enroll_every_driver()"),
            "repaired",
        )
        .unwrap(),
    );
    let model = reviewer_with_differences(
        "needs_review",
        "The conflict-fix result enrolls every driver instead of only the drivers the original PR change enrolled.",
        vec![difference(
            DifferenceKind::BehaviorChange,
            "Enrolls every driver instead of only the approved drivers.",
        )],
        "The conflict-fix result changes enrollment behavior the original PR change did not include.",
        &["src/feature.rs"],
    );
    let expected = "\
The conflict-fix result enrolls every driver instead of only the drivers the original PR change enrolled.

Differences:
- `src/feature.rs` — Behavior change: Enrolls every driver instead of only the approved drivers.

Primary concern:
The conflict-fix result changes enrollment behavior the original PR change did not include.

Files:
- `src/feature.rs`";
    assert_eq!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::StructuredNeedsReview(MergeRepairReview {
            summary: expected.lines().next().unwrap().into(),
            primary_concern: Some(
                "The conflict-fix result changes enrollment behavior the original PR change did not include.".into()
            ),
            items: vec![MergeRepairReviewItem {
                file: "src/feature.rs".into(),
                description: "Enrolls every driver instead of only the approved drivers.".into(),
            }],
            detail: String::new(),
        })
    );
    let prompts = model.prompts.lock().unwrap();
    assert!(prompts[0].contains("original_pr_change"));
    assert!(prompts[0].contains("conflict_fix_result"));
    assert!(!prompts[0].contains("BEFORE"));
    assert!(!prompts[0].contains("AFTER"));
}

#[tokio::test]
async fn incomplete_or_invalid_model_output_needs_review() {
    let comparison = RangeDiff::new(
        source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+approved"), "approved").unwrap(),
        source::parse_diff(&diff("new-base", "@@ -1 +1 @@\n-old\n+repaired"), "repaired").unwrap(),
    );
    let model = Reviewer {
        outcome: StructuredCallOutcome::InvalidOutput("model did not call the emit_repair_review tool".into()),
        prompts: Mutex::new(vec![]),
    };
    assert!(matches!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::StructuredNeedsReview(ref review) if review.summary.contains("could not produce a usable result") && review.items[0].file == "src/feature.rs"
    ));
    assert_eq!(
        parse_decision(
            &Reply {
                decision: Verdict::Equivalent,
                verdict: String::new(),
                differences: vec![],
                primary_concern: String::new(),
                files: vec!["src/feature.rs".into()],
            },
            &comparison,
        ),
        Err("Repair review did not give a one-line verdict.".into())
    );
    assert_eq!(
        parse_decision(
            &Reply {
                decision: Verdict::Equivalent,
                verdict: "Safe".into(),
                differences: vec![],
                primary_concern: String::new(),
                files: vec![],
            },
            &comparison,
        ),
        Err("Repair review did not identify the affected files.".into())
    );
    assert_eq!(
        parse_decision(
            &Reply {
                decision: Verdict::Equivalent,
                verdict: "Safe".into(),
                differences: vec![],
                primary_concern: String::new(),
                files: vec!["unrelated.rs".into()],
            },
            &comparison,
        ),
        Err("Repair review named a file outside the PR: unrelated.rs".into())
    );
    assert_eq!(
        parse_decision(
            &Reply {
                decision: Verdict::NeedsReview,
                verdict: "The conflict-fix result changed behavior.".into(),
                differences: vec![],
                primary_concern: String::new(),
                files: vec!["src/feature.rs".into()],
            },
            &comparison,
        ),
        Err("Repair review needs_review must name a difference or primary concern.".into())
    );
}

#[tokio::test]
async fn comparison_size_boundary_preserves_complete_patches_and_fails_closed() {
    for size in [MAX_COMPARISON_BYTES - 1, MAX_COMPARISON_BYTES, MAX_COMPARISON_BYTES + 1] {
        let mut comparison = RangeDiff::new(
            source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+approved"), "approved").unwrap(),
            source::parse_diff(&diff("new-base", "@@ -1 +1 @@\n-old\n+repaired"), "repaired").unwrap(),
        );
        let overhead = serde_json::to_string(&comparison).unwrap().len();
        comparison.after.files[0].patch.push_str(&"x".repeat(size - overhead));
        let serialized = serde_json::to_string(&comparison).unwrap();
        assert_eq!(serialized.len(), size);
        let model = reviewer("equivalent", "Preserves behavior", &["src/feature.rs"]);
        let decision = assess_comparison(&comparison, &model).await.unwrap();
        let prompts = model.prompts.lock().unwrap();
        if size <= MAX_COMPARISON_BYTES {
            assert!(matches!(decision, Decision::Equivalent(_)));
            assert_eq!(*prompts, vec![review_prompt(&serialized)]);
        } else {
            assert!(
                matches!(decision, Decision::StructuredNeedsReview(ref review) if review.primary_concern.as_deref().is_some_and(|c| c.contains("too large")))
            );
            if let Decision::StructuredNeedsReview(review) = &decision {
                let concern = review.primary_concern.as_deref().unwrap();
                assert_eq!(concern.matches("too large").count(), 1, "{concern}");
                assert!(!review.detail.contains("too large"), "{}", review.detail);
            }
            assert!(prompts.is_empty());
        }
    }
}

#[tokio::test]
async fn transient_model_failure_is_not_a_review_verdict() {
    let comparison = RangeDiff::new(
        source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+approved"), "approved").unwrap(),
        source::parse_diff(&diff("new-base", "@@ -1 +1 @@\n-old\n+repaired"), "repaired").unwrap(),
    );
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
fn a_patchless_rename_retains_both_paths_and_blob_identity() {
    let mut value = diff("base", "");
    value["files"][0]["status"] = json!("renamed");
    value["files"][0]["previous_filename"] = json!("old/feature.rs");
    value["files"][0]["patch"] = serde_json::Value::Null;
    value["files"][0]["sha"] = json!("blob-sha");
    let unified = "\
diff --git a/old/feature.rs b/src/feature.rs
similarity index 100%
rename from old/feature.rs
rename to src/feature.rs
";
    let parsed = source::parse_diff_with_unified(&value, "head", unified).unwrap();
    assert_eq!(parsed.files[0].path, "src/feature.rs");
    assert_eq!(parsed.files[0].previous_path.as_deref(), Some("old/feature.rs"));
    assert_eq!(parsed.files[0].status, "renamed");
    assert_eq!(parsed.files[0].evidence.blob_sha.as_deref(), Some("blob-sha"));
}

fn metadata() -> boss_github::pr_files::PrComparisonMetadata {
    boss_github::pr_files::PrComparisonMetadata::builder()
        .number(8)
        .title("Repair review")
        .base_repository("acme/widget")
        .head_repository("fork/widget")
        .head_ref_name("feature")
        .base_sha("pinned-main")
        .head_sha("repaired")
        .changed_files(1)
        .build()
}

#[tokio::test]
async fn malformed_matching_patches_need_review_without_a_model_call() {
    let mut values = vec![
        diff("base", "@@ -1,2 +1,2 @@\n-old\n+new"),
        diff("base", "-old\n+new"),
        diff("base", "@@ -x +1 @@\n-old\n+new"),
        diff("base", "@@ -1 +1 @@\n-old\n+new\n extra"),
        diff("base", "@@ -1 +1 @@\n-old\n+new\n@@ -8 +8 @@"),
    ];
    for origin in [serde_json::Value::Null, json!(""), json!(" ")] {
        let mut rename = diff("base", "");
        rename["files"][0]["status"] = json!("renamed");
        rename["files"][0]["patch"] = serde_json::Value::Null;
        rename["files"][0]["previous_filename"] = origin;
        values.push(rename);
    }
    let model = reviewer("equivalent", "must not be called", &["src/feature.rs"]);
    for value in values {
        let decision = match source::assemble(&metadata(), "approved", "repaired", &value, &value) {
            Ok(comparison) => assess_comparison(&comparison, &model).await,
            Err(err) => from_source_error(err),
        };
        assert!(matches!(decision, Ok(Decision::NeedsReview(_))), "{value}");
    }
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[test]
fn normalization_keeps_two_hunk_boundaries_and_headings() {
    let patch = "@@ -1 +1 @@ fn first\n-old\n+new\n@@ -10 +20 @@\n-before\n+after";
    let parsed = source::parse_diff(&diff("base", patch), "head").unwrap();
    assert_eq!(parsed.files[0].patch, "@@ fn first\n-old\n+new\n@@\n-before\n+after");
    let moved = patch.replace("-1 +1", "-3 +4").replace("-10 +20", "-30 +40");
    assert_eq!(
        parsed.files,
        source::parse_diff(&diff("base", &moved), "head").unwrap().files
    );
}

#[test]
fn authored_lines_drop_context_and_hunk_headers() {
    assert_eq!(
        patch::authored_lines("@@ fn first\n context\n-old\n+new\n trailing\n@@\n-before\n+after"),
        vec!["-old", "+new", "-before", "+after"]
    );
    assert_eq!(
        patch::authored_lines("@@\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file"),
        vec![
            "-old",
            r"\ No newline at end of file",
            "+new",
            r"\ No newline at end of file"
        ]
    );
    assert!(patch::is_generated_lockfile("Cargo.lock"));
    assert!(patch::is_generated_lockfile("tools/foo/MODULE.bazel.lock"));
    assert!(!patch::is_generated_lockfile("Cargo.lock.rs"));
    assert!(!patch::is_generated_lockfile("src/feature.rs"));
}

#[test]
fn complete_insert_delete_and_no_newline_hunks_are_supported() {
    for patch in [
        "@@ -0,0 +1,2 @@\n+one\n+two",
        "@@ -1,2 +0,0 @@\n-one\n-two",
        "@@ -1,2 +1,2 @@\n context\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file",
    ] {
        source::parse_diff(&diff("base", patch), "head").unwrap();
    }
}

#[test]
fn source_assembly_pins_each_head_and_retains_distinct_merge_bases() {
    let metadata = metadata();
    assert_eq!(
        source::comparison_endpoints(&metadata, "approved", "repaired").unwrap(),
        ("acme/widget", "pinned-main", ["approved", "repaired"])
    );
    let before = json!({"merge_base_commit": {"sha": "old-base"}, "files": []});
    let after = diff("new-base", "@@ -1 +1 @@\n-old\n+new");
    let result = source::assemble(&metadata, "approved", "repaired", &before, &after).unwrap();
    assert_eq!(result.before.merge_base, "old-base");
    assert_eq!(result.after.merge_base, "new-base");
    assert_eq!(result.before.head, "approved");
    assert_eq!(result.after.head, "repaired");
    assert!(matches!(
        source::assemble(&metadata, "approved", "different-head", &before, &after),
        Err(SourceError::Fetch(_))
    ));
    let mut metadata = metadata;
    metadata.changed_files = 2;
    assert!(matches!(
        source::assemble(&metadata, "approved", "repaired", &before, &after),
        Err(SourceError::Incomplete(_))
    ));
}

#[test]
fn source_failures_preserve_retryability_through_review_mapping() {
    for (detail, transient) in [
        ("failed to parse gh JSON: expected value", false),
        ("PR metadata is missing required /head/sha", false),
        ("requires a canonical GitHub PR URL, got timeout", false),
        ("failed to parse gh JSON: HTTP 503 timeout", false),
        ("gh: Not Found (HTTP 404)", false),
        ("gh: Forbidden (HTTP 403)", false),
        ("gh: API rate limit exceeded (HTTP 403)", true),
        ("gh: Too Many Requests (HTTP 429)", true),
        ("gh: Service Unavailable (HTTP 503)", true),
        ("error connecting: operation timed out", true),
        ("dial tcp api.github.com: i/o timeout", true),
        ("context deadline exceeded", true),
        ("could not connect to host api.github.com", true),
    ] {
        let result = from_source_error(source::classify_fetch_error(detail));
        if transient {
            assert!(matches!(result, Err(TransientFailure(_))), "{detail}");
        } else {
            assert!(matches!(result, Ok(Decision::NeedsReview(_))), "{detail}");
        }
    }
}

#[tokio::test]
async fn claude_errors_preserve_retryability_through_review_mapping() {
    let comparison = RangeDiff::new(
        source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+approved"), "approved").unwrap(),
        source::parse_diff(&diff("base", "@@ -1 +1 @@\n-old\n+repaired"), "repaired").unwrap(),
    );
    for (outcome, transient) in [
        (
            StructuredCallOutcome::InvalidOutput("invalid response JSON".into()),
            false,
        ),
        (StructuredCallOutcome::Transport("timeout".into()), true),
    ] {
        let model = Reviewer {
            outcome,
            prompts: Mutex::new(vec![]),
        };
        let result = assess_comparison(&comparison, &model).await;
        if transient {
            assert!(matches!(result, Err(TransientFailure(_))));
        } else {
            assert!(matches!(result, Ok(Decision::StructuredNeedsReview(ref review))
                if review.summary == "Automatic review could not produce a usable result."
                    && !review.detail.contains("invalid response JSON")));
        }
        assert_eq!(model.prompts.lock().unwrap().len(), if transient { 1 } else { 3 });
    }
}

struct Fetcher {
    metadata: Result<boss_github::pr_files::PrComparisonMetadata, SourceError>,
    comparison: Result<serde_json::Value, SourceError>,
    requests: Mutex<Vec<(String, String, String)>>,
}

#[async_trait]
impl source::SourceFetcher for Fetcher {
    async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        self.metadata.clone()
    }

    async fn compare(&self, repository: &str, base: &str, head: &str) -> Result<serde_json::Value, SourceError> {
        self.requests
            .lock()
            .unwrap()
            .push((repository.into(), base.into(), head.into()));
        self.comparison.clone().map(|mut value| {
            value["merge_base_commit"]["sha"] = json!(format!("merge-base-of-{head}"));
            value
        })
    }
}

#[tokio::test]
async fn loader_fetches_each_head_against_the_pinned_base() {
    let fetcher = Fetcher {
        metadata: Ok(metadata()),
        comparison: Ok(diff("base", "@@ -1 +1 @@\n-old\n+new")),
        requests: Mutex::new(vec![]),
    };
    let result = source::load_using(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    assert_eq!(result.before.merge_base, "merge-base-of-approved");
    assert_eq!(result.after.merge_base, "merge-base-of-repaired");
    assert_eq!(
        *fetcher.requests.lock().unwrap(),
        vec![
            ("acme/widget".into(), "pinned-main".into(), "approved".into()),
            ("acme/widget".into(), "pinned-main".into(), "repaired".into()),
        ]
    );
}

#[tokio::test]
async fn loader_routes_metadata_and_compare_failures_without_model_calls() {
    let malformed = boss_github::pr_files::parse_pr_comparison_metadata(&json!({"number": 8})).unwrap_err();
    for (error, transient) in [
        (source::classify_fetch_error(&format!("{malformed:#}")), false),
        (
            source::classify_fetch_error("failed to parse gh JSON: expected value"),
            false,
        ),
        (source::classify_fetch_error("gh: Not Found (HTTP 404)"), false),
        (source::classify_fetch_error("operation timed out"), true),
    ] {
        for fail_metadata in [true, false] {
            let fetcher = Fetcher {
                metadata: if fail_metadata {
                    Err(error.clone())
                } else {
                    Ok(metadata())
                },
                comparison: Err(error.clone()),
                requests: Mutex::new(vec![]),
            };
            let model = reviewer("equivalent", "must not be called", &["src/feature.rs"]);
            let result = match source::load_using(&fetcher, "url", "approved", "repaired").await {
                Ok(comparison) => assess_comparison(&comparison, &model).await,
                Err(err) => from_source_error(err),
            };
            if transient {
                assert!(matches!(result, Err(TransientFailure(_))));
            } else {
                assert!(matches!(result, Ok(Decision::NeedsReview(_))));
            }
            assert!(model.prompts.lock().unwrap().is_empty());
            assert_eq!(fetcher.requests.lock().unwrap().len(), usize::from(!fail_metadata));
        }
    }
}

#[test]
fn normalization_preserves_content_carriage_returns() {
    assert_ne!(
        source::parse_diff(&diff("base", "@@ -0,0 +1 @@\n+foo\n"), "head")
            .unwrap()
            .files[0]
            .patch,
        source::parse_diff(&diff("base", "@@ -0,0 +1 @@\n+foo\r\n"), "head")
            .unwrap()
            .files[0]
            .patch,
    );
}

#[tokio::test]
async fn patchless_renames_with_matching_blob_identity_are_equivalent() {
    let mut before = diff("base", "");
    before["files"][0]["status"] = json!("renamed");
    before["files"][0]["previous_filename"] = json!("old/feature.rs");
    before["files"][0]["patch"] = serde_json::Value::Null;
    before["files"][0]["sha"] = json!("approved-blob");
    let unified = "\
diff --git a/old/feature.rs b/src/feature.rs
similarity index 100%
rename from old/feature.rs
rename to src/feature.rs
";
    let comparison = RangeDiff::new(
        source::parse_diff_with_unified(&before, "approved", unified).unwrap(),
        source::parse_diff_with_unified(&before, "repaired", unified).unwrap(),
    );
    let model = reviewer("needs_review", "must not be called", &["src/feature.rs"]);
    assert!(matches!(
        assess_comparison(&comparison, &model).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
    // Without unified-diff evidence, finalizing a patchless rename fails closed.
    assert!(matches!(
        source::parse_diff(&before, "repaired"),
        Err(SourceError::Incomplete(detail)) if detail.contains("missing unified diff evidence")
    ));
}

#[tokio::test]
async fn a_patchless_rename_still_requires_a_blob_sha() {
    let mut after = diff("base", "");
    after["files"][0]["status"] = json!("renamed");
    after["files"][0]["previous_filename"] = json!("old/feature.rs");
    after["files"][0]["patch"] = serde_json::Value::Null;
    after["files"][0]["sha"] = serde_json::Value::Null;
    assert!(matches!(
        source::parse_diff(&after, "repaired"),
        Err(SourceError::Incomplete(_))
    ));
}

#[tokio::test]
async fn needs_review_uses_all_authored_changes_despite_model_file_selection() {
    let before = files_diff(
        "base",
        &[
            ("src/first.rs", "@@ -1 +1 @@\n-old\n+approved"),
            ("src/second.rs", "@@ -1 +1 @@\n-old\n+approved"),
            ("src/unchanged.rs", "@@ -1 +1 @@\n-old\n+same"),
            ("Cargo.lock", "@@ -1 +1 @@\n-old\n+lock"),
        ],
    );
    let mut after = before.clone();
    for file in after["files"].as_array_mut().unwrap().iter_mut().take(2) {
        file["patch"] = json!("@@ -1 +1 @@\n-old\n+changed");
    }
    let comparison = RangeDiff::new(
        source::parse_diff(&before, "approved").unwrap(),
        source::parse_diff(&after, "repaired").unwrap(),
    );
    for selection in ["src/unchanged.rs", "Cargo.lock", "src/first.rs"] {
        let model = reviewer_with_differences(
            "needs_review",
            "Behavior changed",
            vec![Difference {
                file: selection.into(),
                kind: DifferenceKind::BehaviorChange,
                detail: "Changed approved behavior.".into(),
            }],
            "Authored files differ from the approved patch.",
            &[selection],
        );
        let expected_files: Vec<&str> = ["src/first.rs", "src/second.rs"]
            .into_iter()
            .filter(|path| *path != selection)
            .collect();
        let expected_detail = if expected_files.is_empty() {
            String::new()
        } else {
            format!(
                "Files:\n{}",
                expected_files
                    .iter()
                    .map(|path| format!("- `{path}`"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        assert_eq!(
            assess_comparison(&comparison, &model).await.unwrap(),
            Decision::StructuredNeedsReview(MergeRepairReview {
                summary: "Behavior changed".into(),
                primary_concern: Some("Authored files differ from the approved patch.".into()),
                items: vec![MergeRepairReviewItem {
                    file: selection.into(),
                    description: "Changed approved behavior.".into()
                }],
                detail: expected_detail,
            })
        );
    }
}

#[test]
fn missing_main_ends_rebased_changes_inside_the_original_scope() {
    let mut comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff("base-new", &[("src/feature.rs", "@@ -12 +12 @@\n-a\n+c")]),
            "repaired",
        )
        .unwrap(),
    );
    let Decision::NeedsOwnerJudgement(escalation) = ending::missing_main(&comparison, true, true).unwrap() else {
        panic!("missing main must prevent automatic approval");
    };
    let note = escalation.ending.unwrap();
    assert_eq!(note.reason, boss_protocol::MergeRequestEndReason::MissingMainSnapshot);
    assert_eq!(note.files, vec!["src/feature.rs"]);
    assert!(
        note.comparison.unwrap().files[0]
            .repaired_patch
            .contains("@@ -12 +12 @@")
    );
    comparison.current_main = Some(
        source::parse_diff(
            &files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+upstream")]),
            "base-new",
        )
        .unwrap(),
    );
    assert!(ending::missing_main(&comparison, true, true).is_none());
    let note = ending::explanation(
        boss_protocol::MergeRequestEndReason::OutsideScope,
        vec![],
        &comparison,
        String::new(),
    );
    assert!(!note.comparison.unwrap().files[0].repaired_patch.contains("upstream"));
}

struct ReadyTestFetcher {
    before_diff: Value,
    after_diff: Value,
    main_diff: Result<Value, SourceError>,
    main_calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl SourceFetcher for ReadyTestFetcher {
    async fn metadata(&self, _pr_url: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        let changed_files = self.after_diff["files"].as_array().map_or(0, Vec::len) as u64;
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(1)
            .title("Repair review")
            .base_repository("acme/widget")
            .head_repository("acme/widget")
            .head_ref_name("feature")
            .base_sha("base-new")
            .head_sha("repaired")
            .changed_files(changed_files)
            .build())
    }

    async fn compare(&self, _repository: &str, base: &str, head: &str) -> Result<Value, SourceError> {
        if head == "repaired" {
            Ok(self.after_diff.clone())
        } else if base == "base-new" {
            Ok(self.before_diff.clone())
        } else {
            self.main_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.main_diff.clone()
        }
    }
}

#[tokio::test]
async fn snapshot_recovery_off_failed_main_fetch_ends_as_missing_main_without_model_call() {
    let fetcher = ReadyTestFetcher {
        before_diff: files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
        after_diff: files_diff("base-new", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+c")]),
        main_diff: Err(SourceError::Fetch("503 Service Unavailable".into())),
        main_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let model = reviewer("equivalent", "Preserves approved behavior.", &["src/feature.rs"]);
    let review = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false)
        .with_main_snapshot_recovery_enabled(|| false);
    let decision = review
        .assess_for_ready_with_reviewer(
            &fetcher,
            &model,
            "https://github.com/acme/widget/pull/1",
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    let Decision::NeedsOwnerJudgement(escalation) = decision else {
        panic!("failed main fetch under Ready policy must end as MissingMainSnapshot, got {decision:?}");
    };
    assert_eq!(
        escalation.ending.unwrap().reason,
        boss_protocol::MergeRequestEndReason::MissingMainSnapshot
    );
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn outside_scope_repair_that_reverses_owner_decision_ends_as_reversed_owner_decision() {
    // Repair touches an out-of-scope test file (would normally be OutsideScope
    // and eligible for the broken-main exception) AND reverses a recorded owner
    // decision in an in-scope file. The real assess_for_ready_with_reviewer
    // ordering must return ReversedOwnerDecision unconditionally.
    let fetcher = ReadyTestFetcher {
        before_diff: files_diff("base", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
        after_diff: files_diff(
            "base",
            &[
                ("src/feature.rs", "@@ -1 +1 @@\n-a\n+c"),
                ("src/other_test.rs", "@@ -1 +1 @@\n-x\n+y"),
            ],
        ),
        main_diff: Ok(files_diff("base", &[])),
        main_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let model = reviewer_with_differences(
        "needs_review",
        "The fix reverted the owner decision while fixing an unrelated test.",
        vec![difference(
            DifferenceKind::ReversedOwnerDecision,
            "Reverted exponential backoff chosen by owner",
        )],
        "Reverses the recorded owner decision to keep exponential backoff.",
        &["src/feature.rs"],
    );
    let review = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false)
        .with_main_snapshot_recovery_enabled(|| false);
    let ctx = RepairReviewContext {
        owner_decisions: vec!["Question: Keep exponential backoff? -> Owner answered: Yes".into()],
    };
    let decision = review
        .assess_for_ready_with_reviewer(
            &fetcher,
            &model,
            "https://github.com/acme/widget/pull/1",
            "approved",
            "repaired",
            &ctx,
        )
        .await
        .unwrap();
    let Decision::NeedsOwnerJudgement(escalation) = decision else {
        panic!("expected ReversedOwnerDecision escalation, got {decision:?}");
    };
    assert_eq!(
        escalation.ending.unwrap().reason,
        boss_protocol::MergeRequestEndReason::ReversedOwnerDecision
    );
}

#[tokio::test]
async fn assess_for_ready_with_main_aware_disabled_uses_two_patch_review() {
    let fetcher = ReadyTestFetcher {
        before_diff: files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
        after_diff: files_diff("base-new", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+c")]),
        main_diff: Err(SourceError::Fetch("should not be called".into())),
        main_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let model = reviewer("equivalent", "Preserves approved behavior.", &["src/feature.rs"]);
    let review = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false)
        .with_main_aware_enabled(|| false);
    let decision = review
        .assess_for_ready_with_reviewer(
            &fetcher,
            &model,
            "https://github.com/acme/widget/pull/1",
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert_eq!(fetcher.main_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(model.prompts.lock().unwrap().len(), 1);

    // Extra out-of-scope file with main_aware disabled must classify as OutsideScope, not MissingMainSnapshot.
    let comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff(
                "base-new",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-a\n+c"),
                    ("src/extra.rs", "@@ -1 +1 @@\n-x\n+y"),
                ],
            ),
            "repaired",
        )
        .unwrap(),
    );
    assert!(ending::missing_main(&comparison, true, false).is_none());
    let escalated = maybe_escalate_out_of_scope(Decision::NeedsReview("changed".into()), &comparison, false);
    let Decision::NeedsOwnerJudgement(escalation) = escalated else {
        panic!("expected OutsideScope escalation, got {escalated:?}");
    };
    assert_eq!(
        escalation.ending.unwrap().reason,
        boss_protocol::MergeRequestEndReason::OutsideScope
    );
}

#[tokio::test]
async fn unrelated_hunk_in_main_touched_file_ends_request_as_outside_scope() {
    let mut comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff(
                "base-new",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-a\n+b"),
                    ("src/caller.rs", "@@ -50 +50 @@\n-old_unrelated()\n+new_unrelated()"),
                ],
            ),
            "repaired",
        )
        .unwrap(),
    );
    comparison.current_main = Some(
        source::parse_diff(
            &files_diff("base-old", &[("src/caller.rs", "@@ -1 +1 @@\n-x\n+call_old()")]),
            "base-new",
        )
        .unwrap(),
    );
    let Decision::NeedsOwnerJudgement(escalation) = ending::outside_scope(&comparison).unwrap() else {
        panic!("unrelated hunk in main-touched file must end request as OutsideScope");
    };
    let note = escalation.ending.unwrap();
    assert_eq!(note.reason, boss_protocol::MergeRequestEndReason::OutsideScope);
    assert_eq!(note.files, vec!["src/caller.rs"]);
}

#[tokio::test]
async fn model_flagged_behavior_change_in_main_touched_file_escalates_outside_scope() {
    let mut comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff(
                "base-new",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-a\n+b"),
                    ("src/caller.rs", "@@ -1 +1 @@\n-call_old()\n+call_with_side_effect()"),
                ],
            ),
            "repaired",
        )
        .unwrap(),
    );
    comparison.current_main = Some(
        source::parse_diff(
            &files_diff("base-old", &[("src/caller.rs", "@@ -1 +1 @@\n-x\n+call_old()")]),
            "base-new",
        )
        .unwrap(),
    );
    // Hunks overlap, so deterministic check allows it through to semantic review.
    assert!(ending::outside_scope(&comparison).is_none());
    let model = reviewer_with_differences(
        "needs_review",
        "The fix added an unrelated side effect in caller.",
        vec![Difference {
            file: "src/caller.rs".into(),
            kind: DifferenceKind::BehaviorChange,
            detail: "Added unrelated side effect beyond signature reconciliation.".into(),
        }],
        "Unrelated behavior change in main-touched file.",
        &["src/caller.rs"],
    );
    let decision = assess_comparison_with_context(&comparison, &model, &RepairReviewContext::default(), true)
        .await
        .unwrap();
    let Decision::NeedsOwnerJudgement(escalation) = decision else {
        panic!("expected OutsideScope escalation for behavior change in main-touched file, got {decision:?}");
    };
    let note = escalation.ending.unwrap();
    assert_eq!(note.reason, boss_protocol::MergeRequestEndReason::OutsideScope);
    assert_eq!(note.files, vec!["src/caller.rs"]);
}

#[tokio::test]
async fn rebased_file_touched_by_main_reconciliation_can_pass_as_equivalent() {
    let mut comparison = RangeDiff::new(
        source::parse_diff(
            &files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
            "approved",
        )
        .unwrap(),
        source::parse_diff(
            &files_diff(
                "base-new",
                &[
                    ("src/feature.rs", "@@ -1 +1 @@\n-a\n+b"),
                    ("src/caller.rs", "@@ -1 +1 @@\n-call_old()\n+call_new()"),
                ],
            ),
            "repaired",
        )
        .unwrap(),
    );
    comparison.current_main = Some(
        source::parse_diff(
            &files_diff("base-old", &[("src/caller.rs", "@@ -1 +1 @@\n-x\n+call_old()")]),
            "base-new",
        )
        .unwrap(),
    );
    assert!(ending::outside_scope(&comparison).is_none());
    let model = reviewer(
        "equivalent",
        "Updated main's new call site to match the approved signature.",
        &["src/caller.rs"],
    );
    let decision = assess_comparison_with_context(&comparison, &model, &RepairReviewContext::default(), true)
        .await
        .unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
}

#[tokio::test]
async fn assess_for_ready_with_orders_missing_main_outside_scope_and_model() {
    let review = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false);
    let before = files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]);
    let after_extra = files_diff(
        "base-new",
        &[
            ("src/feature.rs", "@@ -1 +1 @@\n-a\n+c"),
            ("src/extra.rs", "@@ -1 +1 @@\n-x\n+y"),
        ],
    );
    // 1. Missing main runs before outside-scope and model review.
    let missing_main_fetcher = ReadyTestFetcher {
        before_diff: before.clone(),
        after_diff: after_extra.clone(),
        main_diff: Err(SourceError::Incomplete("missing main".into())),
        main_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let model = reviewer("equivalent", "ok", &["src/feature.rs"]);
    let decision = review
        .assess_for_ready_with_reviewer(
            &missing_main_fetcher,
            &model,
            "https://github.com/acme/widget/pull/1",
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(matches!(decision, Decision::AwaitingMainSnapshot(detail) if detail.contains("missing main")));
    assert!(model.prompts.lock().unwrap().is_empty());

    // 2. With main present, outside-scope runs before model review.
    let outside_scope_fetcher = ReadyTestFetcher {
        before_diff: before.clone(),
        after_diff: after_extra,
        main_diff: Ok(files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+m")])),
        main_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let decision = review
        .assess_for_ready_with_reviewer(
            &outside_scope_fetcher,
            &model,
            "https://github.com/acme/widget/pull/1",
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    let Decision::NeedsOwnerJudgement(escalation) = decision else {
        panic!("expected OutsideScope, got {decision:?}");
    };
    assert_eq!(
        escalation.ending.unwrap().reason,
        boss_protocol::MergeRequestEndReason::OutsideScope
    );
    assert!(model.prompts.lock().unwrap().is_empty());

    // 3. With main present and in-scope edits, model review runs.
    let in_scope_fetcher = ReadyTestFetcher {
        before_diff: before,
        after_diff: files_diff("base-new", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+c")]),
        main_diff: Ok(files_diff("base-old", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+m")])),
        main_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let decision = review
        .assess_for_ready_with_reviewer(
            &in_scope_fetcher,
            &model,
            "https://github.com/acme/widget/pull/1",
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert_eq!(model.prompts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn ready_preserves_approved_edit_when_main_renames_and_edits_another_region() {
    let approved_patch = "@@ -1 +1 @@\n-a\n+b";
    let mut main = files_diff(
        "base-old",
        &[("src/moved.rs", "@@ -50 +50 @@\n-old_main()\n+new_main()")],
    );
    main["files"][0]["status"] = json!("renamed");
    main["files"][0]["previous_filename"] = json!("src/feature.rs");
    let fetcher = ReadyTestFetcher {
        before_diff: files_diff("base-old", &[("src/feature.rs", approved_patch)]),
        after_diff: files_diff("base-new", &[("src/moved.rs", approved_patch)]),
        main_diff: Ok(main),
        main_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let model = reviewer("equivalent", "Preserves approved behavior.", &["src/moved.rs"]);
    let decision = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false)
        .assess_for_ready_with_reviewer(
            &fetcher,
            &model,
            "https://github.com/acme/widget/pull/1",
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert_eq!(fetcher.main_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[path = "main_snapshot_tests.rs"]
mod main_snapshot_tests;

#[tokio::test]
async fn remediation_loader_ignores_patchless_generated_lockfiles_only() {
    let mut lock_metadata = metadata();
    lock_metadata.changed_files = 2;
    let fetcher = Fetcher {
        metadata: Ok(lock_metadata),
        comparison: Ok(json!({"merge_base_commit":{"sha":"base"},"files":[
            {"filename":"Cargo.lock","status":"modified","sha":"lock-blob","additions":10000,"deletions":9999},
            {"filename":"MODULE.bazel.lock","status":"modified","sha":"module-blob","additions":10000,"deletions":9999}
        ]})),
        requests: Mutex::new(vec![]),
    };
    let diff = remediation_diff::load_remediation_diff_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    assert!(diff.is_empty());
    let source_fetcher = Fetcher {
        metadata: Ok(metadata()),
        comparison: Ok(json!({"merge_base_commit":{"sha":"base"},"files":[
            {"filename":"src/lib.rs","status":"modified","sha":"source-blob","additions":10000,"deletions":9999}
        ]})),
        ..fetcher
    };
    assert!(
        remediation_diff::load_remediation_diff_with(&source_fetcher, "url", "approved", "repaired")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn remediation_loader_fetches_current_main_for_move_only_shifted_base() {
    struct MoveFetcher {
        requests: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl source::SourceFetcher for MoveFetcher {
        async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
            Ok(metadata())
        }

        async fn compare(&self, _: &str, base: &str, head: &str) -> Result<serde_json::Value, SourceError> {
            self.requests.lock().unwrap().push((base.into(), head.into()));
            let value = match head {
                "approved" => diff(
                    "base_old",
                    "@@ -10,5 +10,6 @@\n if cond {\n+    guard();\n     a();\n } else {\n     b();\n }",
                ),
                "repaired" => diff(
                    "pinned-main",
                    "@@ -30,5 +30,6 @@\n if cond {\n     a();\n } else {\n+    guard();\n     b();\n }",
                ),
                "pinned-main" => {
                    let main_patch = format!(
                        "@@ -1,2 +1,22 @@\n top\n{}\n bottom",
                        (1..=20)
                            .map(|i| format!("+main_line_{i}();"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                    diff("base_old", &main_patch)
                }
                other => panic!("unexpected head {other}"),
            };
            Ok(value)
        }
    }

    let fetcher = MoveFetcher {
        requests: Mutex::new(vec![]),
    };
    let result = remediation_diff::load_remediation_diff_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    assert!(
        fetcher
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(b, h)| b == "base_old" && h == "pinned-main"),
        "load_remediation_diff_with must fetch current_main whenever merge bases differ"
    );
    assert_eq!(result.changed_files, vec!["src/feature.rs".to_owned()]);
    assert!(
        result.files.iter().any(|f| f.path == "src/feature.rs" && !f.whole_file),
        "with current_main loaded, move-only shifted-base diff must have precise spans: {result:?}"
    );
    assert!(result.contains_finding("src/feature.rs", Some("L34")));
    assert!(result.contains_finding("src/feature.rs", Some("L31")));
    assert!(!result.contains_finding("src/feature.rs", Some("L80")));
}

#[tokio::test]
async fn remediation_loader_pins_main_to_the_repaired_merge_base_after_main_advances() {
    struct MoveFetcher {
        requests: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl source::SourceFetcher for MoveFetcher {
        async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
            // main has moved on since the repair was made.
            let mut advanced = metadata();
            advanced.base_sha = "newer-main-tip".into();
            Ok(advanced)
        }

        async fn compare(&self, _: &str, base: &str, head: &str) -> Result<serde_json::Value, SourceError> {
            self.requests.lock().unwrap().push((base.into(), head.into()));
            let value = match head {
                "approved" => diff(
                    "base_old",
                    "@@ -10,5 +10,6 @@\n if cond {\n+    guard();\n     a();\n } else {\n     b();\n }",
                ),
                "repaired" => diff(
                    "pinned-main",
                    "@@ -30,5 +30,6 @@\n if cond {\n     a();\n } else {\n+    guard();\n     b();\n }",
                ),
                "pinned-main" => {
                    let main_patch = format!(
                        "@@ -1,2 +1,22 @@\n top\n{}\n bottom",
                        (1..=20)
                            .map(|i| format!("+main_line_{i}();"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                    diff("base_old", &main_patch)
                }
                other => panic!("unexpected head {other}"),
            };
            Ok(value)
        }
    }

    let fetcher = MoveFetcher {
        requests: Mutex::new(vec![]),
    };
    let result = remediation_diff::load_remediation_diff_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    assert!(
        fetcher
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(b, h)| b == "base_old" && h == "pinned-main"),
        "load_remediation_diff_with must fetch current_main whenever merge bases differ"
    );
    assert_eq!(result.changed_files, vec!["src/feature.rs".to_owned()]);
    assert!(
        result.files.iter().any(|f| f.path == "src/feature.rs" && !f.whole_file),
        "with current_main loaded, move-only shifted-base diff must have precise spans: {result:?}"
    );
    assert!(result.contains_finding("src/feature.rs", Some("L34")));
    assert!(result.contains_finding("src/feature.rs", Some("L31")));
    assert!(!result.contains_finding("src/feature.rs", Some("L80")));
}

#[tokio::test]
async fn outside_scope_without_valid_owner_verdict_is_ineligible_for_exception() {
    // Both transient transport failures and exhausted malformed replies must
    // preserve the scope ending without granting exception eligibility.
    let fetcher = ReadyTestFetcher {
        before_diff: files_diff("base", &[("src/feature.rs", "@@ -1 +1 @@\n-a\n+b")]),
        after_diff: files_diff(
            "base",
            &[
                ("src/feature.rs", "@@ -1 +1 @@\n-a\n+c"),
                ("src/other_test.rs", "@@ -1 +1 @@\n-x\n+y"),
            ],
        ),
        main_diff: Ok(files_diff("base", &[])),
        main_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    for outcome in [
        StructuredCallOutcome::Transport("reviewer unavailable".into()),
        StructuredCallOutcome::InvalidOutput("malformed verdict".into()),
    ] {
        let model = Reviewer {
            outcome,
            prompts: Mutex::new(Vec::new()),
        };
        let review = LiveRepairReview::new()
            .with_workspace_snapshots_enabled(|| false)
            .with_lockfile_verification_enabled(|| false)
            .with_main_snapshot_recovery_enabled(|| false);
        let ctx = RepairReviewContext {
            owner_decisions: vec!["Question: Keep exponential backoff? -> Owner answered: Yes".into()],
        };
        let decision = review
            .assess_for_ready_with_reviewer(
                &fetcher,
                &model,
                "https://github.com/acme/widget/pull/1",
                "approved",
                "repaired",
                &ctx,
            )
            .await
            .unwrap();
        let Decision::NeedsOwnerJudgement(escalation) = decision else {
            panic!("expected OutsideScope escalation, got {decision:?}");
        };
        assert!(!escalation.broken_main_exception_eligible);
        assert_eq!(
            escalation.ending.unwrap().reason,
            boss_protocol::MergeRequestEndReason::OutsideScope
        );
    }
}
