use super::*;
use crate::feature_flags::{
    CODEX_REVIEW_SOL_AB_SPLIT_FLAG, DELTA_REREVIEW_EXPERIMENT, ExperimentArm, FeatureFlagsStore,
};
use crate::runner::experiment_arms::resolve_launch_experiment_arms;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::work::{ExecutionLaunchRecord, ReviewBatchCreateInput, ReviewBatchDispatch, WorkExecution};
use boss_protocol::{DeltaRereviewBatchArm, ReviewClassification, ReviewLanguageBucket};

fn flags() -> (tempfile::TempDir, FeatureFlagsStore) {
    let dir = tempfile::tempdir().unwrap();
    let flags = FeatureFlagsStore::new(dir.path().join("flags.toml"));
    flags.load().unwrap();
    flags.set("review_batch_fanout", true).unwrap();
    (dir, flags)
}

fn batch(
    db: &WorkDb,
    root: &str,
    profile: ReviewProfile,
    head: &str,
    delta: DeltaRereviewBatchArm,
) -> Vec<WorkExecution> {
    let input = ReviewBatchCreateInput::builder()
        .cycle_root_id(root)
        .base_sha("base")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".into()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(profile)
                .subsystem_buckets(vec!["src".into()])
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(9)
        .pr_url("https://github.com/o/r/pull/9")
        .target_sha(head)
        .delta_rereview_arm(delta)
        .build();
    match db
        .create_pre_merge_review_batch(input, "git@github.com:o/r.git")
        .unwrap()
    {
        ReviewBatchDispatch::Created { executions, .. } => executions,
        other => panic!("expected new batch: {other:?}"),
    }
}

fn resolve(db: &WorkDb, member: &ReviewBatchMember, arms: &ExperimentArmSet) -> crate::effort::SpawnConfig {
    let mut applications = super::super::application::initial(arms);
    let config = super::super::resolve_batch_reviewer_spawn(
        &crate::driver::DriverRegistry::default(),
        member,
        None,
        false,
        model_override(db, member, arms, &mut applications).unwrap(),
    )
    .unwrap();
    let encoded = arms.encode();
    db.record_launch_evidence(
        &crate::work::LaunchEvidenceInput::builder()
            .execution_id(member.execution_id.as_deref().unwrap())
            .driver(&config.driver)
            .model(&config.model)
            .prompt("review prompt")
            .arms(&encoded)
            .applications(&applications)
            .transport("local")
            .build(),
    )
    .unwrap();
    let crate::work::StoredLaunchEvidence::Recorded(stored) = db
        .launch_evidence(member.execution_id.as_deref().unwrap(), None, 1)
        .unwrap()
    else {
        panic!("missing launch evidence")
    };
    assert_eq!(stored[0].model, config.model);
    assert_eq!(stored[0].applications, applications);
    if let Some(arm) = arms.get(CODEX_REVIEW_SOL_EXPERIMENT) {
        let reason = match arm {
            ExperimentArm::Control => Some("control"),
            ExperimentArm::Stopped => Some("stopped"),
            ExperimentArm::NotApplicable => Some("driver_not_applicable"),
            ExperimentArm::Treatment => None,
        };
        if let Some(reason) = reason {
            assert_eq!(
                stored[0].applications[CODEX_REVIEW_SOL_EXPERIMENT],
                crate::work::TreatmentApplication::NotApplied(reason.into())
            );
        }
    }
    if arms.is_treated(CODEX_REVIEW_SOL_EXPERIMENT) {
        let batch = db.review_batch(&member.batch_id).unwrap().unwrap();
        let expected = if member.role != ReviewBatchMemberRole::CodexReviewer {
            crate::work::TreatmentApplication::NotApplied("review_role".into())
        } else if batch.classification.profile == ReviewProfile::Deep {
            crate::work::TreatmentApplication::NotApplied("review_profile".into())
        } else {
            crate::work::TreatmentApplication::Applied
        };
        assert_eq!(stored[0].applications[CODEX_REVIEW_SOL_EXPERIMENT], expected);
    }
    config
}

#[test]
fn off_control_and_treatment_resolve_expected_models_at_unchanged_effort() {
    let (_dir, db) = open_db();
    let (_flag_dir, flags) = flags();
    assert!(!flags.is_enabled(CODEX_REVIEW_SOL_EXPERIMENT));
    assert!(flags.is_enabled(CODEX_REVIEW_SOL_AB_SPLIT_FLAG));
    for profile in [ReviewProfile::Light, ReviewProfile::Standard, ReviewProfile::Deep] {
        let task = create_test_chore(&db, create_product(&db), "review model");
        let executions = batch(&db, &task.id, profile, "head", DeltaRereviewBatchArm::Control);
        for execution in executions {
            let member = db.review_batch_member_for_execution(&execution.id).unwrap().unwrap();
            for enabled in [false, true] {
                flags.set(CODEX_REVIEW_SOL_EXPERIMENT, enabled).unwrap();
                for bucket in [0, 99] {
                    let arms = flags.resolve_experiment_arms_for_driver("claude", |_| bucket);
                    let config = resolve(&db, &member, &arms);
                    let treated = enabled && bucket == 0 && profile != ReviewProfile::Deep;
                    let expected = match member.requested_driver.as_str() {
                        "codex" if treated => crate::driver::codex::SOL_MODEL,
                        "codex" => crate::driver::codex::ASTRA_MODEL,
                        "claude" if profile == ReviewProfile::Deep => "opus",
                        "claude" => "sonnet",
                        other => panic!("unexpected default reviewer: {other}"),
                    };
                    assert_eq!(
                        config.model, expected,
                        "{profile:?}, enabled={enabled}, bucket={bucket}"
                    );
                    assert_eq!(config.effort_value, Some("high"));
                    assert_eq!(config.effort_level, Some(boss_protocol::EffortLevel::Medium));
                }
            }
        }
    }
}

#[test]
fn other_roles_drivers_and_post_merge_batches_are_untouched() {
    let (_dir, db) = open_db();
    let task = create_test_chore(&db, create_product(&db), "untouched reviews");
    let executions = batch(
        &db,
        &task.id,
        ReviewProfile::Light,
        "head",
        DeltaRereviewBatchArm::Control,
    );
    let mut member = executions
        .iter()
        .filter_map(|e| db.review_batch_member_for_execution(&e.id).unwrap())
        .find(|m| m.requested_driver == "codex")
        .unwrap();
    let arms = [(CODEX_REVIEW_SOL_EXPERIMENT, ExperimentArm::Treatment)]
        .into_iter()
        .collect();
    let mut applications = super::super::application::initial(&arms);
    for role in [
        ReviewBatchMemberRole::Supervisor,
        ReviewBatchMemberRole::PostMergeReviewer,
        ReviewBatchMemberRole::ClaudeReviewer,
        ReviewBatchMemberRole::GrokReviewer,
        ReviewBatchMemberRole::AgyReviewer,
    ] {
        member.role = role;
        assert_eq!(model_override(&db, &member, &arms, &mut applications).unwrap(), None);
        assert_eq!(
            applications[CODEX_REVIEW_SOL_EXPERIMENT],
            crate::work::TreatmentApplication::NotApplied("review_role".into())
        );
    }
    member.role = ReviewBatchMemberRole::CodexReviewer;
    for driver in ["claude", "grok", "agy"] {
        member.requested_driver = driver.into();
        assert_eq!(model_override(&db, &member, &arms, &mut applications).unwrap(), None);
        assert_eq!(
            applications[CODEX_REVIEW_SOL_EXPERIMENT],
            crate::work::TreatmentApplication::NotApplied("driver".into())
        );
    }
    member.requested_driver = "codex".into();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET phase = 'post_merge' WHERE id = ?1",
            [&member.batch_id],
        )
        .unwrap();
    assert_eq!(model_override(&db, &member, &arms, &mut applications).unwrap(), None);
    assert_eq!(
        applications[CODEX_REVIEW_SOL_EXPERIMENT],
        crate::work::TreatmentApplication::NotApplied("review_phase".into())
    );
}

#[test]
fn family_assignment_survives_rounds_and_records_delta_arm_and_model() {
    let (_dir, db) = open_db();
    let (_flag_dir, flags) = flags();
    flags.set(CODEX_REVIEW_SOL_EXPERIMENT, true).unwrap();
    flags.set(DELTA_REREVIEW_EXPERIMENT, true).unwrap();
    let task = create_test_chore(&db, create_product(&db), "stable review family");
    let author = create_ready_chore_execution(&db, &task.id);
    let author_arms = resolve_launch_experiment_arms(&flags, &db, &author, "claude");
    db.record_execution_launch(&ExecutionLaunchRecord {
        execution_id: &author.id,
        driver: "claude",
        model: "sonnet",
        effort_level: None,
        experiment_arms: Some(&author_arms.encode()),
    })
    .unwrap();
    let expected = author_arms.get(CODEX_REVIEW_SOL_EXPERIMENT).unwrap();
    for (round, delta) in [DeltaRereviewBatchArm::Control, DeltaRereviewBatchArm::Treatment]
        .into_iter()
        .enumerate()
    {
        let executions = batch(&db, &task.id, ReviewProfile::Standard, &format!("head-{round}"), delta);
        for execution in executions {
            let member = db.review_batch_member_for_execution(&execution.id).unwrap().unwrap();
            let arms = resolve_launch_experiment_arms(&flags, &db, &execution, &member.requested_driver);
            assert_eq!(arms.get(CODEX_REVIEW_SOL_EXPERIMENT), Some(expected));
            assert_eq!(
                arms.get(DELTA_REREVIEW_EXPERIMENT),
                Some(match delta {
                    DeltaRereviewBatchArm::Control => ExperimentArm::Control,
                    DeltaRereviewBatchArm::Treatment => ExperimentArm::Treatment,
                })
            );
            let config = resolve(&db, &member, &arms);
            db.record_execution_launch(&ExecutionLaunchRecord {
                execution_id: &execution.id,
                driver: &config.driver,
                model: &config.model,
                effort_level: config.effort_level,
                experiment_arms: Some(&arms.encode()),
            })
            .unwrap();
            let stored = db.get_execution(&execution.id).unwrap();
            assert_eq!(stored.model.as_deref(), Some(config.model.as_str()));
            assert_eq!(
                resolve_launch_experiment_arms(&flags, &db, &execution, &config.driver),
                arms
            );
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
                    [&member.batch_id],
                )
                .unwrap();
        }
    }
    // Each experiment gets its own hash salt: all four joint arms are reachable.
    let joint: std::collections::HashSet<_> = (0..1000)
        .map(|i| {
            let family = format!("review-family-{i}");
            (
                crate::work::experiment_bucket(&family, CODEX_REVIEW_SOL_EXPERIMENT) < 50,
                crate::work::experiment_bucket(&family, DELTA_REREVIEW_EXPERIMENT) < 50,
            )
        })
        .collect();
    assert_eq!(joint.len(), 4);
}

#[test]
fn routing_requires_fanout_and_stops_with_the_master_switch() {
    let (_dir, flags) = flags();
    flags.set(CODEX_REVIEW_SOL_EXPERIMENT, true).unwrap();
    assert!(flags.is_experiment_treated(CODEX_REVIEW_SOL_EXPERIMENT, 0));
    assert!(!flags.is_experiment_treated(CODEX_REVIEW_SOL_EXPERIMENT, 99));
    flags.set(CODEX_REVIEW_SOL_AB_SPLIT_FLAG, false).unwrap();
    assert!(flags.is_experiment_treated(CODEX_REVIEW_SOL_EXPERIMENT, 99));
    flags.set("review_batch_fanout", false).unwrap();
    assert!(!flags.is_experiment_treated(CODEX_REVIEW_SOL_EXPERIMENT, 0));
    flags.set("review_batch_fanout", true).unwrap();
    flags.set("token_experiments", false).unwrap();
    assert!(!flags.is_experiment_treated(CODEX_REVIEW_SOL_EXPERIMENT, 0));
}
