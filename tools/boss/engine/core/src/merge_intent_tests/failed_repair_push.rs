use super::*;

struct FailedRepairSetup {
    attempt_id: String,
    revision: Task,
    execution: WorkExecution,
}

fn setup_failed_ci_repair(f: &Fixture, proven_push: bool) -> FailedRepairSetup {
    let attempt_id = ci_attempt(f, APPROVED);
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{attempt_id}"));
    f.db.set_ci_remediation_revision_task_id(&attempt_id, &revision.id)
        .unwrap();
    let execution = f.start_running(&revision);
    f.db.set_execution_pr_head_before(&execution.id, APPROVED).unwrap();

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if proven_push {
        f.db.record_verified_execution_ref_update(&execution.id, PR, APPROVED, FIXED)
            .unwrap()
            .expect("verified push recorded");
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE execution_verified_pushes SET recorded_at = ?2 WHERE execution_id = ?1",
                rusqlite::params![&execution.id, now + 5],
            )
            .unwrap();
    } else {
        // Record only the unverified execution head field so `RunNotCompleted`
        // is tested directly without proven push evidence.
        f.db.record_execution_pr_head_after(&execution.id, FIXED).unwrap();
    }
    f.db.mark_ci_remediation_failed(&attempt_id, "worker_failed")
        .unwrap()
        .unwrap();
    f.db.record_worker_failure(&execution.id, "repair run later marked failed")
        .unwrap();
    FailedRepairSetup {
        attempt_id,
        revision,
        execution,
    }
}

fn mark_head_reviewed_with_findings(f: &Fixture, head_sha: &str) {
    let reviewer =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&f.candidate.work_item_id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&reviewer.id],
    )
    .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &conn,
        &reviewer.id,
        &f.candidate.work_item_id,
        &ReviewVerdictInput {
            head_sha: Some(head_sha.to_owned()),
            findings_count: 1,
            revision_warranted: true,
            gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn failed_repair_run_with_proven_push_passing_ci_and_clean_review_continues_request() {
    let f = fixture(APPROVED);
    let intent = f.request_accepted(APPROVED);
    f.attempt_ended();
    let setup = setup_failed_ci_repair(&f, true);
    assert!(!setup.attempt_id.is_empty());
    assert_eq!(
        f.db.get_execution(&setup.execution.id).unwrap().status,
        ExecutionStatus::Failed
    );

    f.probe(FIXED, "success");
    assert!(f.db.merge_intent_repaired_head(&intent, FIXED).unwrap());

    f.settle().await;
    assert_eq!(
        f.github.merges(),
        [FIXED],
        "a failed repair run with durable push proof, green CI, and clean AI review must continue the merge request"
    );
    assert!(
        f.standing().is_some(),
        "the standing merge request must remain active after re-requesting merge on FIXED"
    );
}

#[tokio::test]
async fn failed_repair_run_with_proven_push_and_failing_ci_does_not_continue() {
    for ci_state in ["failure", "pending"] {
        let f = fixture(APPROVED);
        let _intent = f.request_accepted(APPROVED);
        f.attempt_ended();
        let _setup = setup_failed_ci_repair(&f, true);

        f.observe(FIXED, ci_state);
        f.mark_head_reviewed_clean(FIXED);
        f.settle().await;

        assert!(
            f.github.merges().is_empty(),
            "CI state `{ci_state}` on the repaired head must block merging"
        );
    }
}

#[tokio::test]
async fn failed_repair_run_with_proven_push_and_review_findings_does_not_continue() {
    let f = fixture(APPROVED);
    let _intent = f.request_accepted(APPROVED);
    f.attempt_ended();
    let _setup = setup_failed_ci_repair(&f, true);

    f.observe(FIXED, "success");
    mark_head_reviewed_with_findings(&f, FIXED);
    f.settle().await;

    assert!(
        f.github.merges().is_empty(),
        "AI review findings on the repaired head must prevent merging"
    );
}

#[tokio::test]
async fn failed_repair_run_without_proven_push_ends_request_and_logs_run_details() {
    let log = TraceLog::default();
    let _guard = log.install();

    let f = fixture(APPROVED);
    let _intent = f.request_accepted(APPROVED);
    f.attempt_ended();
    let setup = setup_failed_ci_repair(&f, false);

    f.probe(FIXED, "success");
    f.settle().await;

    assert!(f.github.merges().is_empty());
    assert!(
        f.standing().is_none(),
        "unproven push from a failed run must end the request"
    );
    let ended = f.on_card().expect("ended intent stays on the card");
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        ended.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert!(
        ended
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("did not finish successfully")),
        "unexpected detail: {:?}",
        ended.detail
    );
    assert!(
        log.has(&[
            "merge intent: no automatic fix accounts for the PR head",
            &setup.execution.id,
            "failed",
            "run_not_completed",
        ]),
        "broken-chain log must include run_id, status, and missing record"
    );
}

#[tokio::test]
async fn person_push_after_verified_failed_repair_ends_request() {
    let log = TraceLog::default();
    let _guard = log.install();

    let f = fixture(APPROVED);
    let _intent = f.request_accepted(APPROVED);
    f.attempt_ended();
    let setup = setup_failed_ci_repair(&f, true);

    // A person pushes RESOLVED after the failed repair run pushed FIXED.
    f.probe(RESOLVED, "success");
    f.settle().await;

    assert!(f.github.merges().is_empty());
    assert!(
        f.standing().is_none(),
        "a person's push after the repair must end the request"
    );
    let ended = f.on_card().expect("ended intent stays on the card");
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        ended.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert!(
        ended
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("The last commit a fix recorded is bbbbbbb")),
        "unexpected detail: {:?}",
        ended.detail
    );
    assert!(
        log.has(&[
            "merge intent: no automatic fix accounts for the PR head",
            &setup.execution.id,
            "failed",
            "unrecorded",
        ]),
        "broken-chain log must include the repair run id, status, and unrecorded gap"
    );
}

#[tokio::test]
async fn kill_switch_off_restores_completed_only_repair_accounting() {
    let f = fixture(APPROVED);
    let _intent = f.request_accepted(APPROVED);
    f.attempt_ended();
    let setup = setup_failed_ci_repair(&f, true);

    f.db.set_merge_intent_failed_repair_push_evidence(false).unwrap();
    f.probe(FIXED, "success");
    f.settle().await;

    // Rollback also restores the old no-op retirement path: an open failed
    // revision continues to hold merging, even when its PR head is clean.
    assert!(f.standing().is_some());
    assert!(f.github.merges().is_empty());
    assert!(match f.db.get_work_item(&setup.revision.id).unwrap() {
        WorkItem::Task(task) => task.deleted_at.is_none(),
        other => panic!("expected repair revision, got {other:?}"),
    });

    // Once the failed revision is explicitly retired, reach head accounting
    // without relying on the very retirement behaviour disabled above.
    f.db.delete_work_item(&setup.revision.id).unwrap();
    f.settle().await;

    assert!(f.github.merges().is_empty());
    assert!(
        f.standing().is_none(),
        "turning merge_intent_failed_repair_push_evidence off must restore today's refusal"
    );
    let ended = f.on_card().expect("ended intent stays on the card");
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        ended.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
}
