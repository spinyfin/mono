//! Unstarted agy review members re-resolve from the live descriptor when
//! `agy_helium_default` is turned off; started executions keep the family they
//! launched with.

use super::{WorkerSpawnOpts, compose_worker_spawn, resolve_batch_reviewer_spawn, resolve_batch_reviewer_spawn_for};
use crate::test_support::{create_test_chore_manual, create_test_product, open_db};
use crate::work::{RetryDeadReviewBatchMember, ReviewBatchCreateInput, ReviewBatchDispatch, WorkDb};
use boss_protocol::{
    ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewClassification,
    ReviewDrivers, ReviewLanguageBucket, ReviewProfile,
};
use tempfile::TempDir;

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

fn solo_batch_input(root: &str) -> ReviewBatchCreateInput {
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
                .profile(ReviewProfile::Light)
                .subsystem_buckets(vec!["src".into()])
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(9)
        .pr_url("https://github.com/o/r/pull/9")
        .single_reviewer_light(true)
        .target_sha("head")
        .build()
}

fn spawn_opts() -> WorkerSpawnOpts {
    WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build()
}

fn orphan(db: &WorkDb, execution_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='orphaned' WHERE id=?1",
            [execution_id],
        )
        .unwrap();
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
fn recovery_moved_agy_member_uses_the_review_tier_even_in_a_solo_batch() {
    let moved = pending_member(ReviewBatchMemberRole::ClaudeReviewer, "agy", "gemini-helium");
    let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
    let registry = crate::driver::DriverRegistry::default();
    assert_eq!(
        resolve_batch_reviewer_spawn(&registry, &moved, None, None, true)
            .unwrap()
            .model,
        "gemini-4-neon-high"
    );
    assert_eq!(
        resolve_batch_reviewer_spawn(&registry, &moved, None, None, false)
            .unwrap()
            .model,
        "gemini-4-neon-high"
    );
}

#[test]
fn started_agy_leaf_keeps_the_family_it_launched_with() {
    let pending = pending_member(ReviewBatchMemberRole::AgyReviewer, "agy", "gemini-helium");
    let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
    let registry = crate::driver::DriverRegistry::default();
    assert_eq!(
        resolve_batch_reviewer_spawn_for(&registry, &pending, None, None, false, Some("1"))
            .unwrap()
            .model,
        "gemini-helium-high"
    );
}

#[test]
fn turning_agy_helium_default_off_retries_a_helium_agy_leaf_onto_neon() {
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
    let execution_id = agy.execution_id.as_deref().unwrap();
    orphan(&db, execution_id);
    let RetryDeadReviewBatchMember::Retried(retry) = db.retry_dead_review_batch_member(execution_id).unwrap() else {
        panic!("expected retry");
    };
    let retry_member = db.review_batch_member_for_execution(&retry.id).unwrap().unwrap();
    assert_eq!(retry_member.resolved_model, "gemini-4-neon");
    let registry = crate::driver::DriverRegistry::default();
    let retried = resolve_batch_reviewer_spawn(&registry, &retry_member, None, None, false).unwrap();
    assert_eq!(retried.model, "gemini-4-neon-high");
}

#[tokio::test]
async fn compose_worker_spawn_persists_the_live_agy_family_when_helium_default_is_off() {
    let workspace = TempDir::new().unwrap();
    let (_dir, db) = open_db();
    let _on = boss_engine_driver::test_support::agy_helium_default_override(true);
    db.set_review_drivers(ReviewDrivers::new("claude", "agy")).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "agy helium compose");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(batch_input(&root.id), "git@github.com:o/r.git")
        .unwrap()
    else {
        panic!("expected batch");
    };
    let agy = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::AgyReviewer)
        .expect("agy leaf");
    assert_eq!(agy.resolved_model, "gemini-helium");
    let execution_id = agy.execution_id.as_deref().unwrap().to_owned();

    drop(_on);
    let _off = boss_engine_driver::test_support::agy_helium_default_override(false);
    let execution = db.get_execution(&execution_id).unwrap();
    let composed = compose_worker_spawn(
        &db,
        "worker-1",
        &execution,
        &db.get_work_item(&root.id).unwrap(),
        workspace.path(),
        None,
        spawn_opts(),
    )
    .await
    .unwrap();
    assert_eq!(composed.spawn_config.model, "gemini-4-neon-high");
    assert_eq!(
        db.review_batch_member(&agy.id).unwrap().unwrap().resolved_model,
        "gemini-4-neon"
    );
}

#[tokio::test]
async fn started_agy_leaf_compose_keeps_the_family_it_launched_with() {
    let workspace = TempDir::new().unwrap();
    let (_dir, db) = open_db();
    let _on = boss_engine_driver::test_support::agy_helium_default_override(true);
    db.set_review_drivers(ReviewDrivers::new("claude", "agy")).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "agy helium started");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(batch_input(&root.id), "git@github.com:o/r.git")
        .unwrap()
    else {
        panic!("expected batch");
    };
    let agy = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::AgyReviewer)
        .expect("agy leaf");
    let execution_id = agy.execution_id.as_deref().unwrap().to_owned();
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET started_at='1' WHERE id=?1", [&execution_id])
        .unwrap();

    drop(_on);
    let _off = boss_engine_driver::test_support::agy_helium_default_override(false);
    let execution = db.get_execution(&execution_id).unwrap();
    let composed = compose_worker_spawn(
        &db,
        "worker-1",
        &execution,
        &db.get_work_item(&root.id).unwrap(),
        workspace.path(),
        None,
        spawn_opts(),
    )
    .await
    .unwrap();
    assert_eq!(composed.spawn_config.model, "gemini-helium-high");
    assert_eq!(
        db.review_batch_member(&agy.id).unwrap().unwrap().resolved_model,
        "gemini-helium"
    );
}

fn move_claude_leaf_onto_agy_helium(db: &WorkDb, root_id: &str) -> (String, String) {
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(solo_batch_input(root_id), "git@github.com:o/r.git")
        .unwrap()
    else {
        panic!("expected batch");
    };
    let member = db.review_batch_members(&batch.id).unwrap().remove(0);
    assert_eq!(member.role, ReviewBatchMemberRole::ClaudeReviewer);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET requested_driver='agy', resolved_model='gemini-helium' WHERE id=?1",
            [&member.id],
        )
        .unwrap();
    (member.id, member.execution_id.expect("solo leaf has an execution"))
}

#[tokio::test]
async fn recovery_moved_claude_reviewer_on_agy_compose_and_retry_use_neon_when_helium_default_is_off() {
    let workspace = TempDir::new().unwrap();
    let (_dir, db) = open_db();
    let _on = boss_engine_driver::test_support::agy_helium_default_override(true);
    let product = create_test_product(&db);
    let compose_root = create_test_chore_manual(&db, product.id.clone(), "agy helium recovery compose");
    let retry_root = create_test_chore_manual(&db, product.id, "agy helium recovery retry");
    let (compose_member_id, compose_execution_id) = move_claude_leaf_onto_agy_helium(&db, &compose_root.id);
    let (_retry_member_id, retry_execution_id) = move_claude_leaf_onto_agy_helium(&db, &retry_root.id);
    assert_eq!(
        db.review_batch_member(&compose_member_id)
            .unwrap()
            .unwrap()
            .resolved_model,
        "gemini-helium"
    );

    drop(_on);
    let _off = boss_engine_driver::test_support::agy_helium_default_override(false);
    let execution = db.get_execution(&compose_execution_id).unwrap();
    let composed = compose_worker_spawn(
        &db,
        "worker-1",
        &execution,
        &db.get_work_item(&compose_root.id).unwrap(),
        workspace.path(),
        None,
        spawn_opts(),
    )
    .await
    .unwrap();
    assert_eq!(composed.spawn_config.model, "gemini-4-neon-high");
    assert_eq!(
        db.review_batch_member(&compose_member_id)
            .unwrap()
            .unwrap()
            .resolved_model,
        "gemini-4-neon"
    );

    orphan(&db, &retry_execution_id);
    let RetryDeadReviewBatchMember::Retried(retry) = db.retry_dead_review_batch_member(&retry_execution_id).unwrap()
    else {
        panic!("expected retry");
    };
    let retry_member = db.review_batch_member_for_execution(&retry.id).unwrap().unwrap();
    assert_eq!(retry_member.role, ReviewBatchMemberRole::ClaudeReviewer);
    assert_eq!(retry_member.requested_driver, "agy");
    assert_eq!(retry_member.resolved_model, "gemini-4-neon");
}
