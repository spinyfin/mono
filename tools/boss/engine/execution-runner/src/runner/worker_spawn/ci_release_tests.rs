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
                assert!(composed.prompt_text.contains("cube push gate still runs checkleft"));
                assert!(composed.prompt_text.contains("individual local builds and tests"));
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
            &WorkItem::Chore(task.clone())
        ));
    }
    for provenance in ["ci-fix:repair", "merge-queue:repair"] {
        let mut item = task.clone();
        item.created_via = provenance.to_owned();
        assert!(!super::super::prompt::ci_release::eligible(
            &ExecutionKind::RevisionImplementation,
            &WorkItem::Chore(item)
        ));
    }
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
            &WorkItem::Chore(item)
        ));
    }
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
