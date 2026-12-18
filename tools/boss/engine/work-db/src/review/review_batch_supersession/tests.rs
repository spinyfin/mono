use super::*;
use crate::test_support::{create_test_chore_manual, create_test_product};
use crate::{FakePrStateChecker, PrOpenState, ReviewBatchCreateInput, ReviewBatchDispatch};
use boss_protocol::*;
use std::sync::Arc;

const PR: &str = "https://github.com/spinyfin/mono/pull/5195";

fn fixture(head: Option<&str>) -> (WorkDb, ReviewBatchCreateInput, ReviewBatch, Vec<crate::WorkExecution>) {
    let mut checker = FakePrStateChecker::always(PrOpenState::Open);
    if let Some(head) = head {
        checker = checker.with_head_sha(head);
    }
    let db = WorkDb::open_in_memory()
        .unwrap()
        .with_pr_state_checker(Arc::new(checker));
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "Review current head");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'old' WHERE id = ?1",
            params![root.id, PR],
        )
        .unwrap();
    let input = ReviewBatchCreateInput::builder()
        .cycle_root_id(root.id)
        .base_sha("base")
        .target_sha("old")
        .pr_url(PR)
        .pr_number(5195)
        .phase(ReviewBatchPhase::PreMerge)
        .single_reviewer_light(true)
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".into()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Standard)
                .subsystem_buckets(vec!["engine".into()])
                .additions(10)
                .deletions(1)
                .build(),
        )
        .build();
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(input.clone(), "https://github.com/spinyfin/mono")
        .unwrap()
    else {
        panic!("review must be admitted")
    };
    (db, input, batch, executions)
}

#[tokio::test]
async fn parked_batch_resumes_at_new_head_through_durable_admission() {
    let (db, mut input, batch, executions) = fixture(Some("new"));
    db.connect().unwrap().execute(
        "UPDATE pr_review_batches SET quota_parked_reason = 'quota exhausted', quota_parked_until = 9999999999 WHERE id = ?1",
        [&batch.id],
    ).unwrap();
    assert!(
        db.check_review_batch_head_before_start(&executions[0].id)
            .await
            .is_err()
    );
    let retired = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(retired.status, ReviewBatchStatus::Failed);
    assert!(retired.quota_parked_reason.is_none());
    assert_eq!(
        db.get_execution(&executions[0].id).unwrap().status,
        ExecutionStatus::Abandoned
    );
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .iter()
            .any(|row| row.cycle_root_id == batch.cycle_root_id)
    );
    input.target_sha = "new".into();
    let ReviewBatchDispatch::Created {
        batch: replacement,
        executions,
    } = db
        .create_pre_merge_review_batch(input, "https://github.com/spinyfin/mono")
        .unwrap()
    else {
        panic!("new head must be admitted")
    };
    assert_eq!(replacement.target_sha, "new");
    db.check_review_batch_head_before_start(&executions[0].id)
        .await
        .unwrap();
}

#[tokio::test]
async fn unchanged_head_resumes_without_replacement() {
    let (db, _, batch, executions) = fixture(Some("old"));
    db.connect().unwrap().execute(
        "UPDATE pr_review_batches SET quota_parked_reason = 'quota exhausted', quota_parked_until = 1 WHERE id = ?1",
        [&batch.id],
    ).unwrap();
    db.reconcile_review_batches_for_quota().unwrap();
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_none()
    );
    db.check_review_batch_head_before_start(&executions[0].id)
        .await
        .unwrap();
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );
    assert!(!db.get_execution(&executions[0].id).unwrap().status.is_terminal());
    assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
}

#[tokio::test]
async fn disabled_flag_keeps_frozen_target_and_skips_unknown_head_read() {
    let (db, _, batch, executions) = fixture(None);
    db.set_metadata(FLAG, "false").unwrap();
    assert_eq!(
        db.supersede_review_batches_for_head(&batch.cycle_root_id, PR, "new")
            .unwrap(),
        0
    );
    db.check_review_batch_head_before_start(&executions[0].id)
        .await
        .unwrap();
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );
}

#[tokio::test]
async fn unknown_head_does_not_start_or_retire_review() {
    let (db, _, batch, executions) = fixture(None);
    assert!(
        db.check_review_batch_head_before_start(&executions[0].id)
            .await
            .is_err()
    );
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );
}

#[test]
fn head_observation_cancels_running_member_without_approving_new_head() {
    let (db, _, batch, executions) = fixture(Some("new"));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&executions[0].id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET status = 'running' WHERE batch_id = ?1",
            [&batch.id],
        )
        .unwrap();
    db.set_pr_status_observation(&batch.cycle_root_id, "mergeable", None, Some("new"), "100")
        .unwrap();
    assert_eq!(
        db.supersede_review_batches_for_head(&batch.cycle_root_id, PR, "new")
            .unwrap(),
        1
    );
    assert_eq!(
        db.get_execution(&executions[0].id).unwrap().status,
        ExecutionStatus::Abandoned
    );
    db.try_advance_review_batch_quorum(&batch.id).unwrap();
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    let result = submit_clean_verdict(&db, &batch, &executions[0].id);
    assert_eq!(result.proposal.state, ProposalState::Rejected);
    assert_eq!(db.get_task_review_cycle_state(&batch.cycle_root_id).unwrap().1, None);
    assert_eq!(
        db.supersede_review_batches_for_head(&batch.cycle_root_id, PR, "new")
            .unwrap(),
        0
    );
}

fn submit_clean_verdict(db: &WorkDb, batch: &ReviewBatch, execution_id: &str) -> crate::SubmitWorkerProposalOutcome {
    let payload = serde_json::json!({"batch_id": batch.id, "verdict": {
        "batch_id": batch.id, "pr_url": PR, "target_sha": batch.target_sha,
        "phase": "pre_merge", "summary": "Clean", "revision_warranted": false,
        "findings": [], "contradictions": []
    }})
    .to_string();
    db.submit_worker_proposal(crate::SubmitWorkerProposalInput {
        execution_id,
        work_item_id: &batch.cycle_root_id,
        kind: ProposalKind::ReviewVerdict,
        payload_json: &payload,
        idempotency_key: "clean-verdict",
    })
    .unwrap()
    .unwrap()
}

#[test]
fn supersession_retires_a_verdict_waiting_to_apply() {
    let (db, _, batch, executions) = fixture(Some("new"));
    let submitted = submit_clean_verdict(&db, &batch, &executions[0].id);
    assert_eq!(submitted.proposal.state, ProposalState::Proposed);
    db.set_pr_status_observation(&batch.cycle_root_id, "mergeable", None, Some("new"), "100")
        .unwrap();
    db.supersede_review_batches_for_head(&batch.cycle_root_id, PR, "new")
        .unwrap();
    assert_eq!(
        db.worker_proposal(&submitted.proposal.id).unwrap().unwrap().state,
        ProposalState::Superseded
    );
    assert_eq!(db.get_task_review_cycle_state(&batch.cycle_root_id).unwrap().1, None);
}

#[test]
fn an_out_of_order_head_event_cannot_cancel_the_current_batch() {
    let (db, _, batch, _) = fixture(Some("old"));
    assert_eq!(
        db.supersede_review_batches_for_head(&batch.cycle_root_id, PR, "new")
            .unwrap(),
        0
    );
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );
}
