//! Tests for post-merge review reviewer effort and diff fetch plan.

#[test]
fn post_merge_effort_changes_only_the_post_merge_reviewer() {
    use boss_protocol::{EffortLevel, ReviewBatchMemberRole};
    let registry = crate::driver::DriverRegistry::default();
    for role in [
        ReviewBatchMemberRole::PostMergeReviewer,
        ReviewBatchMemberRole::ClaudeReviewer,
        ReviewBatchMemberRole::Supervisor,
    ] {
        let member = boss_protocol::ReviewBatchMember::builder()
            .id("member")
            .batch_id("batch")
            .attempt(1)
            .created_at("1")
            .provider_effort("large")
            .requested_driver("claude")
            .resolved_model("opus")
            .role(role)
            .status(boss_protocol::ReviewBatchMemberStatus::Pending)
            .updated_at("1")
            .execution_id("execution")
            .build();
        let config = super::resolve_batch_reviewer_spawn(&registry, &member, None, false, None).unwrap();
        let post_merge = role == ReviewBatchMemberRole::PostMergeReviewer;
        assert_eq!(
            config.effort_level,
            Some(if post_merge {
                EffortLevel::Medium
            } else {
                EffortLevel::Large
            })
        );
        assert_eq!(config.effort_value, Some(if post_merge { "high" } else { "xhigh" }));
        assert_eq!(
            config.model,
            if role == ReviewBatchMemberRole::Supervisor {
                "sonnet"
            } else {
                "opus"
            }
        );
    }
}

#[test]
fn review_diff_fetch_plan_enables_lockfile_filter_and_embed_only_for_post_merge() {
    use boss_protocol::ReviewBatchMemberRole;
    let pr_url = "https://github.com/org/repo/pull/99";
    for role in [
        None,
        Some(ReviewBatchMemberRole::ClaudeReviewer),
        Some(ReviewBatchMemberRole::CodexReviewer),
        Some(ReviewBatchMemberRole::Supervisor),
        Some(ReviewBatchMemberRole::PostMergeReviewer),
    ] {
        let plan = super::review_diff_fetch_plan(pr_url, role);
        let expected_post_merge = role == Some(ReviewBatchMemberRole::PostMergeReviewer);
        assert_eq!(plan.gh_args, vec!["pr", "diff", pr_url], "role={role:?}");
        assert_eq!(plan.exclude_lockfiles, expected_post_merge, "role={role:?}");
        assert_eq!(plan.embed_in_post_merge_prompt, expected_post_merge, "role={role:?}");
    }
}

#[test]
fn post_merge_diff_embedding_covers_rebase_squash_and_merge_commit_pr_diffs() {
    use boss_protocol::{ReviewBatchMemberRole, ReviewBatchPhase};
    let pr_url = "https://github.com/org/repo/pull/101";
    let destination = crate::pr_review::ReviewerReportDestination::builder()
        .batch_id("rvb_pm")
        .pr_url(pr_url)
        .target_sha("merge-sha-final")
        .phase(ReviewBatchPhase::PostMerge)
        .body_path("/tmp/boss-worker-output/exec_pm.verdict.json")
        .build();
    let brief = crate::pr_review::ReviewBriefPacket::builder()
        .task_name("Ship feature")
        .work_item_brief("Implement feature across modules.")
        .build();
    let lock = "diff --git a/Cargo.lock b/Cargo.lock\n-old\n+new\n";

    let plan = super::review_diff_fetch_plan(pr_url, Some(ReviewBatchMemberRole::PostMergeReviewer));
    assert_eq!(plan.gh_args, vec!["pr", "diff", pr_url]);
    assert!(plan.exclude_lockfiles);
    assert!(plan.embed_in_post_merge_prompt);

    // Two-commit rebase merge touching different files: `gh pr diff`
    // returns both commits' files, unlike `repos/{repo}/commits/{sha}`
    // which would only return commit 2.
    let commit_1_diff = "diff --git a/src/first.rs b/src/first.rs\n+pub fn first() {}\n";
    let commit_2_diff = "diff --git a/src/second.rs b/src/second.rs\n+pub fn second() {}\n";
    let two_commit_rebase_diff = format!("{commit_1_diff}{commit_2_diff}{lock}");

    // Under the cap: both files are embedded and the lockfile is stripped.
    let embedded_rebase = crate::pr_review::bounded_review_diff(&two_commit_rebase_diff, 4, plan.exclude_lockfiles)
        .expect("combined two-commit rebase diff without lockfile fits cap of 4 lines");
    assert!(embedded_rebase.contains("src/first.rs"));
    assert!(embedded_rebase.contains("src/second.rs"));
    assert!(!embedded_rebase.contains("Cargo.lock"));
    let prompt = crate::pr_review::render_post_merge_reviewer_initial_prompt(
        &brief,
        &destination,
        crate::pr_review::ReviewScope::Code,
        "org/repo",
        plan.embed_in_post_merge_prompt.then_some(embedded_rebase.as_str()),
    );
    assert!(prompt.contains("## Embedded diff"));
    assert!(prompt.contains("src/first.rs"));
    assert!(prompt.contains("src/second.rs"));

    // Over the cap (cap=2 would fit commit 2 alone, but NOT the full
    // two-commit rebase PR): must fall back to reviewer fetch instead of
    // embedding an incomplete diff.
    assert!(crate::pr_review::bounded_review_diff(&two_commit_rebase_diff, 2, plan.exclude_lockfiles).is_none());
    let fallback_prompt = crate::pr_review::render_post_merge_reviewer_initial_prompt(
        &brief,
        &destination,
        crate::pr_review::ReviewScope::Code,
        "org/repo",
        None,
    );
    assert!(fallback_prompt.contains("1. Get the PR description and diff"));
    assert!(!fallback_prompt.contains("## Embedded diff"));

    // Squash merge and merge-commit merge diffs embed completely with lockfiles excluded.
    let squash_diff = format!("diff --git a/src/squashed.rs b/src/squashed.rs\n+pub fn squashed() {{}}\n{lock}");
    let merge_commit_diff = format!(
        "diff --git a/src/left.rs b/src/left.rs\n+pub fn left() {{}}\n\
         diff --git a/src/right.rs b/src/right.rs\n+pub fn right() {{}}\n{lock}"
    );
    for (label, diff, expected_files) in [
        ("squash", squash_diff.as_str(), vec!["src/squashed.rs"]),
        (
            "merge-commit",
            merge_commit_diff.as_str(),
            vec!["src/left.rs", "src/right.rs"],
        ),
    ] {
        let embedded = crate::pr_review::bounded_review_diff(diff, 10, plan.exclude_lockfiles)
            .unwrap_or_else(|| panic!("{label} diff should embed"));
        for file in expected_files {
            assert!(embedded.contains(file), "{label}: missing {file}");
        }
        assert!(!embedded.contains("Cargo.lock"), "{label}: lockfile must be excluded");
    }
}

#[test]
fn post_merge_review_sonnet_moves_only_claude_post_merge_reviewers_to_sonnet() {
    use crate::feature_flags::{ExperimentArm, ExperimentArmSet, POST_MERGE_REVIEW_SONNET_EXPERIMENT};
    use crate::work::TreatmentApplication;
    use boss_protocol::{EffortLevel, ReviewBatchMemberRole};

    let registry = crate::driver::DriverRegistry::default();
    let make_member = |role, driver, model| {
        boss_protocol::ReviewBatchMember::builder()
            .id("member")
            .batch_id("batch")
            .attempt(1)
            .created_at("1")
            .provider_effort("large")
            .requested_driver(driver)
            .resolved_model(model)
            .role(role)
            .status(boss_protocol::ReviewBatchMemberStatus::Pending)
            .updated_at("1")
            .execution_id("execution")
            .build()
    };

    // Treated Claude post-merge reviewer resolves to Sonnet while keeping
    // medium effort (provider "high").
    let claude_pm = make_member(ReviewBatchMemberRole::PostMergeReviewer, "claude", "opus");
    let mut treated_arms = ExperimentArmSet::new();
    treated_arms.insert(POST_MERGE_REVIEW_SONNET_EXPERIMENT, ExperimentArm::Treatment);
    let mut treated_apps = super::application::initial(&treated_arms);
    let treated =
        super::resolve_batch_reviewer_spawn_with_evidence(&registry, &claude_pm, None, true, None, &mut treated_apps)
            .unwrap();
    assert_eq!(treated.driver, "claude");
    assert_eq!(treated.model, "sonnet");
    assert_eq!(treated.effort_level, Some(EffortLevel::Medium));
    assert_eq!(treated.effort_value, Some("high"));
    assert_eq!(
        treated_apps.get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
        Some(&TreatmentApplication::applied(Some("model")))
    );

    // Control and stopped arms keep Opus at medium effort.
    for (arm, expected_reason) in [(ExperimentArm::Control, "control"), (ExperimentArm::Stopped, "stopped")] {
        let mut arms = ExperimentArmSet::new();
        arms.insert(POST_MERGE_REVIEW_SONNET_EXPERIMENT, arm);
        let mut apps = super::application::initial(&arms);
        let cfg =
            super::resolve_batch_reviewer_spawn_with_evidence(&registry, &claude_pm, None, false, None, &mut apps)
                .unwrap();
        assert_eq!(cfg.model, "opus", "{arm:?}");
        assert_eq!(cfg.effort_level, Some(EffortLevel::Medium), "{arm:?}");
        assert_eq!(cfg.effort_value, Some("high"), "{arm:?}");
        assert_eq!(
            apps.get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            Some(&TreatmentApplication::not_applied(expected_reason)),
            "{arm:?}"
        );
    }

    // Non-Claude post-merge reviewer members are unaffected.
    let codex_pm = make_member(ReviewBatchMemberRole::PostMergeReviewer, "codex", "gpt-5.6-terra");
    let mut non_claude_apps = super::application::initial(&treated_arms);
    let codex_cfg =
        super::resolve_batch_reviewer_spawn_with_evidence(&registry, &codex_pm, None, true, None, &mut non_claude_apps)
            .unwrap();
    assert_eq!(codex_cfg.driver, "codex");
    assert_eq!(codex_cfg.model, "gpt-5.6-terra");
    assert_eq!(codex_cfg.effort_level, Some(EffortLevel::Medium));
    assert_eq!(
        non_claude_apps.get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("driver"))
    );

    // Pre-merge reviewers and supervisors are unaffected even when treated.
    for (role, driver, persisted, expected_model) in [
        (ReviewBatchMemberRole::ClaudeReviewer, "claude", "opus", "opus"),
        (ReviewBatchMemberRole::Supervisor, "claude", "opus", "sonnet"),
        (
            ReviewBatchMemberRole::CodexReviewer,
            "codex",
            "gpt-5.6-terra",
            "gpt-5.6-terra",
        ),
    ] {
        let member = make_member(role, driver, persisted);
        let mut apps = super::application::initial(&treated_arms);
        let treated_cfg =
            super::resolve_batch_reviewer_spawn_with_evidence(&registry, &member, None, true, None, &mut apps).unwrap();
        let control_cfg = super::resolve_batch_reviewer_spawn(&registry, &member, None, false, None).unwrap();
        assert_eq!(treated_cfg, control_cfg, "{role:?}");
        assert_eq!(treated_cfg.model, expected_model, "{role:?}");
        assert_eq!(
            apps.get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            Some(&TreatmentApplication::not_applied("review_role")),
            "{role:?}"
        );
    }
}

#[tokio::test]
async fn post_merge_review_sonnet_compose_records_arms_resolves_model_and_stops_on_retry() {
    use crate::feature_flags::{
        ExperimentArm, ExperimentArmSet, FeatureFlagsStore, POST_MERGE_REVIEW_SONNET_AB_SPLIT_FLAG,
        POST_MERGE_REVIEW_SONNET_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG, TREATMENT_BUCKET_LIMIT,
    };
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use crate::work::{
        ExecutionLaunchRecord, ReviewBatchCreateInput, ReviewBatchDispatch, TreatmentApplication, experiment_bucket,
    };
    use boss_protocol::{EffortLevel, ReviewBatchPhase, ReviewClassification, ReviewLanguageBucket, ReviewProfile};

    let (_db_dir, db) = open_db();
    let workspace = tempfile::tempdir().unwrap();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("feature-flags.toml")));
    flags.load().unwrap();

    // Turn on the split (50/50 by family root bucket).
    flags.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
    flags.set(POST_MERGE_REVIEW_SONNET_EXPERIMENT, true).unwrap();
    flags.set(POST_MERGE_REVIEW_SONNET_AB_SPLIT_FLAG, true).unwrap();

    let product = create_product(&db);
    // Find one family in treatment and one in control.
    let mut treated_root = None;
    let mut control_root = None;
    for i in 0..200 {
        let task = create_test_chore(&db, product.clone(), format!("pm sonnet family {i}"));
        let bucket = experiment_bucket(&task.id, POST_MERGE_REVIEW_SONNET_EXPERIMENT);
        if bucket < TREATMENT_BUCKET_LIMIT && treated_root.is_none() {
            treated_root = Some(task);
        } else if bucket >= TREATMENT_BUCKET_LIMIT && control_root.is_none() {
            control_root = Some(task);
        }
        if treated_root.is_some() && control_root.is_some() {
            break;
        }
    }
    let treated_task = treated_root.expect("found a treatment-bucket family");
    let control_task = control_root.expect("found a control-bucket family");

    // Seed a Codex-first launch on the treated family to prove non-Claude
    // authoring families still enrol and treat their Claude post-merge review.
    let first_exec = create_ready_chore_execution(&db, &treated_task.id);
    let first_composed = super::compose_worker_spawn(
        &db,
        "worker-1",
        &first_exec,
        &db.get_work_item(&treated_task.id).unwrap(),
        workspace.path(),
        None,
        super::WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(
        first_composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"post_merge_review_sonnet":"treatment"}"#)
    );
    assert_eq!(
        first_composed.applications.get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("review_role"))
    );
    db.record_execution_launch(&ExecutionLaunchRecord {
        execution_id: &first_exec.id,
        driver: "codex",
        model: "gpt-5.6-terra",
        effort_level: Some(EffortLevel::Medium),
        effort_value: Some("high"),
        effort_source: Some("effort_level"),
        experiment_arms: first_composed.spawn_config.experiment_arms.as_deref(),
    })
    .unwrap();

    let create_pm_exec = |root_id: &str, sha: &str, pr_number: i64| {
        let input = ReviewBatchCreateInput::builder()
            .cycle_root_id(root_id)
            .base_sha("base123")
            .classification(
                ReviewClassification::builder()
                    .changed_files(vec!["tools/boss/engine/core/src/lib.rs".to_owned()])
                    .complexity_flags(vec![])
                    .has_production_code(true)
                    .metadata_missing(vec![])
                    .production_languages(vec![ReviewLanguageBucket::Rust])
                    .profile(ReviewProfile::Deep)
                    .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                    .additions(120)
                    .deletions(10)
                    .build(),
            )
            .phase(ReviewBatchPhase::PostMerge)
            .pr_number(pr_number)
            .pr_url(format!("https://github.com/org/repo/pull/{pr_number}"))
            .target_sha(sha)
            .merge_sha(sha)
            .build();
        match db
            .create_post_merge_review_batch(input, "git@github.com:org/repo.git")
            .unwrap()
        {
            ReviewBatchDispatch::Created { executions, .. } => executions.into_iter().next().unwrap(),
            other => panic!("expected post-merge batch creation, got {other:?}"),
        }
    };

    // Treated family's post-merge reviewer resolves to Sonnet at medium effort
    // and records treatment in the launch record.
    let treated_pm_exec = create_pm_exec(&treated_task.id, "merge_treated_sha", 501);
    let treated_pm = super::compose_worker_spawn(
        &db,
        "review-1",
        &treated_pm_exec,
        &db.get_work_item(&treated_task.id).unwrap(),
        workspace.path(),
        None,
        super::WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(0)
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(treated_pm.spawn_config.driver, "claude");
    assert_eq!(treated_pm.spawn_config.model, "sonnet");
    assert_eq!(treated_pm.spawn_config.effort_level, Some(EffortLevel::Medium));
    assert_eq!(treated_pm.spawn_config.effort_value, Some("high"));
    assert_eq!(
        treated_pm.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"post_merge_review_sonnet":"treatment"}"#)
    );
    assert_eq!(
        treated_pm.applications.get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
        Some(&TreatmentApplication::applied(Some("model")))
    );
    db.record_execution_launch(&ExecutionLaunchRecord {
        execution_id: &treated_pm_exec.id,
        driver: &treated_pm.spawn_config.driver,
        model: &treated_pm.spawn_config.model,
        effort_level: treated_pm.spawn_config.effort_level,
        effort_value: treated_pm.spawn_config.persisted_effort_value(),
        effort_source: Some(treated_pm.spawn_config.effort_source.as_str()),
        experiment_arms: treated_pm.spawn_config.experiment_arms.as_deref(),
    })
    .unwrap();
    assert_eq!(
        db.stored_experiment_arms(&treated_pm_exec.id).unwrap(),
        crate::work::StoredExperimentArms::Recorded(r#"{"post_merge_review_sonnet":"treatment"}"#.to_owned())
    );

    // Control family's post-merge reviewer stays on Opus at medium effort and
    // records control in the launch record.
    let control_pm_exec = create_pm_exec(&control_task.id, "merge_control_sha", 502);
    let control_pm = super::compose_worker_spawn(
        &db,
        "review-1",
        &control_pm_exec,
        &db.get_work_item(&control_task.id).unwrap(),
        workspace.path(),
        None,
        super::WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(0)
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(control_pm.spawn_config.driver, "claude");
    assert_eq!(control_pm.spawn_config.model, "opus");
    assert_eq!(control_pm.spawn_config.effort_level, Some(EffortLevel::Medium));
    assert_eq!(control_pm.spawn_config.effort_value, Some("high"));
    assert_eq!(
        control_pm.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"post_merge_review_sonnet":"control"}"#)
    );
    assert_eq!(
        control_pm.applications.get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("control"))
    );

    // Kill switch: turning the experiment off causes a retry of the treated
    // post-merge reviewer to record `stopped` and revert to Opus.
    flags.set(POST_MERGE_REVIEW_SONNET_EXPERIMENT, false).unwrap();
    let retry_pm = super::compose_worker_spawn(
        &db,
        "review-1",
        &treated_pm_exec,
        &db.get_work_item(&treated_task.id).unwrap(),
        workspace.path(),
        None,
        super::WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(0)
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(retry_pm.spawn_config.model, "opus");
    assert_eq!(retry_pm.spawn_config.effort_level, Some(EffortLevel::Medium));
    assert_eq!(
        ExperimentArmSet::decode(retry_pm.spawn_config.experiment_arms.as_deref().unwrap())
            .unwrap()
            .get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
        Some(ExperimentArm::Stopped)
    );
    assert_eq!(
        retry_pm.applications.get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
        Some(&TreatmentApplication::not_applied("stopped"))
    );
}
