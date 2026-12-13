use super::*;

#[path = "review_focus_tests.rs"]
mod focus;

#[tokio::test]
async fn repeated_review_start_reevaluates_park_without_duplicating_members() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    triggered(request(&state, 42, None, Ok(metadata("head"))).await);
    let existing = batch(&state, &id, "head");
    let members = state.work_db.review_batch_members(&existing.id).unwrap();
    let ids: Vec<_> = members
        .iter()
        .filter_map(|member| member.execution_id.clone())
        .collect();
    state.work_db.set_review_quota_hold(false).unwrap();
    seed_stale_quota_park(&state, &existing.id);
    triggered_with_batch(
        request(&state, 42, None, Ok(metadata("head"))).await,
        Some(&existing),
        &ids,
        true,
    );
    let current = state.work_db.review_batch(&existing.id).unwrap().unwrap();
    assert_eq!(current.quota_parked_reason, None);
    assert_eq!(current.quota_parked_until, None);
    assert_eq!(state.work_db.review_batch_members(&existing.id).unwrap(), members);
    assert!(
        ids.iter()
            .all(|id| state.work_db.get_execution(id).unwrap().dispatch_not_before.is_none())
    );
}

fn seed_stale_quota_park(state: &ServerState, batch_id: &str) {
    let conn = state.work_db.connect().unwrap();
    conn.execute(
        "UPDATE pr_review_batches SET quota_parked_reason='waiting for reviewer driver: claude: quota exhausted',
         quota_parked_until=?2 WHERE id=?1",
        rusqlite::params![batch_id, boss_engine_utils::epoch_time::now_epoch_secs() + 86400],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET dispatch_not_before=?2, dispatch_not_before_source='driver_quota',
         dispatch_wait_reason='waiting for reviewer driver: claude: quota exhausted'
         WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id=?1)",
        rusqlite::params![
            batch_id,
            (boss_engine_utils::epoch_time::now_epoch_secs() + 86400).to_string()
        ],
    )
    .unwrap();
    drop(conn);
}

#[tokio::test]
async fn review_start_reevaluates_only_the_matching_live_post_merge_batch() {
    let (state, _dir) = state();
    let root = seed(&state, "example/repo", 42);
    let mut input = boss_engine_completion::review_batch_input_from_metadata(
        &state.work_db,
        &root,
        "https://github.com/example/repo/pull/42",
        metadata("merge"),
    )
    .unwrap();
    input.phase = ReviewBatchPhase::PostMerge;
    input.merge_sha = Some("merge".into());
    input.classification.profile = boss_protocol::ReviewProfile::Deep;
    let boss_work_db::ReviewBatchDispatch::Created { batch, executions } = state
        .work_db
        .create_post_merge_review_batch(input, "example/repo")
        .unwrap()
    else {
        panic!("expected post-merge batch");
    };
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status='done' WHERE id=?1", [&root])
        .unwrap();
    state.work_db.set_review_quota_hold(false).unwrap();
    seed_stale_quota_park(&state, &batch.id);
    let mut merged = metadata("head");
    merged["state"] = "MERGED".into();
    merged["mergeCommit"] = serde_json::json!({"oid": "another-merge"});
    rejected(request(&state, 42, None, Ok(merged.clone())).await, "PR is MERGED");
    assert!(
        state
            .work_db
            .review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_some()
    );
    merged["mergeCommit"] = serde_json::json!({"oid": "merge"});
    let ids: Vec<_> = executions.iter().map(|execution| execution.id.clone()).collect();
    triggered_with_batch(request(&state, 42, None, Ok(merged)).await, Some(&batch), &ids, true);
    assert_eq!(
        state
            .work_db
            .review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason,
        None
    );
    assert_eq!(state.work_db.review_batches_for_cycle_root(&root).unwrap().len(), 1);
}

use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_protocol::{
    ProposalKind, ReviewBatch, ReviewBatchMemberRole, ReviewBatchPhase, ReviewBatchStatus, WorkExecution,
};
use boss_work_db::{
    CreateExecutionInput, PrOpenState, PrStateChecker, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, ReviewVerdictInput,
    WorkItemPatch,
};

struct OpenPr;
impl PrStateChecker for OpenPr {
    fn check(&self, _: &str) -> anyhow::Result<PrOpenState> {
        Ok(PrOpenState::Open)
    }

    fn inspect(&self, _: &str) -> anyhow::Result<boss_work_db::PrInspect> {
        Ok(boss_work_db::PrInspect {
            open_state: PrOpenState::Open,
            head_sha: Some("head".to_owned()),
            head_ref_name: Some("feature".to_owned()),
        })
    }
}

fn state() -> (Arc<ServerState>, tempfile::TempDir) {
    super::super::tests::test_server_state_with_fakes()
}

fn seed(state: &ServerState, repo: &str, number: i64) -> String {
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, repo, Some(&format!("https://github.com/{repo}")));
    let task = create_test_chore_manual(db, product.id, format!("explicit review {number}"));
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(format!("https://github.com/{repo}/pull/{number}")),
            ..Default::default()
        },
    )
    .unwrap();
    task.id
}

fn metadata(head: &str) -> serde_json::Value {
    serde_json::json!({
        "state": "OPEN", "headRefOid": head, "baseRefOid": "base",
        "files": [{"path": "tools/boss/engine/core/src/lib.rs"}],
        "additions": 0, "deletions": 0
    })
}

async fn request(
    state: &Arc<ServerState>,
    number: i64,
    repo: Option<&str>,
    metadata: anyhow::Result<serde_json::Value>,
) -> FrontendEvent {
    let (shutdown, _rx) = oneshot::channel();
    let sink = Arc::new(SessionSink::new(
        shutdown,
        crate::app::frontend_metrics::test_registry(),
    ));
    let ctx = Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("review-test")
        .request_id("review-request")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    handle_trigger_pr_review_with(
        ctx,
        FrontendRequest::TriggerPrReview {
            pr_number: number,
            repo: repo.map(str::to_owned),
        },
        |_| async move { metadata },
    )
    .await;
    sink.next().await.unwrap().payload
}

fn triggered(event: FrontendEvent) -> WorkExecution {
    match event {
        FrontendEvent::PrReviewTriggered { execution, .. } => execution,
        other => panic!("expected successful review start, got {other:?}"),
    }
}

fn triggered_with_batch(
    event: FrontendEvent,
    expected_batch: Option<&ReviewBatch>,
    expected_execution_ids: &[String],
    expected_active: bool,
) -> WorkExecution {
    let FrontendEvent::PrReviewTriggered {
        execution,
        batch_id,
        batch_generation,
        batch_execution_ids,
        already_active,
        ..
    } = event
    else {
        panic!("expected successful review start, got {event:?}");
    };
    assert_eq!(batch_id.as_deref(), expected_batch.map(|batch| batch.id.as_str()));
    assert_eq!(batch_generation, expected_batch.map(|batch| batch.generation));
    let mut actual = batch_execution_ids;
    let mut expected = expected_execution_ids.to_vec();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
    assert_eq!(already_active, expected_active);
    execution
}

fn rejected(event: FrontendEvent, reason: &str) {
    match event {
        FrontendEvent::WorkError { message } => assert!(message.contains(reason), "{message}"),
        other => panic!("expected review error containing {reason:?}, got {other:?}"),
    }
}

fn batch(state: &ServerState, id: &str, head: &str) -> ReviewBatch {
    state
        .work_db
        .review_batch_for_target(id, ReviewBatchPhase::PreMerge, head)
        .unwrap()
        .unwrap()
}

fn record_review(state: &ServerState, id: &str, head: &str) {
    let db = &state.work_db;
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &db.connect().unwrap(),
        &execution.id,
        id,
        &ReviewVerdictInput {
            head_sha: Some(head.to_owned()),
            findings_count: 0,
            revision_warranted: false,
            gate_outcome: boss_work_db::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET review_cycle = 999, last_reviewed_sha = ?1 WHERE id = ?2",
            rusqlite::params![head, id],
        )
        .unwrap();
}

#[tokio::test]
async fn flag_on_creates_heterogeneous_batch_and_supervisor() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    let event = request(&state, 42, None, Ok(metadata("head"))).await;
    let batch = batch(&state, &id, "head");
    assert_eq!(batch.generation, 1);
    let db = &state.work_db;
    let members = db.review_batch_members(&batch.id).unwrap();
    assert_eq!(members.len(), 2);
    let execution_ids: Vec<_> = members.iter().map(|m| m.execution_id.clone().unwrap()).collect();
    let execution = triggered_with_batch(event, Some(&batch), &execution_ids, false);
    let reused = triggered_with_batch(
        request(&state, 42, None, Ok(metadata("head"))).await,
        Some(&batch),
        &execution_ids,
        true,
    );
    assert_eq!(reused.id, execution.id);

    assert_eq!(
        members.iter().map(|m| m.requested_driver.as_str()).collect::<Vec<_>>(),
        ["claude", "codex"]
    );
    assert!(members.iter().any(|m| m.execution_id.as_deref() == Some(&execution.id)));
    for member in &members {
        assert_eq!(member.created_at, batch.created_at);
        let execution_id = member.execution_id.as_deref().unwrap();
        let leaf = db.get_execution(execution_id).unwrap();
        assert_eq!(leaf.kind, ExecutionKind::PrReview);
        assert_eq!(leaf.status, ExecutionStatus::Ready);
        let payload = serde_json::json!({
            "batch_id": batch.id, "target_sha": "head",
            "report": {"batch_id": batch.id, "pr_url": batch.pr_url, "target_sha": "head",
                "phase": "pre_merge", "summary": "Clean", "coverage": {
                    "files_inspected": [], "files_omitted": [], "limitations": []}, "findings": []}
        })
        .to_string();
        db.submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &id,
            kind: boss_protocol::ProposalKind::ReviewReport,
            payload_json: &payload,
            idempotency_key: execution_id,
        })
        .unwrap()
        .unwrap();
    }
    db.try_advance_review_batch_quorum(&batch.id).unwrap();
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Supervising
    );
    let members = db.review_batch_members(&batch.id).unwrap();
    assert_eq!(members.len(), 3);
    let supervisor = members
        .iter()
        .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
        .unwrap();
    assert_eq!(
        db.get_execution(supervisor.execution_id.as_deref().unwrap())
            .unwrap()
            .status,
        ExecutionStatus::Ready
    );
}

#[tokio::test]
async fn explicit_start_ignores_prior_head_noop_and_cycle_limit() {
    for reviewed_head in ["earlier-head", "head"] {
        let (state, _dir) = state();
        let id = seed(&state, "example/repo", 42);
        record_review(&state, &id, reviewed_head);
        // Zero changed lines and an exhausted cycle count must not suppress an explicit request.
        triggered(request(&state, 42, None, Ok(metadata("head"))).await);
        assert_eq!(
            state
                .work_db
                .review_batch_members(&batch(&state, &id, "head").id)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(state.work_db.get_task_review_cycle_state(&id).unwrap().0, 999);
    }
}

/// Report one finding for every leaf member of `batch`, advance
/// its quorum to `supervising`, then stage and return a high-severity
/// `ReviewVerdict` proposal id from the resulting supervisor member — the
/// same leaf-report-then-supervisor-verdict sequence
/// `flag_on_creates_heterogeneous_batch_and_supervisor` exercises,
/// factored out so a same-head explicit re-review can be driven all the way
/// through verdict application rather than stopping at batch creation.
fn stage_high_severity_supervisor_verdict(db: &WorkDb, id: &str, batch: &ReviewBatch, target_sha: &str) -> String {
    for member in db.review_batch_members(&batch.id).unwrap() {
        let Some(execution_id) = member.execution_id.clone() else {
            continue;
        };
        let payload = serde_json::json!({
            "batch_id": batch.id, "target_sha": target_sha,
            "report": {"batch_id": batch.id, "pr_url": batch.pr_url, "target_sha": target_sha,
                "phase": "pre_merge", "summary": "One defect", "coverage": {
                    "files_inspected": [], "files_omitted": [], "limitations": []},
                "findings": [{"severity": "high", "category": "correctness", "confidence": "high",
                    "file": "src/lib.rs", "title": "Unchecked index", "problem": "p", "impact": "i",
                    "suggested_fix": "f", "static_evidence": "e", "needs_runtime_verification": false}]}
        })
        .to_string();
        db.submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: id,
            kind: ProposalKind::ReviewReport,
            payload_json: &payload,
            idempotency_key: &execution_id,
        })
        .unwrap()
        .unwrap();
    }
    db.try_advance_review_batch_quorum(&batch.id).unwrap();
    let supervisor = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
        .expect("quorum must add a supervisor member");
    let supervisor_execution_id = supervisor.execution_id.clone().unwrap();
    let verdict_payload = format!(
        r#"{{"batch_id":"{batch_id}","verdict":{{"batch_id":"{batch_id}","pr_url":"{pr_url}","target_sha":"{target_sha}","phase":"pre_merge","summary":"One high-severity defect.","revision_warranted":true,"findings":[{{"id":"C1","severity":"high","category":"correctness","confidence":"high","file":"src/lib.rs","title":"Unchecked index","detail":"Out of bounds read.","sources":["claude-1","codex-1"]}}],"contradictions":[]}}}}"#,
        batch_id = batch.id,
        pr_url = batch.pr_url,
        target_sha = target_sha,
    );
    let outcome = db
        .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
            execution_id: &supervisor_execution_id,
            work_item_id: id,
            kind: ProposalKind::ReviewVerdict,
            payload_json: &verdict_payload,
            idempotency_key: &format!("verdict-{}", batch.id),
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome.proposal.state,
        boss_protocol::ProposalState::Proposed,
        "{:?}",
        outcome.proposal
    );
    outcome.proposal.id
}

#[tokio::test]
async fn explicit_generation_two_verdict_materialises_findings_instead_of_dropping_them_as_duplicate() {
    let (state, _dir) = state();
    let db = &state.work_db;
    let id = seed(&state, "example/repo", 42);
    // A completed generation-1 batch has already stamped `last_reviewed_sha`
    // at "head" — the exact SHA-only condition that, before the
    // `batch.explicit` exemption, made the verdict applier treat any later
    // verdict at the same SHA as a `dropped_duplicate_head` replay.
    triggered(request(&state, 42, None, Ok(metadata("head"))).await);
    let first = batch(&state, &id, "head");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
            [&id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET status = 'reported' WHERE batch_id = ?1",
            [&first.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'completed', completed_at = '123' WHERE id = ?1",
            [&first.id],
        )
        .unwrap();
    record_review(&state, &id, "head");
    assert_eq!(db.get_task_review_cycle_state(&id).unwrap().1.as_deref(), Some("head"));

    // An explicit re-review of that same head mints generation 2.
    triggered(request(&state, 42, None, Ok(metadata("head"))).await);
    let second = batch(&state, &id, "head");
    assert_eq!(second.generation, 2);
    assert!(
        second.explicit,
        "an explicit `review start` admission must persist `explicit = true`"
    );

    let proposal_id = stage_high_severity_supervisor_verdict(db, &id, &second, "head");
    let stats = boss_engine_runtime::test_support::apply_pending_review_verdicts(db, &OpenPr).unwrap();
    assert_eq!(stats.applied, 1);
    assert_eq!(
        stats.created_work, 1,
        "a high-severity finding on an explicit same-head re-review must materialise remediation, \
         not be dropped as a duplicate head"
    );
    let verdict = db
        .latest_review_verdict(&id)
        .unwrap()
        .expect("apply must record the verdict");
    assert_eq!(verdict.gate_outcome, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS);
    let revision_task_id = verdict
        .revision_task_id
        .clone()
        .expect("a high-severity finding must produce a revision task id");

    // Replaying the identical applied proposal must not duplicate the
    // revision it already materialised.
    boss_engine_runtime::test_support::apply_review_verdict(db, &proposal_id, &OpenPr).unwrap();
    let verdict_after_replay = db.latest_review_verdict(&id).unwrap().unwrap();
    assert_eq!(
        verdict_after_replay.revision_task_id.as_deref(),
        Some(revision_task_id.as_str())
    );
    assert_eq!(
        db.review_batches_for_cycle_root(&id).unwrap().len(),
        2,
        "replaying the applied proposal must not mint a second batch or revision"
    );
}

#[tokio::test]
async fn completed_head_gets_new_generation_but_automatic_and_live_replays_do_not() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    let first_execution = triggered(request(&state, 42, None, Ok(metadata("head"))).await);
    let first = batch(&state, &id, "head");
    assert_eq!(
        triggered(request(&state, 42, None, Ok(metadata("head"))).await).id,
        first_execution.id
    );
    let db = &state.work_db;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
            [&id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET status = 'reported' WHERE batch_id = ?1",
            [&first.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'completed', completed_at = '123' WHERE id = ?1",
            [&first.id],
        )
        .unwrap();
    record_review(&state, &id, "head");
    let old_batch = db.review_batch(&first.id).unwrap().unwrap();
    let old_members = db.review_batch_members(&first.id).unwrap();
    let old_executions: Vec<_> = old_members
        .iter()
        .map(|m| db.get_execution(m.execution_id.as_deref().unwrap()).unwrap())
        .collect();
    let input =
        boss_engine_completion::review_batch_input_from_metadata(db, &id, &first.pr_url, metadata("head")).unwrap();
    // The exact shared admission used by the automatic post-push enqueuer stays idempotent even after completion.
    match db
        .create_pre_merge_review_batch_for_pool(input.clone(), "https://github.com/example/repo", 16)
        .unwrap()
    {
        boss_work_db::ReviewBatchDispatch::ExistingBatch { batch, .. } => assert_eq!(batch, old_batch),
        other => panic!("automatic start must reuse a completed batch: {other:?}"),
    }
    triggered(request(&state, 42, None, Ok(metadata("head"))).await);
    let second = batch(&state, &id, "head");
    assert_ne!(second.id, first.id);
    assert_eq!(second.generation, 2);
    assert_eq!(db.review_batch_members(&second.id).unwrap().len(), 2);
    assert_eq!(db.review_batch(&first.id).unwrap().unwrap(), old_batch);
    assert_eq!(db.review_batch_members(&first.id).unwrap(), old_members);
    for before in old_executions {
        assert_eq!(
            serde_json::to_value(db.get_execution(&before.id).unwrap()).unwrap(),
            serde_json::to_value(before).unwrap()
        );
    }
    match db
        .create_pre_merge_review_batch_for_pool(input, "https://github.com/example/repo", 16)
        .unwrap()
    {
        boss_work_db::ReviewBatchDispatch::ExistingBatch { batch, .. } => assert_eq!(batch, second),
        other => panic!("automatic start must reuse the latest generation: {other:?}"),
    }
    assert_eq!(db.review_batches_for_cycle_root(&id).unwrap().len(), 2);
}

/// An explicit retry after a failed batch creates the next generation while
/// leaving the prior batch and its members intact.
#[tokio::test]
async fn failed_head_also_gets_a_new_generation_on_explicit_retry() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    triggered(request(&state, 42, None, Ok(metadata("head"))).await);
    let first = batch(&state, &id, "head");
    let db = &state.work_db;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET status = 'failed' WHERE batch_id = ?1",
            [&first.id],
        )
        .unwrap();
    // Model a failed batch whose member executions have finished tearing down.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed'
             WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)",
            [&first.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'failed', completed_at = '123' WHERE id = ?1",
            [&first.id],
        )
        .unwrap();
    let failed_batch = db.review_batch(&first.id).unwrap().unwrap();
    let failed_members = db.review_batch_members(&first.id).unwrap();

    triggered(request(&state, 42, None, Ok(metadata("head"))).await);
    let second = batch(&state, &id, "head");
    assert_ne!(second.id, first.id);
    assert_eq!(second.generation, 2);
    assert!(second.explicit);
    let second_members = db.review_batch_members(&second.id).unwrap();
    assert_eq!(second_members.len(), 2);
    assert_eq!(
        second_members
            .iter()
            .map(|m| m.requested_driver.as_str())
            .collect::<Vec<_>>(),
        ["claude", "codex"]
    );

    // The failed batch and its members must survive untouched.
    assert_eq!(db.review_batch(&first.id).unwrap().unwrap(), failed_batch);
    assert_eq!(db.review_batch_members(&first.id).unwrap(), failed_members);
    assert_eq!(db.review_batches_for_cycle_root(&id).unwrap().len(), 2);
}

#[tokio::test]
async fn capacity_failure_returns_work_error_without_any_execution() {
    let (state, _dir) = state();
    // The shared fixture configures one physical slot; admission reserves at
    // least four units so even a small pool can schedule a complete batch.
    let capacity = i64::from(state.review_pool_size).max(4);
    for number in 1..=capacity / 4 {
        seed(&state, "example/repo", number);
        triggered(request(&state, number, None, Ok(metadata("head"))).await);
    }
    assert_eq!(state.work_db.review_pool_reserved_units().unwrap().0, capacity);
    let id = seed(&state, "example/repo", 42);
    rejected(
        request(&state, 42, None, Ok(metadata("head"))).await,
        "reservation capacity exhausted",
    );
    assert!(state.work_db.review_batches_for_cycle_root(&id).unwrap().is_empty());
    assert!(state.work_db.list_executions(Some(&id)).unwrap().is_empty());
}

#[tokio::test]
async fn missing_metadata_and_closed_pr_never_fall_back() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    rejected(
        request(&state, 42, None, Err(anyhow::anyhow!("GitHub unavailable"))).await,
        "PR metadata unavailable: GitHub unavailable",
    );
    let mut closed = metadata("head");
    closed["state"] = "CLOSED".into();
    rejected(request(&state, 42, None, Ok(closed)).await, "PR is CLOSED");
    rejected(
        request(&state, 42, None, Ok(metadata(""))).await,
        "omitted immutable base or head SHA",
    );
    assert!(state.work_db.list_executions(Some(&id)).unwrap().is_empty());
    assert!(state.work_db.review_batches_for_cycle_root(&id).unwrap().is_empty());
}

#[tokio::test]
async fn parking_during_metadata_fetch_prevents_review_admission() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    let db = &state.work_db;
    let result = boss_engine_completion::review_admission::admit_review(
        db,
        &id,
        Some("https://github.com/example/repo/pull/42"),
        16,
        |_| async {
            db.park_work_item_as_actor(&id, true, None, "human").unwrap();
            Ok(metadata("head"))
        },
    )
    .await;
    let Err(error) = result else {
        panic!("parking must refuse admission")
    };
    assert!(error.to_string().contains("parked"), "{error}");
    assert!(db.list_executions(Some(&id)).unwrap().is_empty());
    assert!(db.review_batches_for_cycle_root(&id).unwrap().is_empty());
}

/// An explicit review does not override a park: a parked row is skipped by
/// every automatic path, so a reviewer started here would only strand. The
/// refusal names the way back, and the same request works once un-parked.
#[tokio::test]
async fn a_parked_row_refuses_an_explicit_review_until_it_is_unparked() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    state
        .work_db
        .park_work_item_as_actor(&id, true, Some("not now"), "human")
        .unwrap();

    rejected(request(&state, 42, None, Ok(metadata("head"))).await, "unpark");
    assert!(state.work_db.list_executions(Some(&id)).unwrap().is_empty());
    assert!(state.work_db.review_batches_for_cycle_root(&id).unwrap().is_empty());

    state
        .work_db
        .park_work_item_as_actor(&id, false, None, "human")
        .unwrap();
    triggered(request(&state, 42, None, Ok(metadata("head"))).await);
}

#[tokio::test]
async fn active_legacy_reviewer_rejects_batch_review_start() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    let execution = state.work_db.request_pr_review(&id, &OpenPr).unwrap();
    assert_eq!(execution.kind, ExecutionKind::PrReview);
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert_eq!(state.work_db.list_executions(Some(&id)).unwrap().len(), 1);
    assert!(state.work_db.review_batches_for_cycle_root(&id).unwrap().is_empty());
    assert!(
        state
            .work_db
            .review_batch_member_for_execution(&execution.id)
            .unwrap()
            .is_none()
    );
    rejected(request(&state, 42, None, Ok(metadata("head"))).await, "legacy reviewer");
    assert_eq!(state.work_db.list_executions(Some(&id)).unwrap().len(), 1);
}

#[tokio::test]
async fn repo_substring_disambiguates_identical_pr_numbers() {
    let (state, _dir) = state();
    let first = seed(&state, "example/first", 42);
    let second = seed(&state, "example/second", 42);
    rejected(
        request(&state, 42, None, Ok(metadata("head"))).await,
        "ambiguous across 2 repos (https://github.com/example/first/pull/42, https://github.com/example/second/pull/42)",
    );
    let execution = triggered(request(&state, 42, Some("second"), Ok(metadata("head"))).await);
    assert_eq!(execution.work_item_id, second);
    assert!(state.work_db.review_batches_for_cycle_root(&first).unwrap().is_empty());
    assert_eq!(state.work_db.review_batches_for_cycle_root(&second).unwrap().len(), 1);
}

#[tokio::test]
async fn pr_shared_by_task_and_revision_resolves_to_cycle_root() {
    let (state, _dir) = state();
    let root = seed(&state, "example/repo", 42);
    let pr_url = "https://github.com/example/repo/pull/42";
    {
        let conn = state.work_db.connect().unwrap();
        let product_id: String = conn
            .query_row("SELECT product_id FROM tasks WHERE id = ?1", [&root], |row| row.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, product_id, kind, name, description, status, pr_url, \
             created_at, updated_at, parent_task_id) \
             VALUES ('rev-shared', ?1, 'revision', 'review finding', '', 'active', ?2, \
             '2026-01-01', '2026-01-01', ?3)",
            rusqlite::params![product_id, pr_url, root],
        )
        .unwrap();
    }
    let execution = triggered(request(&state, 42, Some("example/repo"), Ok(metadata("head"))).await);
    assert_eq!(execution.work_item_id, root);
    assert_eq!(state.work_db.review_batches_for_cycle_root(&root).unwrap().len(), 1);
}

#[tokio::test]
async fn terminal_batch_with_unsettled_member_rejects_next_generation() {
    for status in ["completed", "failed"] {
        let (state, _dir) = state();
        let id = seed(&state, "example/repo", 42);
        let execution = triggered(request(&state, 42, None, Ok(metadata("head"))).await);
        let first = batch(&state, &id, "head");
        let db = &state.work_db;
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
                [&id],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE pr_review_batches SET status = ?1 WHERE id = ?2",
                [status, &first.id],
            )
            .unwrap();
        }
        rejected(
            request(&state, 42, None, Ok(metadata("head"))).await,
            &format!(
                "still owns unsettled execution {} (ready); the prior batch's reviewer is still tearing down; retry once it settles",
                execution.id
            ),
        );
        assert_eq!(db.review_batches_for_cycle_root(&id).unwrap().len(), 1);
        assert_eq!(db.review_batch_members(&first.id).unwrap().len(), 2);
    }
}

#[tokio::test]
async fn explicit_admission_returns_the_persisted_batch() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    let db = &state.work_db;
    let input = boss_engine_completion::review_batch_input_from_metadata(
        db,
        &id,
        "https://github.com/example/repo/pull/42",
        metadata("head"),
    )
    .unwrap();
    let boss_work_db::ReviewBatchDispatch::Created { batch, .. } =
        db.request_pre_merge_review_batch_for_pool(input, 16).unwrap()
    else {
        panic!("explicit admission must create a batch");
    };
    assert!(batch.explicit);
    assert_eq!(batch, db.review_batch(&batch.id).unwrap().unwrap());
}

#[tokio::test]
async fn member_insert_failure_rolls_back_batch_and_all_executions() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    // Fail the second member insert, after all three executions, the batch,
    // and its first member have been inserted into the transaction.
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_codex_review_member BEFORE INSERT ON pr_review_batch_members
         WHEN NEW.requested_driver = 'codex'
         BEGIN SELECT RAISE(ABORT, 'injected member insert failure'); END;",
        )
        .unwrap();
    rejected(
        request(&state, 42, None, Ok(metadata("head"))).await,
        "injected member insert failure",
    );
    assert!(state.work_db.list_executions(Some(&id)).unwrap().is_empty());
    assert!(state.work_db.review_batches_for_cycle_root(&id).unwrap().is_empty());
    let members: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM pr_review_batch_members", [], |row| row.get(0))
        .unwrap();
    assert_eq!(members, 0);
    assert_eq!(state.work_db.review_pool_reserved_units().unwrap().0, 0);
    let mut focus = boss_protocol::DispatchFocus::default();
    focus.insert(boss_protocol::DispatchFocusTargetKind::Project, "proj_elsewhere".into());
    assert!(!state.work_db.work_item_in_dispatch_focus(&id, &focus).unwrap());

    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_codex_review_member")
        .unwrap();
    triggered(request(&state, 42, None, Ok(metadata("head"))).await);
    assert_eq!(batch(&state, &id, "head").generation, 1);
    assert_eq!(state.work_db.list_executions(Some(&id)).unwrap().len(), 2);
}

/// Starting review with an active merge request admits the current head and
/// preserves the existing merge decision while reviewers advance the gate.
#[tokio::test]
async fn explicit_review_advances_an_unreviewed_head_with_an_active_merge_intent() {
    let (state, _dir) = state();
    let id = seed(&state, "example/repo", 42);
    let pr = "https://github.com/example/repo/pull/42";
    let intent = state
        .work_db
        .record_merge_intent(&id, pr, Some("approved-head"))
        .unwrap();
    assert!(
        state
            .work_db
            .review_batch_for_target(&id, ReviewBatchPhase::PreMerge, "conflict-fixed-head")
            .unwrap()
            .is_none()
    );
    let execution = triggered(request(&state, 42, Some("example/repo"), Ok(metadata("conflict-fixed-head"))).await);
    let batch = batch(&state, &id, "conflict-fixed-head");
    assert_eq!(batch.target_sha, "conflict-fixed-head");
    assert!(
        state
            .work_db
            .review_batch_members(&batch.id)
            .unwrap()
            .iter()
            .any(|member| member.execution_id.as_deref() == Some(execution.id.as_str()))
    );
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert_eq!(
        state.work_db.active_merge_intent(&id, pr).unwrap().unwrap().id,
        intent.id
    );
}
