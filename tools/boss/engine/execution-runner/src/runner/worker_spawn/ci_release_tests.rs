use super::*;
use crate::feature_flags::{ExperimentArm, ExperimentArmSet, FREE_WORKERS_DURING_CI_EXPERIMENT as KEY};
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};

#[tokio::test]
async fn arms_keep_local_validation_and_only_treatment_persists_release_at_launch() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, product, "Implement widget import");
    let execution = create_ready_chore_execution(&db, &task.id);
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
    // The same execution retries under stopped, so stale opt-ins are exercised.
    for buildkite in [false, true] {
        if buildkite {
            std::fs::create_dir(workspace.path().join(".buildkite")).unwrap();
        }
        for arm in [ExperimentArm::Control, ExperimentArm::Treatment, ExperimentArm::Stopped] {
            let mut arms = ExperimentArmSet::new();
            arms.insert(KEY, arm);
            let composed = compose_worker_spawn(
                &db,
                "worker-release",
                &execution,
                &WorkItem::Chore(task.clone()),
                workspace.path(),
                None,
                WorkerSpawnOpts::builder()
                    .review_signal_checks(|_| &[])
                    .run_done_proposals_seam_enabled(true)
                    .experiment_arms(arms)
                    .build(),
            )
            .await
            .unwrap();
            let treated = arm == ExperimentArm::Treatment;
            assert_eq!(db.is_ci_continuation_opted_in(&execution.id).unwrap(), treated);
            assert_eq!(composed.applications[KEY].is_applied(), treated);
            assert_eq!(
                composed.prompt_text.contains("## Finish the worker while CI runs"),
                treated
            );
            assert_eq!(composed.ci_build, buildkite);
            if !buildkite {
                assert!(
                    composed
                        .prompt_text
                        .contains("## Pre-push build gate (Bazel workspace)")
                );
            } else if treated {
                assert!(
                    composed
                        .prompt_text
                        .contains(super::super::prompt::ci_as_build::RULES_FILE_AFTER_REBASE_PHRASE)
                );
                assert!(
                    composed
                        .prompt_text
                        .contains("Do not hold the push back for a local build")
                );
                assert!(
                    composed
                        .prompt_text
                        .contains(crate::turn_end_wording::CI_AS_BUILD_CLOSE)
                );
                assert!(
                    composed
                        .prompt_text
                        .contains("cube runs `checkleft run` in its push gate")
                );
                assert!(composed.prompt_text.contains("individual targets locally"));
                assert!(!composed.prompt_text.contains("The run does not end at the push"));
                assert!(
                    !composed
                        .prompt_text
                        .contains("Do not declare the run finished while CI is red or still running")
                );
            } else {
                assert!(composed.prompt_text.contains("The run does not end at the push"));
            }
        }
    }
}

#[tokio::test]
async fn revision_and_conflict_prompts_vary_rebase_ci_wait_wording_by_arm() {
    use crate::work::ConflictResolutionInsertInput;
    use boss_protocol::{CREATED_VIA_MERGE_CONFLICT_PREFIX, CreateExecutionInput, CreateRevisionInput};
    use boss_work_db_test_support::WorkDbFixtures;
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let parent = create_test_chore(&db, &product_id, "Implement widget import");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            [parent.id.as_str(), "https://github.com/org/repo/pull/77"],
        )
        .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(workspace.path().join(".buildkite")).unwrap();

    for is_conflict in [false, true] {
        let created_via = if is_conflict {
            let conflict = db
                .insert_conflict_resolution(ConflictResolutionInsertInput {
                    product_id: product_id.clone(),
                    work_item_id: parent.id.clone(),
                    pr_url: "https://github.com/org/repo/pull/77".into(),
                    pr_number: 77,
                    head_branch: "boss/test".into(),
                    base_branch: "main".into(),
                    base_sha_at_trigger: Some("deadbeef".into()),
                    head_sha_before: Some("cafebabe".into()),
                })
                .unwrap()
                .unwrap();
            format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", conflict.id)
        } else {
            "human".to_owned()
        };
        let revision = db
            .fixture_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(parent.id.clone())
                    .description("Address review feedback.")
                    .created_via(created_via)
                    .build(),
                &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(revision.id.clone())
                    .kind(ExecutionKind::RevisionImplementation)
                    .repo_remote_url("git@github.com:org/repo.git")
                    .pr_url("https://github.com/org/repo/pull/77")
                    .build(),
            )
            .unwrap();
        for arm in [ExperimentArm::Control, ExperimentArm::Treatment] {
            let mut arms = ExperimentArmSet::new();
            arms.insert(KEY, arm);
            let composed = compose_worker_spawn(
                &db,
                "worker-release-rev",
                &execution,
                &WorkItem::Task(revision.clone()),
                workspace.path(),
                None,
                WorkerSpawnOpts::builder()
                    .review_signal_checks(|_| &[])
                    .run_done_proposals_seam_enabled(true)
                    .experiment_arms(arms)
                    .build(),
            )
            .await
            .unwrap();
            let treated = arm == ExperimentArm::Treatment;
            assert_eq!(composed.applications[KEY].is_applied(), treated);
            assert_eq!(
                composed
                    .prompt_text
                    .contains("It does NOT exempt you from seeing CI pass"),
                !treated,
                "is_conflict={is_conflict} arm={arm:?}"
            );
            assert_eq!(
                composed
                    .prompt_text
                    .contains("then follow the PR's CI as the \"CI is your build\" section describes"),
                !treated,
                "is_conflict={is_conflict} arm={arm:?}"
            );
            assert_eq!(
                composed
                    .prompt_text
                    .contains("then deliver the verified head while CI runs as the \"CI is your build\" and \"Finish the worker while CI runs\" sections describe"),
                treated,
                "is_conflict={is_conflict} arm={arm:?}"
            );
        }
    }
}

#[tokio::test]
async fn revision_inherits_root_ci_evidence_ineligibility() {
    use boss_protocol::{CreateExecutionInput, CreateRevisionInput};
    use boss_work_db_test_support::WorkDbFixtures;
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let mut parent = create_test_chore(&db, product_id, "Verify widget import");
    parent.description = "Include evidence from CI before closing.".to_owned();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET description = ?2, pr_url = ?3 WHERE id = ?1",
            [
                parent.id.as_str(),
                parent.description.as_str(),
                "https://github.com/org/repo/pull/88",
            ],
        )
        .unwrap();
    let revision = db
        .fixture_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Rename the local helper.")
                .build(),
            &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .pr_url("https://github.com/org/repo/pull/88")
                .build(),
        )
        .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(workspace.path().join(".buildkite")).unwrap();
    let mut arms = ExperimentArmSet::new();
    arms.insert(KEY, ExperimentArm::Treatment);
    let composed = compose_worker_spawn(
        &db,
        "worker-release-root",
        &execution,
        &WorkItem::Task(revision),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .run_done_proposals_seam_enabled(true)
            .experiment_arms(arms)
            .build(),
    )
    .await
    .unwrap();
    assert!(!composed.applications[KEY].is_applied());
    assert!(!db.is_ci_continuation_opted_in(&execution.id).unwrap());
    assert!(!composed.prompt_text.contains("## Finish the worker while CI runs"));
}

#[tokio::test]
async fn merge_queue_rebounce_ci_remediation_is_ineligible() {
    use crate::work::CiRemediationInsertInput;
    use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, CreateExecutionInput, CreateRevisionInput};
    use boss_work_db_test_support::WorkDbFixtures;
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let parent = create_test_chore(&db, &product_id, "Implement widgets");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            [parent.id.as_str(), "https://github.com/org/repo/pull/99"],
        )
        .unwrap();
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id,
            work_item_id: parent.id.clone(),
            pr_url: "https://github.com/org/repo/pull/99".into(),
            pr_number: 99,
            head_branch: "boss/test".into(),
            head_sha_at_trigger: "deadbeef".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: r#"[{"name":"buildkite/mono-ci","conclusion":"FAILURE","url":"https://buildkite.com/spinyfin/mono/builds/99"}]"#.into(),
            failure_kind: "merge_queue_rebounce".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    let revision = db
        .fixture_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Fix queue bounce.")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id))
                .build(),
            &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url("git@github.com:org/repo.git")
                .pr_url("https://github.com/org/repo/pull/99")
                .build(),
        )
        .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(workspace.path().join(".buildkite")).unwrap();
    let mut arms = ExperimentArmSet::new();
    arms.insert(KEY, ExperimentArm::Treatment);
    let composed = compose_worker_spawn(
        &db,
        "worker-release-mq",
        &execution,
        &WorkItem::Task(revision),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .run_done_proposals_seam_enabled(true)
            .experiment_arms(arms)
            .build(),
    )
    .await
    .unwrap();
    assert!(!composed.applications[KEY].is_applied());
    assert!(!db.is_ci_continuation_opted_in(&execution.id).unwrap());
    assert!(!composed.prompt_text.contains("## Finish the worker while CI runs"));
}

#[test]
fn ci_result_jobs_and_explicit_ci_evidence_briefs_are_ineligible_in_either_arm() {
    let (_dir, db) = open_db();
    let task = create_test_chore(&db, create_product(&db), "Implement widgets");
    for kind in [
        ExecutionKind::CiRemediation,
        ExecutionKind::PrReview,
        ExecutionKind::PrReviewGuide,
        ExecutionKind::ConflictResolution,
    ] {
        assert!(!super::super::prompt::ci_release::eligible(
            &kind,
            &WorkItem::Chore(task.clone()),
            None,
        ));
    }
    let mut ci_fix_item = task.clone();
    ci_fix_item.created_via = format!("{}repair", boss_protocol::CREATED_VIA_CI_FIX_PREFIX);
    assert!(!super::super::prompt::ci_release::eligible(
        &ExecutionKind::RevisionImplementation,
        &WorkItem::Chore(ci_fix_item),
        None,
    ));
    for brief in [
        "Include evidence from CI",
        "Wait for Buildkite",
        "Report required checks",
        "Verify continuous integration",
    ] {
        let mut item = task.clone();
        item.description = brief.to_owned();
        assert!(!super::super::prompt::ci_release::eligible(
            &ExecutionKind::TaskImplementation,
            &WorkItem::Chore(item),
            None,
        ));
    }
    // Ordinary verb use of "checks" stays eligible.
    let mut ordinary = task.clone();
    ordinary.description = "The handler checks the lease before writing.".to_owned();
    assert!(super::super::prompt::ci_release::eligible(
        &ExecutionKind::TaskImplementation,
        &WorkItem::Chore(ordinary),
        None,
    ));
}

#[tokio::test]
async fn live_flags_gate_new_launches_and_family_assignment_is_stable() {
    use crate::feature_flags::FeatureFlagsStore;
    use crate::runner::experiment_arms::resolve_launch_experiment_arms;
    let (_dir, db) = open_db();
    let task = create_test_chore(&db, create_product(&db), "Implement widgets");
    let execution = create_ready_chore_execution(&db, &task.id);
    let workspace = tempfile::tempdir().unwrap();
    let flags = std::sync::Arc::new(FeatureFlagsStore::new(workspace.path().join("flags.toml")));
    flags.load().unwrap();
    assert!(
        resolve_launch_experiment_arms(&flags, &db, &execution, "codex")
            .get(KEY)
            .is_none()
    );
    flags.set(KEY, true).unwrap();
    let expected = if crate::work::experiment_bucket(&task.id, KEY) < 50 {
        ExperimentArm::Treatment
    } else {
        ExperimentArm::Control
    };
    assert_eq!(
        resolve_launch_experiment_arms(&flags, &db, &execution, "codex").get(KEY),
        Some(expected)
    );
    flags.set("free_workers_during_ci_v1_ab_split", false).unwrap();
    for enabled in [true, false] {
        flags
            .set(crate::feature_flags::WORKER_CI_CONTINUATION_FLAG, enabled)
            .unwrap();
        let composed = compose_worker_spawn(
            &db,
            "worker-release",
            &execution,
            &WorkItem::Chore(task.clone()),
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .run_done_proposals_seam_enabled(true)
                .feature_flags(flags.clone())
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(composed.applications[KEY].is_applied(), enabled);
        assert_eq!(db.is_ci_continuation_opted_in(&execution.id).unwrap(), enabled);
    }
    flags.set(KEY, false).unwrap();
    assert!(
        resolve_launch_experiment_arms(&flags, &db, &execution, "codex")
            .get(KEY)
            .is_none()
    );
}
