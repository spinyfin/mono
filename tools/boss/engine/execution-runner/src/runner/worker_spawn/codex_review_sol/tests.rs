use super::*;
use crate::feature_flags::ExperimentArmSet;
use crate::test_support::{create_product, create_test_chore, open_db};
use crate::work::{ReviewBatchCreateInput, ReviewBatchDispatch, WorkExecution};
use boss_protocol::{
    DeltaRereviewBatchArm, ReviewBatchPhase, ReviewClassification, ReviewLanguageBucket, ReviewProfile,
};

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
    let applications = super::super::application::initial(arms);
    let config = super::super::resolve_batch_reviewer_spawn(
        &crate::driver::DriverRegistry::default(),
        member,
        None,
        model_override(db, member).unwrap(),
        false,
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
    config
}

#[test]
fn eligible_reviews_use_sol_without_experiment_arms_at_unchanged_effort() {
    let (_dir, db) = open_db();
    for profile in [ReviewProfile::Light, ReviewProfile::Standard, ReviewProfile::Deep] {
        let task = create_test_chore(&db, create_product(&db), "review model");
        let executions = batch(&db, &task.id, profile, "head", DeltaRereviewBatchArm::Control);
        for execution in executions {
            let member = db.review_batch_member_for_execution(&execution.id).unwrap().unwrap();
            let config = resolve(&db, &member, &ExperimentArmSet::new());
            let expected = match member.requested_driver.as_str() {
                "codex" if profile != ReviewProfile::Deep => crate::driver::codex::SOL_MODEL,
                "codex" => crate::driver::codex::ASTRA_MODEL,
                "claude" if profile == ReviewProfile::Deep => "opus",
                "claude" => "sonnet",
                other => panic!("unexpected default reviewer: {other}"),
            };
            assert_eq!(config.model, expected, "{profile:?}");
            assert_eq!(config.effort_value, Some("high"));
            assert_eq!(config.effort_level, Some(boss_protocol::EffortLevel::Medium));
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
    for role in [
        ReviewBatchMemberRole::Supervisor,
        ReviewBatchMemberRole::PostMergeReviewer,
        ReviewBatchMemberRole::ClaudeReviewer,
        ReviewBatchMemberRole::GrokReviewer,
        ReviewBatchMemberRole::AgyReviewer,
    ] {
        member.role = role;
        assert_eq!(model_override(&db, &member).unwrap(), None);
    }
    member.role = ReviewBatchMemberRole::CodexReviewer;
    for driver in ["claude", "grok", "agy"] {
        member.requested_driver = driver.into();
        assert_eq!(model_override(&db, &member).unwrap(), None);
    }
    member.requested_driver = "codex".into();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET phase = 'post_merge' WHERE id = ?1",
            [&member.batch_id],
        )
        .unwrap();
    assert_eq!(model_override(&db, &member).unwrap(), None);
}
