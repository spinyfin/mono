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
        let config = super::resolve_batch_reviewer_spawn(&registry, &member, None, None, false).unwrap();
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
            if role != ReviewBatchMemberRole::ClaudeReviewer {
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
fn sonnet_is_permanent_only_for_claude_post_merge_reviewers() {
    use boss_protocol::{EffortLevel, ReviewBatchMemberRole, ReviewBatchMemberStatus};
    let registry = crate::driver::DriverRegistry::default();
    for (role, driver, persisted, expected) in [
        (ReviewBatchMemberRole::PostMergeReviewer, "claude", "opus", "sonnet"),
        (
            ReviewBatchMemberRole::PostMergeReviewer,
            "codex",
            "gpt-5.6-terra",
            "gpt-5.6-terra",
        ),
        (ReviewBatchMemberRole::ClaudeReviewer, "claude", "opus", "opus"),
        (ReviewBatchMemberRole::Supervisor, "claude", "opus", "sonnet"),
        (
            ReviewBatchMemberRole::CodexReviewer,
            "codex",
            "gpt-5.6-terra",
            "gpt-5.6-terra",
        ),
    ] {
        let member = boss_protocol::ReviewBatchMember::builder()
            .id("member")
            .batch_id("batch")
            .attempt(1)
            .created_at("1")
            .provider_effort("large")
            .requested_driver(driver)
            .resolved_model(persisted)
            .role(role)
            .status(ReviewBatchMemberStatus::Pending)
            .updated_at("1")
            .execution_id("execution")
            .build();
        let config = super::resolve_batch_reviewer_spawn(&registry, &member, None, None, false).unwrap();
        assert_eq!(config.driver, driver);
        assert_eq!(config.model, expected, "{role:?}");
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
    }
}

#[tokio::test]
async fn sonnet_launch_and_retry_ignore_experiment_switch_and_preserve_historical_arms() {
    use crate::feature_flags::{FeatureFlagsStore, TOKEN_EXPERIMENTS_FLAG};
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use crate::work::{ExecutionLaunchRecord, ReviewBatchCreateInput, ReviewBatchDispatch};
    use boss_protocol::{EffortLevel, ReviewBatchPhase, ReviewClassification, ReviewLanguageBucket, ReviewProfile};
    let (_db_dir, db) = open_db();
    let workspace = tempfile::tempdir().unwrap();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(flags_dir.path().join("flags.toml")));
    flags.load().unwrap();
    let product = create_product(&db);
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

    for (index, arm) in ["control", "treatment", "none"].iter().enumerate() {
        let task = create_test_chore(&db, product.clone(), format!("historical {arm} family"));
        let historical = if *arm == "none" {
            "{}".to_owned()
        } else {
            format!(r#"{{"post_merge_review_sonnet":"{arm}"}}"#)
        };
        let first = create_ready_chore_execution(&db, &task.id);
        db.record_execution_launch(&ExecutionLaunchRecord {
            execution_id: &first.id,
            driver: "codex",
            model: "gpt-5.6-terra",
            effort_level: Some(EffortLevel::Medium),
            reasoning: None,
            effort_value: Some("high"),
            effort_source: Some("effort_level"),
            experiment_arms: Some(&historical),
        })
        .unwrap();
        let execution = create_pm_exec(&task.id, &format!("merge_{arm}"), 501 + index as i64);
        // A new reviewer launch has no enrollment in the retired experiment,
        // even when its authoring execution recorded an old arm.
        let fresh = super::compose_worker_spawn(
            &db,
            "review-1",
            &execution,
            &db.get_work_item(&task.id).unwrap(),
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
        assert_eq!(fresh.spawn_config.model, "sonnet");
        assert_eq!(fresh.spawn_config.experiment_arms.as_deref(), Some("{}"));

        // Simulate a reviewer that already launched while the experiment ran.
        // Its own recorded arm must survive retries without controlling routing.
        db.record_execution_launch(&ExecutionLaunchRecord {
            execution_id: &execution.id,
            driver: "claude",
            model: "opus",
            effort_level: Some(EffortLevel::Medium),
            reasoning: None,
            effort_value: Some("high"),
            effort_source: Some("effort_level"),
            experiment_arms: Some(&historical),
        })
        .unwrap();
        for master_enabled in [true, false] {
            flags.set(TOKEN_EXPERIMENTS_FLAG, master_enabled).unwrap();
            let composed = super::compose_worker_spawn(
                &db,
                "review-1",
                &execution,
                &db.get_work_item(&task.id).unwrap(),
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
            assert_eq!(composed.spawn_config.driver, "claude");
            assert_eq!(composed.spawn_config.model, "sonnet");
            assert_eq!(composed.spawn_config.effort_level, Some(EffortLevel::Medium));
            assert_eq!(composed.spawn_config.effort_value, Some("high"));
            assert_eq!(
                composed.spawn_config.experiment_arms.as_deref(),
                Some(historical.as_str())
            );
            db.record_execution_launch(&ExecutionLaunchRecord {
                execution_id: &execution.id,
                driver: &composed.spawn_config.driver,
                model: &composed.spawn_config.model,
                effort_level: composed.spawn_config.effort_level,
                reasoning: composed.spawn_config.reasoning,
                effort_value: composed.spawn_config.persisted_effort_value(),
                effort_source: Some(composed.spawn_config.effort_source.as_str()),
                experiment_arms: composed.spawn_config.experiment_arms.as_deref(),
            })
            .unwrap();
        }
        assert_eq!(
            db.stored_experiment_arms(&execution.id).unwrap(),
            crate::work::StoredExperimentArms::Recorded(historical)
        );
    }
}
