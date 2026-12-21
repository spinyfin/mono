//! Unstarted agy review leaves re-resolve from the live descriptor when
//! `agy_helium_default` is turned off; running leaves keep the family they
//! launched with.

use super::resolve_batch_reviewer_spawn;
use crate::test_support::{create_test_chore_manual, create_test_product, open_db};
use crate::work::{RetryDeadReviewBatchMember, ReviewBatchCreateInput, ReviewBatchDispatch};
use boss_protocol::{
    ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewClassification,
    ReviewDrivers, ReviewLanguageBucket, ReviewProfile,
};

fn pending_member(role: ReviewBatchMemberRole, driver: &str, model: &str) -> ReviewBatchMember {
    ReviewBatchMember::builder()
        .id("member")
        .batch_id("batch")
        .attempt(1)
        .created_at("1")
        .provider_effort("medium")
        .requested_driver(driver)
        .resolved_model(model)
        .role(role)
        .status(ReviewBatchMemberStatus::Pending)
        .updated_at("1")
        .execution_id("execution")
        .build()
}

fn batch_input(root: &str) -> ReviewBatchCreateInput {
    ReviewBatchCreateInput::builder()
        .cycle_root_id(root)
        .base_sha("base")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".into()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Standard)
                .subsystem_buckets(vec!["src".into()])
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(9)
        .pr_url("https://github.com/o/r/pull/9")
        .target_sha("head")
        .build()
}

#[test]
fn unstarted_agy_leaf_follows_the_live_descriptor_when_helium_default_turns_off() {
    let leaf = pending_member(ReviewBatchMemberRole::AgyReviewer, "agy", "gemini-helium");
    let registry = crate::driver::DriverRegistry::default();
    let composed = resolve_batch_reviewer_spawn(&registry, &leaf, None, None, false).unwrap();
    assert_eq!(composed.model, "gemini-helium-high");

    let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
    let after_off = resolve_batch_reviewer_spawn(&registry, &leaf, None, None, false).unwrap();
    assert_eq!(after_off.model, "gemini-4-neon-high");
    let solo = resolve_batch_reviewer_spawn(&registry, &leaf, None, None, true).unwrap();
    assert_eq!(solo.model, "gemini-4-hydrogen-high");
}

#[test]
fn running_agy_leaf_keeps_the_family_it_launched_with() {
    let running = ReviewBatchMember::builder()
        .id("member")
        .batch_id("batch")
        .attempt(1)
        .created_at("1")
        .provider_effort("medium")
        .requested_driver("agy")
        .resolved_model("gemini-helium")
        .role(ReviewBatchMemberRole::AgyReviewer)
        .status(ReviewBatchMemberStatus::Running)
        .updated_at("1")
        .execution_id("execution")
        .build();
    let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
    let registry = crate::driver::DriverRegistry::default();
    assert_eq!(
        resolve_batch_reviewer_spawn(&registry, &running, None, None, false)
            .unwrap()
            .model,
        "gemini-helium-high"
    );
}

#[test]
fn turning_agy_helium_default_off_reresolves_unstarted_and_retried_agy_leaves() {
    let (_dir, db) = open_db();
    let _on = boss_engine_driver::test_support::agy_helium_default_override(true);
    db.set_review_drivers(ReviewDrivers::new("claude", "agy")).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "agy helium flag");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(batch_input(&root.id), "git@github.com:o/r.git")
        .unwrap()
    else {
        panic!("expected batch");
    };
    let members = db.review_batch_members(&batch.id).unwrap();
    let agy = members
        .iter()
        .find(|member| member.role == ReviewBatchMemberRole::AgyReviewer)
        .cloned()
        .expect("agy leaf");
    assert_eq!(agy.resolved_model, "gemini-helium");

    drop(_on);
    let _off = boss_engine_driver::test_support::agy_helium_default_override(false);
    let registry = crate::driver::DriverRegistry::default();
    let composed = resolve_batch_reviewer_spawn(&registry, &agy, None, None, false).unwrap();
    assert_eq!(composed.model, "gemini-4-neon-high");
    db.record_unstarted_review_member_resolved_model(&agy.id, "gemini-4-neon")
        .unwrap();
    assert_eq!(
        db.review_batch_member(&agy.id).unwrap().unwrap().resolved_model,
        "gemini-4-neon"
    );

    let execution_id = agy.execution_id.as_deref().unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='orphaned' WHERE id=?1",
            [execution_id],
        )
        .unwrap();
    let RetryDeadReviewBatchMember::Retried(retry) = db.retry_dead_review_batch_member(execution_id).unwrap() else {
        panic!("expected retry");
    };
    let retry_member = db.review_batch_member_for_execution(&retry.id).unwrap().unwrap();
    assert_eq!(retry_member.resolved_model, "gemini-4-neon");
    let retried = resolve_batch_reviewer_spawn(&registry, &retry_member, None, None, false).unwrap();
    assert_eq!(retried.model, "gemini-4-neon-high");
}
