//! Stale persisted agy review rows re-resolve to Helium at compose and retry.

use super::{WorkerSpawnOpts, compose_worker_spawn};
use crate::test_support::{create_test_chore_manual, create_test_product, open_db};
use crate::work::{RetryDeadReviewBatchMember, ReviewBatchCreateInput, ReviewBatchDispatch, WorkDb};
use boss_protocol::{
    ReviewBatchMemberRole, ReviewBatchPhase, ReviewClassification, ReviewDrivers, ReviewLanguageBucket, ReviewProfile,
};
use tempfile::TempDir;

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

fn stale_agy_leaf(db: &WorkDb) -> (String, String, String) {
    db.set_review_drivers(ReviewDrivers::new("claude", "agy")).unwrap();
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id, "stale agy neon");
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
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET resolved_model='gemini-4-neon' WHERE id=?1",
            [&agy.id],
        )
        .unwrap();
    (root.id, agy.id, agy.execution_id.expect("agy leaf has an execution"))
}

#[tokio::test]
async fn compose_updates_a_stale_agy_neon_row_to_helium() {
    let workspace = TempDir::new().unwrap();
    let (_dir, db) = open_db();
    let (root_id, member_id, execution_id) = stale_agy_leaf(&db);
    assert_eq!(
        db.review_batch_member(&member_id).unwrap().unwrap().resolved_model,
        "gemini-4-neon"
    );
    let execution = db.get_execution(&execution_id).unwrap();
    let composed = compose_worker_spawn(
        &db,
        "worker-1",
        &execution,
        &db.get_work_item(&root_id).unwrap(),
        workspace.path(),
        None,
        spawn_opts(),
    )
    .await
    .unwrap();
    assert_eq!(composed.spawn_config.model, "gemini-helium-high");
    assert_eq!(
        db.review_batch_member(&member_id).unwrap().unwrap().resolved_model,
        "gemini-helium"
    );
}

#[test]
fn retry_creates_a_helium_member_from_a_stale_agy_neon_row() {
    let (_dir, db) = open_db();
    let (_root_id, member_id, execution_id) = stale_agy_leaf(&db);
    assert_eq!(
        db.review_batch_member(&member_id).unwrap().unwrap().resolved_model,
        "gemini-4-neon"
    );
    orphan(&db, &execution_id);
    let RetryDeadReviewBatchMember::Retried(retry) = db.retry_dead_review_batch_member(&execution_id).unwrap() else {
        panic!("expected retry");
    };
    let retry_member = db.review_batch_member_for_execution(&retry.id).unwrap().unwrap();
    assert_eq!(retry_member.requested_driver, "agy");
    assert_eq!(retry_member.resolved_model, "gemini-helium");
}
