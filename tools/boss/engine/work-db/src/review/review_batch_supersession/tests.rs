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
    assert!(matches!(
        db.check_review_batch_head_before_start(&executions[0].id, true)
            .await
            .unwrap(),
        ReviewHeadCheck::Retired { .. }
    ));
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
    assert_eq!(
        db.check_review_batch_head_before_start(&executions[0].id, true)
            .await
            .unwrap(),
        ReviewHeadCheck::Proceed
    );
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
    assert_eq!(
        db.check_review_batch_head_before_start(&executions[0].id, true)
            .await
            .unwrap(),
        ReviewHeadCheck::Proceed
    );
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
    assert_eq!(
        db.check_review_batch_head_before_start(&executions[0].id, true)
            .await
            .unwrap(),
        ReviewHeadCheck::Proceed
    );
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );
}

#[tokio::test]
async fn unknown_head_does_not_start_or_retire_review() {
    let (db, _, batch, executions) = fixture(None);
    assert!(
        db.check_review_batch_head_before_start(&executions[0].id, true)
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

#[tokio::test]
async fn closed_or_merged_pr_retires_batch_through_ended_pr_lifecycle() {
    for open_state in [PrOpenState::ClosedUnmerged, PrOpenState::Merged] {
        let db = WorkDb::open_in_memory()
            .unwrap()
            .with_pr_state_checker(Arc::new(FakePrStateChecker::always(open_state)));
        let product = create_test_product(&db);
        let root = create_test_chore_manual(&db, &product.id, "Closed PR review");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'old' WHERE id = ?1",
                params![root.id, PR],
            )
            .unwrap();
        let input = ReviewBatchCreateInput::builder()
            .cycle_root_id(&root.id)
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
            .create_pre_merge_review_batch(input, "https://github.com/spinyfin/mono")
            .unwrap()
        else {
            panic!("review must be admitted");
        };
        assert!(matches!(
            db.check_review_batch_head_before_start(&executions[0].id, true)
                .await
                .unwrap(),
            ReviewHeadCheck::Retired { .. }
        ));
        assert_eq!(
            db.review_batch(&batch.id).unwrap().unwrap().status,
            ReviewBatchStatus::Failed
        );
        assert_eq!(
            db.get_execution(&executions[0].id).unwrap().status,
            ExecutionStatus::Abandoned
        );
        assert!(
            db.list_attention_items_for_work_item(&root.id)
                .unwrap()
                .into_iter()
                .all(|item| item.kind != crate::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND),
            "ended PR must not file queued-admission attention"
        );
        let reason_code: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT reason_code FROM task_status_audit
                 WHERE work_item_id = ?1 AND property = 'execution_abandoned'
                 ORDER BY id DESC LIMIT 1",
                [&root.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason_code, "review_batch_pr_ended");
    }
}

#[test]
fn supersession_closes_active_work_runs_and_releases_host_capacity() {
    let (db, _, batch, executions) = fixture(Some("new"));
    let exec_id = &executions[0].id;
    let (_, run) = db
        .start_execution_run_on_host_with_tmux_hosting(
            exec_id,
            "worker-1",
            "repo-1",
            "lease-1",
            "ws-1",
            "/tmp/ws-1",
            "remote-host-1",
            false,
        )
        .unwrap();
    assert_eq!(
        db.active_runs_per_host().unwrap().get("remote-host-1").copied(),
        Some(1)
    );

    db.set_pr_status_observation(&batch.cycle_root_id, "mergeable", None, Some("new"), "100")
        .unwrap();
    assert_eq!(
        db.supersede_review_batches_for_head(&batch.cycle_root_id, PR, "new")
            .unwrap(),
        1
    );

    assert_eq!(db.active_runs_per_host().unwrap().get("remote-host-1").copied(), None);
    let runs = db.list_runs(exec_id).unwrap();
    let updated = runs.iter().find(|r| r.id == run.id).expect("run row must exist");
    assert_eq!(updated.status, "cancelled");
    assert!(updated.finished_at.is_some());
}

#[test]
fn superseding_unstarted_parked_member_does_not_raise_auto_stop_notice() {
    let (db, _, batch, _executions) = fixture(Some("new"));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET quota_parked_reason = 'quota exhausted', quota_parked_until = 9999999999 WHERE id = ?1",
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
    let item = db.get_work_item(&batch.cycle_root_id).unwrap();
    let notice = match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t.auto_stop_notice,
        _ => None,
    };
    assert!(
        notice.is_none(),
        "benign review supersession must not raise an auto-stop notice while replacement admission waits"
    );
}

fn create_held_revision(db: &WorkDb, product_id: &str, root_id: &str, name: &str, awaited_head: &str) -> String {
    let rev = create_test_chore_manual(db, product_id, name);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active', pr_url = ?3 WHERE id = ?1",
            params![rev.id, root_id, PR],
        )
        .unwrap();
    let exec = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(&rev.id)
                .kind(ExecutionKind::RevisionImplementation)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', revision_stop_contributed_head = ?2 WHERE id = ?1",
            params![exec.id, awaited_head],
        )
        .unwrap();
    rev.id
}

#[test]
fn supersession_skips_deleted_producer_without_rolling_back_batch_retirement() {
    let db = WorkDb::open_in_memory().unwrap().with_pr_state_checker(Arc::new(
        FakePrStateChecker::always(PrOpenState::Open).with_head_sha("new"),
    ));
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "Root with deleted producer");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'old' WHERE id = ?1",
            params![root.id, PR],
        )
        .unwrap();
    let producer = create_held_revision(&db, &product.id, &root.id, "Deleted producer", "old");
    let input = ReviewBatchCreateInput::builder()
        .cycle_root_id(&root.id)
        .legacy_task_id(&producer)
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
        .create_pre_merge_review_batch(input, "https://github.com/spinyfin/mono")
        .unwrap()
    else {
        panic!("review must be admitted");
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET deleted_at = '2026-12-18T00:00:00Z' WHERE id = ?1",
            [&producer],
        )
        .unwrap();

    db.set_pr_status_observation(&root.id, "mergeable", None, Some("new"), "100")
        .unwrap();
    assert_eq!(db.supersede_review_batches_for_head(&root.id, PR, "new").unwrap(), 1);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    assert_eq!(
        db.get_execution(&executions[0].id).unwrap().status,
        ExecutionStatus::Abandoned
    );
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .iter()
            .any(|row| row.cycle_root_id == root.id)
    );
}

#[test]
fn supersession_transfers_all_held_revisions_including_root_admitted_batch() {
    let (db, _, batch, _) = fixture(Some("new"));
    assert!(batch.producing_work_item_id.is_none(), "fixture batch is root-admitted");
    let root_item = db.get_work_item(&batch.cycle_root_id).unwrap();
    let product_id = root_item.product_id().to_owned();
    let rev_a = create_held_revision(&db, &product_id, &batch.cycle_root_id, "Held rev A", "old");
    let rev_b = create_held_revision(&db, &product_id, &batch.cycle_root_id, "Held rev B", "old");

    db.set_pr_status_observation(&batch.cycle_root_id, "mergeable", None, Some("new"), "100")
        .unwrap();
    assert_eq!(
        db.supersede_review_batches_for_head(&batch.cycle_root_id, PR, "new")
            .unwrap(),
        1
    );

    for rev_id in [&rev_a, &rev_b] {
        let awaited: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT revision_stop_contributed_head FROM work_executions
                 WHERE work_item_id = ?1 AND kind = 'revision_implementation'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [rev_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            awaited.as_deref(),
            Some("new"),
            "revision {rev_id} must transfer to new head"
        );
        let open_deferred = db
            .list_attention_items_for_work_item(rev_id)
            .unwrap()
            .into_iter()
            .any(|item| item.kind == crate::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND && item.status == "open");
        assert!(open_deferred, "revision {rev_id} must carry queued-admission attention");
    }
}
