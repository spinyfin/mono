//! Recovery-sweep regression for native Antigravity transcripts: the rows
//! on disk are the raw `ERROR_MESSAGE` dialect, not the canonical shape the
//! shared extractors read, so the sweep has to normalise through the
//! execution's driver before classifying.

use super::*;

const RAW_QUOTA_ROW: &str = r#"{"step_index":7,"source":"MODEL","type":"ERROR_MESSAGE","status":"ERROR","error":"You have exhausted your quota on this model."}"#;

async fn quota_sweep(prior_attempts: i64) {
    let (dir, db) = open_db();
    let product_id = create_product(&db);
    db.update_work_item(
        &product_id,
        crate::work::WorkItemPatch {
            default_driver: Some("agy".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let transcript = write_transcript(&dir, "t.jsonl", &[RAW_QUOTA_ROW]);
    let db = Arc::new(db);
    let exec_id = create_running_execution(&db, &work_item_id, &transcript, prior_attempts);
    assert_eq!(db.get_execution_driver_slug(&exec_id).unwrap().as_deref(), Some("agy"));

    let live = Arc::new(LiveWorkerStateRegistry::new());
    let coordinator = make_coordinator(db.clone(), 2);
    let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
    let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
    register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

    let nudger = RecordingNudger::new();
    let (outcome, sink, _reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut HashSet::new()).await;

    assert_eq!(
        outcome.escalated, 0,
        "quota must reroute without escalation: {outcome:?}"
    );
    assert_eq!(outcome.resumed, 1);
    assert_eq!(outcome.nudged, 0);
    assert!(nudger.nudged_ids().await.is_empty(), "no nudge into a quota wall");
    assert!(db.list_attention_items_for_work_item(&work_item_id).unwrap().is_empty());
    assert_eq!(
        db.get_execution(&exec_id).unwrap().transient_failure_count,
        prior_attempts
    );
    assert!(db.list_driver_exhaustion().unwrap().contains_key("agy"));
    let events = sink.events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].details["class"], "provider_limit");
}

#[tokio::test]
async fn raw_agy_quota_row_requeues_at_zero_prior_attempts() {
    quota_sweep(0).await;
}

#[tokio::test]
async fn raw_agy_quota_row_requeues_at_positive_prior_attempts() {
    quota_sweep(2).await;
}

const RAW_TOOL_CALL_ROW: &str = r#"{"step_index":8,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo recovered"}}]}"#;
const RAW_TOOL_RESULT_ROW: &str = r#"{"step_index":9,"source":"MODEL","type":"GENERIC","status":"DONE","content":"Command exited with code 0.\n\nCommand output:\nrecovered"}"#;

async fn agy_sweep(lines: &[&str], prior_attempts: i64) -> (TransientRecoveryOutcome, usize, Vec<String>, Vec<String>) {
    let (dir, db) = open_db();
    let product_id = create_product(&db);
    db.update_work_item(
        &product_id,
        crate::work::WorkItemPatch {
            default_driver: Some("agy".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let transcript = write_transcript(&dir, "t.jsonl", lines);
    let db = Arc::new(db);
    let exec_id = create_running_execution(&db, &work_item_id, &transcript, prior_attempts);
    assert_eq!(db.get_execution_driver_slug(&exec_id).unwrap().as_deref(), Some("agy"));

    let live = Arc::new(LiveWorkerStateRegistry::new());
    let coordinator = make_coordinator(db.clone(), 2);
    let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
    let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
    register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

    let nudger = RecordingNudger::new();
    let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut HashSet::new()).await;
    let nudged = nudger.nudged_ids().await;
    let attention = db.list_attention_items_for_work_item(&work_item_id).unwrap().len();
    (outcome, attention, nudged, reaped)
}

#[tokio::test]
async fn raw_agy_quota_then_tool_only_progress_is_left_alone() {
    let (outcome, attention, nudged, reaped) =
        agy_sweep(&[RAW_QUOTA_ROW, RAW_TOOL_CALL_ROW, RAW_TOOL_RESULT_ROW], 0).await;
    assert_eq!(
        outcome.escalated, 0,
        "recovered tool-only work must not escalate: {outcome:?}"
    );
    assert_eq!(outcome.resumed, 0);
    assert_eq!(outcome.nudged, 0);
    assert_eq!(outcome.no_error_skipped, 1);
    assert_eq!(attention, 0, "stale quota must not raise attention after tool progress");
    assert!(nudged.is_empty());
    assert!(reaped.is_empty());
}

#[tokio::test]
async fn raw_agy_tool_only_tail_is_activity_on_positive_retry() {
    let (outcome, attention, nudged, reaped) = agy_sweep(&[RAW_TOOL_CALL_ROW, RAW_TOOL_RESULT_ROW], 2).await;
    assert_eq!(outcome.escalated, 0, "tool-only tail must not look inert: {outcome:?}");
    assert_eq!(outcome.resumed, 0);
    assert_eq!(outcome.nudged, 0);
    assert_eq!(outcome.no_error_skipped, 1);
    assert_eq!(attention, 0);
    assert!(nudged.is_empty());
    assert!(reaped.is_empty());
}

fn review_batch_input(cycle_root_id: &str) -> crate::work::ReviewBatchCreateInput {
    crate::work::ReviewBatchCreateInput::builder()
        .cycle_root_id(cycle_root_id)
        .base_sha("base-sha")
        .classification(
            boss_protocol::ReviewClassification::builder()
                .changed_files(vec!["tools/boss/engine/work-db/src/driver_exhaustion.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                .profile(boss_protocol::ReviewProfile::Light)
                .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                .additions(8)
                .deletions(1)
                .build(),
        )
        .phase(boss_protocol::ReviewBatchPhase::PreMerge)
        .pr_number(42)
        .pr_url("https://github.com/example/repo/pull/42")
        .target_sha("head-sha")
        .build()
}

#[tokio::test]
async fn quota_batch_member_is_orphaned_without_counting_a_resume() {
    let (dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "review quota");
    let crate::work::ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(review_batch_input(&root), "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected a batch")
    };
    let member = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.requested_driver == "claude")
        .unwrap();
    let exec_id = member.execution_id.unwrap();
    let transcript = write_transcript(&dir, "batch.jsonl", &[QUOTA_LINE]);
    db.start_execution_run_on_host(
        &exec_id,
        "worker-1",
        "repo-1",
        "lease-1",
        "mono-agent-007",
        "/tmp/mono-agent-007",
        "local",
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&exec_id, &transcript).unwrap();
    db.force_started_at_for_test(&exec_id, boss_engine_utils::epoch_time::now_epoch_secs() - 600)
        .unwrap();
    let db = Arc::new(db);
    let live = Arc::new(LiveWorkerStateRegistry::new());
    let coordinator = make_coordinator(db.clone(), 2);
    let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
    let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
    register_idle_slot(&live, slot_id, &exec_id, &root);
    let execution_count = db.list_executions(Some(&root)).unwrap().len();
    let nudger = RecordingNudger::new();
    let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut HashSet::new()).await;
    assert_eq!(outcome.resumed, 0);
    assert_eq!(outcome.escalated, 0);
    assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Orphaned);
    assert_eq!(db.list_executions(Some(&root)).unwrap().len(), execution_count);
    assert_eq!(reaped, vec![exec_id]);
    let events = sink.events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].details["action"], "orphaned_for_role_recovery");
}
