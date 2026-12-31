//! Post-merge experiment integration: family arms, retained evidence and mixed verdicts.
use super::*;
use boss_feature_flags::{POST_MERGE_FOLLOWUP_BAR_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG};

fn target_in_arm(db: &WorkDb, product: &str, treated: bool) -> String {
    for index in 0..200 {
        let task = create_test_chore_manual(db, product.to_owned(), format!("post-merge-bar-{index}"));
        if (crate::work::experiment_bucket(&task.id, POST_MERGE_FOLLOWUP_BAR_EXPERIMENT) < 50) == treated {
            bind_merged_pr(db, &task.id);
            return task.id;
        }
    }
    panic!("could not find requested arm");
}

#[test]
fn post_merge_bar_filters_followups_but_retains_all_verdict_findings() {
    for (mode, treated, severity, category, scoped, mixed, expected_work) in [
        ("on", true, "low", "regression", false, false, false),
        ("on", true, "medium", "duplication", false, false, false),
        ("on", true, "low", "deferred_scope", false, false, false),
        ("on", true, "low", "agent_isms", false, false, false),
        ("on", true, "high", "correctness", false, false, true),
        ("on", true, "critical", "correctness", false, false, true),
        ("on", true, "low", "regression", false, true, true),
        ("on", true, "medium", "regression", true, false, false),
        ("on", true, "medium", "regression", true, true, true),
        ("on", false, "low", "regression", false, false, true),
        ("off", true, "low", "regression", false, false, true),
        ("stopped", true, "low", "regression", false, false, true),
        ("held", true, "low", "regression", false, false, true),
        ("all", false, "low", "regression", false, false, false),
    ] {
        let (dir, db) = open_db();
        let product = create_test_product(&db);
        let root = target_in_arm(&db, &product.id, treated);
        // A local holder keeps lane-exclusion coverage independent of retired experiments.
        let bar = boss_feature_flags::flags::post_merge_followup_bar_v2::EXPERIMENT;
        let holder = "post_merge_lane_fixture";
        let mut registry = boss_feature_flags::REGISTRY.clone();
        registry.extend([
            boss_feature_flags::FeatureFlagSpec {
                name: holder,
                ..boss_feature_flags::flags::post_merge_followup_bar_v2::SPEC
            },
            boss_feature_flags::FeatureFlagSpec {
                name: "post_merge_lane_fixture_ab_split",
                ..boss_feature_flags::flags::post_merge_followup_bar_v2::COMPANIONS[0].1
            },
        ]);
        let flags = Arc::new(FeatureFlagsStore::with_registries(
            dir.path().join("flags.toml"),
            registry,
            vec![boss_feature_flags::ExperimentSpec { key: holder, ..bar }, bar],
        ));
        flags.load().unwrap();
        if mode != "off" {
            flags.set(POST_MERGE_FOLLOWUP_BAR_EXPERIMENT, true).unwrap();
        }
        if mode == "stopped" {
            flags.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        }
        if mode == "held" {
            flags.set(holder, true).unwrap();
        }
        if mode == "all" {
            flags.set("post_merge_followup_bar_v2_ab_split", false).unwrap();
        }
        let reviewer = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(root.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Completed)
                    .build(),
            )
            .unwrap();
        let (batch, _) = db
            .create_review_batch(
                post_merge_batch_input(root.clone(), "merged"),
                &[member(
                    ReviewBatchMemberRole::PostMergeReviewer,
                    Some(reviewer.id.clone()),
                    ReviewBatchMemberStatus::Pending,
                )],
            )
            .unwrap();
        let mut payload: serde_json::Value =
            serde_json::from_str(&post_merge_findings_verdict_payload(&batch.id, "merged")).unwrap();
        let finding = &mut payload["verdict"]["findings"][0];
        finding["severity"] = severity.into();
        finding["category"] = category.into();
        finding["title"] = "First finding".into();
        if scoped {
            finding["scope_expanding"] = true.into();
            finding["scope_reason"] = "A".into();
        }
        if mixed {
            let mut high = finding.clone();
            high["id"] = "C2".into();
            high["severity"] = "high".into();
            high["title"] = "High finding".into();
            high["scope_expanding"] = false.into();
            high.as_object_mut().unwrap().remove("scope_reason");
            payload["verdict"]["findings"].as_array_mut().unwrap().push(high);
        }
        // The engine gate, not the reviewer boolean, decides remediation.
        payload["verdict"]["revision_warranted"] = false.into();
        let submitted = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &reviewer.id,
                work_item_id: &root,
                kind: ProposalKind::ReviewVerdict,
                payload_json: &payload.to_string(),
                idempotency_key: "post-merge-bar",
            })
            .unwrap()
            .unwrap();
        let experiments = ReviewVerdictExperiments::new(flags).with_comment_poster(Arc::new(|_, _| {
            panic!("post-merge bar must not post the pre-merge below-bar comment");
        }));
        let checker = FakePrStateChecker::always(PrOpenState::Merged);
        let apply = || {
            crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
                &db,
                &submitted.proposal.id,
                &checker,
                &|_| vec![],
                &experiments,
            )
            .unwrap()
        };
        let result = apply();
        assert_eq!(
            result.remediation_id.is_some(),
            expected_work,
            "{mode} {treated} {severity} {category} scoped={scoped} mixed={mixed}"
        );
        assert_eq!(proposal_state(&db, &submitted.proposal.id), ProposalState::Applied);
        let verdict = db.latest_review_verdict(&root).unwrap().unwrap();
        assert_eq!(verdict.findings_count, if mixed { 2 } else { 1 });
        assert_eq!(verdict.revision_warranted, expected_work);
        assert_eq!(
            db.review_scope_stats(&Default::default())
                .unwrap()
                .totals
                .decisions_raised,
            0
        );
        if mixed {
            let task = read_task(&db, result.remediation_id.as_deref().unwrap());
            assert!(task.description.contains("High finding"));
            assert!(!task.description.contains("First finding"));
        }
        let stored = db.worker_proposal(&submitted.proposal.id).unwrap().unwrap();
        let stored: serde_json::Value = serde_json::from_str(&stored.payload_json).unwrap();
        assert_eq!(stored["verdict"]["findings"], payload["verdict"]["findings"]);
        assert!(apply().remediation_id.is_none(), "reapplying cannot mint more work");
    }
}

#[test]
fn post_merge_flag_does_not_raise_the_pre_merge_gate() {
    let (dir, db) = open_db();
    let product = create_test_product(&db);
    let root = review_target(&db, &product.id);
    // Medium is enough for the permanent pre-merge bar and below the post-merge
    // follow-up bar, so a leaked post-merge bar would drop this finding.
    let (_, proposal_id) = stage_finding_verdict(&db, &root, "head-sha", "medium", "regression");
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    flags.load().unwrap();
    flags.set(POST_MERGE_FOLLOWUP_BAR_EXPERIMENT, true).unwrap();
    flags.set("post_merge_followup_bar_v2_ab_split", false).unwrap();
    let result = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &proposal_id,
        &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha"),
        &|_| vec![],
        &ReviewVerdictExperiments::new(flags),
    )
    .unwrap();
    assert!(result.remediation_id.is_some());
}
