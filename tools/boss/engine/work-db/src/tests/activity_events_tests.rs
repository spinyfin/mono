//! The Activity-feed events in the task status ledger, driven through the
//! writers the engine uses.

use boss_protocol::{
    GatekeeperResolution, OperatorAnswer, OperatorQuestionStatus, ProposalKind, ProposalState, ReviewBatch,
    ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewBatchStatus, ReviewClassification,
    ReviewLanguageBucket, ReviewProfile,
};
use serde_json::json;

use super::gatekeeper_routing_tests::{sample_question, start_chore_execution, submit_run_done_question};
use super::*;
use crate::gatekeeper::{GATEKEEPER_EVALUATION_DEADLINE_SECS, GATEKEEPER_QUEUED_DEADLINE_SECS};
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_test_chore, create_test_product, open_db};

const PR: &str = "https://github.com/example/repo/pull/42";
const HEAD: &str = "head-sha";

#[derive(Debug, bon::Builder)]
struct Recorded {
    property: String,
    new_value: String,
    actor: String,
    changed_at: String,
    reason: String,
    detail: serde_json::Value,
}

fn recorded(db: &WorkDb, item: &str) -> Vec<Recorded> {
    let conn = db.connect().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT property, new_value, actor, changed_at, reason_code, detail FROM task_status_audit
             WHERE work_item_id = ?1 AND basis = ?2 ORDER BY id",
        )
        .unwrap();
    stmt.query_map(params![item, boss_activity_ledger::ACTIVITY_BASIS], |row| {
        Ok(Recorded::builder()
            .property(row.get(0)?)
            .new_value(row.get(1)?)
            .actor(row.get(2)?)
            .changed_at(row.get(3)?)
            .reason(row.get(4)?)
            .detail(serde_json::from_str(&row.get::<_, String>(5)?).unwrap())
            .build())
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn reasons(db: &WorkDb, item: &str) -> Vec<String> {
    recorded(db, item).into_iter().map(|event| event.reason).collect()
}

fn chore(db: &WorkDb) -> String {
    let product = create_test_product(db);
    create_test_chore(db, &product.id, "Activity target").id
}

fn in_review_chore(db: &WorkDb) -> String {
    let id = chore(db);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = ?3 WHERE id = ?1",
            params![id, PR, HEAD],
        )
        .unwrap();
    id
}

fn review_execution(db: &WorkDb, root: &str) -> String {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(root)
            .kind(ExecutionKind::PrReview)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap()
    .id
}

/// Start a review execution and see its prompt accepted: the point at which a
/// review is really running.
fn run_member(db: &WorkDb, execution: &str) {
    db.start_execution_run(execution, "w", "s", "lease", "ws", "/tmp/ws")
        .unwrap();
    db.begin_prompt_confirmation(execution).unwrap();
    db.finish_prompt_confirmation(execution).unwrap();
}

fn member(role: ReviewBatchMemberRole, attempt: i64, execution: &str) -> ReviewBatchMemberCreateInput {
    ReviewBatchMemberCreateInput::builder()
        .attempt(attempt)
        .provider_effort("medium")
        .requested_driver("claude")
        .resolved_model("test-model")
        .role(role)
        .status(ReviewBatchMemberStatus::Pending)
        .execution_id(execution.to_owned())
        .build()
}

fn create_batch(db: &WorkDb, root: &str, members: &[ReviewBatchMemberCreateInput]) -> ReviewBatch {
    let classification = ReviewClassification::builder()
        .changed_files(vec!["src/lib.rs".to_owned()])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![ReviewLanguageBucket::Rust])
        .profile(ReviewProfile::Light)
        .subsystem_buckets(vec!["src".to_owned()])
        .additions(12)
        .deletions(1)
        .build();
    let input = ReviewBatchCreateInput::builder()
        .cycle_root_id(root)
        .base_sha("base-sha")
        .classification(classification)
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(42)
        .pr_url(PR)
        .target_sha(HEAD)
        .build();
    db.create_review_batch(input, members).unwrap().0
}

fn review_batch(db: &WorkDb, root: &str, role: ReviewBatchMemberRole, attempt: i64) -> (ReviewBatch, String) {
    let execution = review_execution(db, root);
    let batch = create_batch(db, root, &[member(role, attempt, &execution)]);
    (batch, execution)
}

fn await_verdict(db: &WorkDb, batch: &ReviewBatch) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'supervising' WHERE id = ?1",
            [&batch.id],
        )
        .unwrap();
}

/// A running supervisor whose batch is waiting for its verdict.
fn supervising_batch(db: &WorkDb, root: &str, attempt: i64) -> (ReviewBatch, String) {
    let (batch, execution) = review_batch(db, root, ReviewBatchMemberRole::Supervisor, attempt);
    await_verdict(db, &batch);
    run_member(db, &execution);
    (batch, execution)
}

/// A batch whose two reviewers reported, one of them a finding the verdict cites
/// as `claude-1`, with the supervisor the quorum then asked for running.
fn supervising_batch_with_finding(db: &WorkDb, root: &str) -> (ReviewBatch, String) {
    let claude = review_execution(db, root);
    let codex = review_execution(db, root);
    let batch = create_batch(
        db,
        root,
        &[
            member(ReviewBatchMemberRole::ClaudeReviewer, 1, &claude),
            member(ReviewBatchMemberRole::CodexReviewer, 1, &codex),
        ],
    );
    let finding = json!({
        "severity": "high", "category": "correctness", "confidence": "high", "file": "src/lib.rs",
        "title": "Handle the error", "problem": "p", "impact": "i", "suggested_fix": "f",
        "static_evidence": "e", "needs_runtime_verification": false
    });
    for (leaf, findings) in [(&claude, json!([finding])), (&codex, json!([]))] {
        run_member(db, leaf);
        report(db, root, &batch, leaf, findings);
    }
    let supervisor = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .and_then(|member| member.execution_id)
        .expect("the quorum asked for a supervisor");
    run_member(db, &supervisor);
    (batch, supervisor)
}

fn report(db: &WorkDb, root: &str, batch: &ReviewBatch, execution: &str, findings: serde_json::Value) {
    let payload = json!({"batch_id": batch.id, "target_sha": HEAD, "report": {
        "batch_id": batch.id, "pr_url": PR, "target_sha": HEAD, "phase": "pre_merge", "summary": "Reported.",
        "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []}, "findings": findings
    }});
    let proposal = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: execution,
            work_item_id: root,
            kind: ProposalKind::ReviewReport,
            payload_json: &payload.to_string(),
            idempotency_key: "report",
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(proposal.state, ProposalState::Applied, "{proposal:?}");
}

fn apply_verdict(db: &WorkDb, root: &str, batch: &ReviewBatch, execution: &str, findings: serde_json::Value) {
    let warranted = !findings.as_array().unwrap().is_empty();
    let payload = json!({"batch_id": batch.id, "verdict": {
        "batch_id": batch.id, "pr_url": PR, "target_sha": HEAD, "phase": "pre_merge",
        "summary": "Reviewed.", "revision_warranted": warranted, "findings": findings, "contradictions": []
    }});
    let proposal = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: execution,
            work_item_id: root,
            kind: ProposalKind::ReviewVerdict,
            payload_json: &payload.to_string(),
            idempotency_key: "verdict",
        })
        .unwrap()
        .unwrap()
        .proposal;
    // Applying twice is what a sweep retry after a lost acknowledgement does.
    for _ in 0..2 {
        db.apply_observed_review_verdict_proposal(
            &proposal.id,
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            crate::ReviewVerdictObservation {
                inputs: db.review_verdict_comparison(&proposal.id).unwrap(),
                head_observation_generation: db.pr_head_observation_generation(root).unwrap(),
                freshness: Some(crate::PreMergeTargetFreshness::Current),
                deletions: Some(vec![]),
                severity_gate_bar: Default::default(),
                post_merge_pr_metadata_followup_completion: true,
            },
        )
        .unwrap();
    }
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Completed
    );
}

fn poll_ci(db: &WorkDb, item: &str, state: &str, head: &str) {
    db.update_task_pr_poll_state(
        item,
        PrPollStateInput::builder()
            .ci_required_state(state)
            .review_required_state("approved")
            .pr_mergeable_state("mergeable")
            .pr_head_sha(head)
            .preserve_merge_queue_state(false)
            .build(),
    )
    .unwrap();
}

#[test]
fn a_review_starts_once_across_a_member_retry_and_an_engine_restart() {
    let (dir, db) = open_db();
    let root = chore(&db);
    let (batch, first) = review_batch(&db, &root, ReviewBatchMemberRole::ClaudeReviewer, 1);
    db.start_execution_run(&first, "w", "s", "lease", "ws", "/tmp/ws")
        .unwrap();
    db.begin_prompt_confirmation(&first).unwrap();
    assert!(reasons(&db, &root).is_empty(), "a reservation is not a started review");

    db.finish_prompt_confirmation(&first).unwrap();
    db.finish_prompt_confirmation(&first).unwrap();
    assert_eq!(reasons(&db, &root), ["review_started"]);

    drop(db);
    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    db.retry_dead_review_batch_member(&first).unwrap();
    let retry = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.attempt == 2)
        .and_then(|member| member.execution_id)
        .expect("the member was retried");
    run_member(&db, &retry);
    boss_activity_ledger::migrate(&db.connect().unwrap()).unwrap();

    let events = recorded(&db, &root);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].property, boss_activity_ledger::REVIEW_BATCH_PROPERTY);
    assert_eq!(events[0].new_value, "started");
    assert_eq!(events[0].detail["batch_id"], json!(batch.id));
}

#[test]
fn a_review_with_no_findings_completes_once() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    let (batch, execution) = supervising_batch(&db, &root, 1);
    apply_verdict(&db, &root, &batch, &execution, json!([]));

    let events = recorded(&db, &root);
    assert_eq!(reasons(&db, &root), ["review_started", "review_completed"]);
    assert_eq!(events[1].new_value, "completed");
    assert_eq!(events[1].detail["findings_count"], json!(0));
    assert_eq!(events[1].detail["revision_task_id"], json!(null));
}

#[test]
fn a_completed_review_names_the_revision_it_created() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    let (batch, execution) = supervising_batch_with_finding(&db, &root);
    let finding = json!({
        "id": "C1", "severity": "high", "category": "correctness", "confidence": "high",
        "file": "src/lib.rs", "title": "Handle the error", "detail": "Return the error", "sources": ["claude-1"]
    });
    apply_verdict(&db, &root, &batch, &execution, json!([finding]));

    let completed = recorded(&db, &root).pop().unwrap();
    assert_eq!(completed.reason, "review_completed");
    assert_eq!(completed.detail["findings_count"], json!(1));
    let revision = completed.detail["revision_task_id"].as_str().expect("a revision");
    let parent: String = db
        .connect()
        .unwrap()
        .query_row("SELECT parent_task_id FROM tasks WHERE id = ?1", [revision], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(parent, root);
}

#[test]
fn a_failed_review_is_recorded_once() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    let (batch, execution) = supervising_batch(&db, &root, 2);
    db.retry_dead_review_batch_member(&execution).unwrap();
    db.retry_dead_review_batch_member(&execution).unwrap();

    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    assert_eq!(reasons(&db, &root), ["review_started", "review_failed"]);
}

#[test]
fn a_superseded_review_records_no_end() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    let (batch, execution) = supervising_batch(&db, &root, 2);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'newer' WHERE id = ?1", [&root])
        .unwrap();
    assert_eq!(db.supersede_review_batches_for_head(&root, PR, "newer").unwrap(), 1);
    db.retry_dead_review_batch_member(&execution).unwrap();

    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    assert_eq!(reasons(&db, &root), ["review_started"]);
}

#[test]
fn a_review_abandoned_for_a_moved_head_records_no_end() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    let (_batch, execution) = supervising_batch(&db, &root, 1);
    assert!(db.fail_review_batch_for_moved_head(&execution, "newer").unwrap());
    assert_eq!(reasons(&db, &root), ["review_started"]);
}

#[test]
fn a_card_shown_to_the_owner_records_needed_then_answered() {
    let (_dir, db) = open_db();
    let root = chore(&db);
    let execution = start_chore_execution(&db, &root);
    let question = sample_question("Ship it behind a flag?");
    submit_run_done_question(&db, &execution, &root, &question, false, "ask");
    db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
        .unwrap();
    let id = db.list_operator_questions(&root).unwrap()[0].question.id.clone();
    assert_eq!(reasons(&db, &root), ["owner_answer_needed"]);

    db.answer_operator_question(&id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    // A replayed answer is refused or ignored; either way it records nothing.
    let _ = db.answer_operator_question(&id, OperatorAnswer::YesNo { value: true });

    let events = recorded(&db, &root);
    assert_eq!(reasons(&db, &root), ["owner_answer_needed", "owner_answered"]);
    assert!(events.iter().all(|event| event.detail["question_id"] == json!(id)));
    assert_eq!(events[1].actor, "human");
}

fn shown_question(db: &WorkDb, root: &str) -> String {
    let execution = start_chore_execution(db, root);
    let question = sample_question("Proceed with the change?");
    submit_run_done_question(db, &execution, root, &question, false, "ask");
    db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
        .unwrap();
    db.list_operator_questions(root).unwrap()[0].question.id.clone()
}

#[test]
fn dismissing_a_shown_card_closes_its_activity_once() {
    let (_dir, db) = open_db();
    let root = chore(&db);
    let id = shown_question(&db, &root);
    let conn = db.connect().unwrap();
    conn.execute_batch("DROP TRIGGER activity_question_closed;").unwrap();
    // An existing ledger gets the new triggers without replaying its history.
    boss_activity_ledger::migrate_question_lifecycle(&conn).unwrap();
    boss_activity_ledger::migrate_question_lifecycle(&conn).unwrap();
    drop(conn);
    db.dismiss_operator_question_from(&root, Some(&id), Some("No longer needed"), "human", None)
        .unwrap();
    assert_eq!(reasons(&db, &root), ["owner_answer_needed", "owner_question_closed"]);
    let events = recorded(&db, &root);
    assert_eq!(events[1].new_value, "closed");
    assert_eq!(events[1].detail["withdrawn_reason"], "dismissed");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    assert_eq!(recorded(&db, &root).len(), events.len());
}

#[test]
fn background_answers_close_shown_cards_without_claiming_an_owner_answer() {
    for actor in ["dependency_edge", "bg_coordinator"] {
        let (_dir, db) = open_db();
        let root = chore(&db);
        let id = shown_question(&db, &root);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET status = 'answered', answered_by = ?2 WHERE id = ?1",
                params![id, actor],
            )
            .unwrap();
        let events = recorded(&db, &root);
        assert_eq!(reasons(&db, &root), ["owner_answer_needed", "owner_question_closed"]);
        assert_eq!(events[1].detail["status"], "answered");
        assert_eq!(events[1].detail["answered_by"], actor);
    }
}

#[test]
fn reopened_cards_record_each_ask_and_answer_across_rename_and_migration() {
    let (_dir, db) = open_db();
    let root = chore(&db);
    let mut id = shown_question(&db, &root);
    for generation in 0..3 {
        if generation > 0 {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
                    [&root],
                )
                .unwrap();
            // Same row transition used by declared_incomplete::reopen_decision.
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE operator_questions SET status = 'open', answered_by = NULL,
                 answer_json = NULL, answered_at = NULL WHERE id = ?1",
                    [&id],
                )
                .unwrap();
        }
        db.answer_operator_question(&id, OperatorAnswer::YesNo { value: true })
            .unwrap();
        let renamed = format!("{id}_renamed");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET id = ?2 WHERE id = ?1",
                params![id, renamed],
            )
            .unwrap();
        id = renamed;
        boss_activity_ledger::migrate(&db.connect().unwrap()).unwrap();
    }
    let events = recorded(&db, &root);
    assert_eq!(
        reasons(&db, &root),
        [
            "owner_answer_needed",
            "owner_answered",
            "owner_answer_needed",
            "owner_answered",
            "owner_answer_needed",
            "owner_answered",
        ]
    );
    assert!(events.iter().all(|event| event.detail["question_id"] == id));
    assert_eq!(events[4].detail["once"], format!("question_needed:{id}:2"));
    assert_eq!(events[5].detail["once"], format!("question_answered:{id}:2"));
}

#[test]
fn a_question_handled_in_the_background_records_nothing() {
    let (_dir, db) = open_db();
    let root = chore(&db);
    let execution = start_chore_execution(&db, &root);
    let question = sample_question("Which branch should this use?");
    submit_run_done_question(&db, &execution, &root, &question, true, "ask");
    db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&root).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.resolve_gatekeeper_event(
        &GatekeeperBinding {
            event_id: event.id,
            spawn_token: "session".into(),
        },
        "Answered from the brief",
        GatekeeperResolution::Answer {
            answer: Some(OperatorAnswer::YesNo { value: true }),
        },
    )
    .unwrap();
    boss_activity_ledger::migrate(&db.connect().unwrap()).unwrap();

    assert_eq!(
        db.list_operator_questions(&root).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
    assert!(reasons(&db, &root).is_empty());
}

#[test]
fn a_background_question_later_shown_to_the_owner_is_recorded_then() {
    let (_dir, db) = open_db();
    let root = chore(&db);
    let execution = start_chore_execution(&db, &root);
    let question = sample_question("Which branch should this use?");
    submit_run_done_question(&db, &execution, &root, &question, true, "ask");
    db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
        .unwrap();
    assert!(reasons(&db, &root).is_empty());

    let event = db.get_active_gatekeeper_event_for_item(&root).unwrap().unwrap();
    let created: i64 = event.created_at.parse().unwrap();
    db.promote_overdue_gatekeeper_events(
        created + GATEKEEPER_QUEUED_DEADLINE_SECS,
        GATEKEEPER_QUEUED_DEADLINE_SECS,
        GATEKEEPER_EVALUATION_DEADLINE_SECS,
    )
    .unwrap();

    assert_eq!(reasons(&db, &root), ["owner_answer_needed"]);
}

#[test]
fn required_ci_failure_is_recorded_once_per_head() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    poll_ci(&db, &root, "fail", "one");
    poll_ci(&db, &root, "fail", "one");
    poll_ci(&db, &root, "pending", "one");
    poll_ci(&db, &root, "fail", "one");
    assert_eq!(reasons(&db, &root), ["required_ci_failed"]);

    poll_ci(&db, &root, "pending", "two");
    poll_ci(&db, &root, "fail", "two");
    let heads: Vec<String> = recorded(&db, &root).into_iter().map(|event| event.new_value).collect();
    assert_eq!(heads, ["one", "two"]);
}

#[test]
fn ci_failure_outside_review_is_not_recorded() {
    let (_dir, db) = open_db();
    let root = chore(&db);
    poll_ci(&db, &root, "fail", "one");
    assert!(reasons(&db, &root).is_empty());
}

#[test]
fn the_kill_switch_stops_recording_and_migration_backfills_real_times() {
    let (_dir, db) = open_db();
    db.set_metadata(boss_feature_flags::ACTIVITY_EVENTS_FLAG, "false")
        .unwrap();

    let root = in_review_chore(&db);
    let (batch, execution) = supervising_batch(&db, &root, 1);
    apply_verdict(&db, &root, &batch, &execution, json!([]));
    poll_ci(&db, &root, "fail", HEAD);
    assert!(recorded(&db, &root).is_empty());

    let conn = db.connect().unwrap();
    conn.execute("UPDATE work_runs SET started_at = '1000'", []).unwrap();
    conn.execute("UPDATE pr_review_batches SET completed_at = '2000'", [])
        .unwrap();
    conn.execute(
        "UPDATE task_status_audit SET changed_at = '3000'
         WHERE work_item_id = ?1 AND property IN ('pr_head_sha', 'ci_required_state')",
        [&root],
    )
    .unwrap();
    boss_activity_ledger::migrate(&conn).unwrap();
    boss_activity_ledger::migrate(&conn).unwrap();
    drop(conn);

    let times: Vec<(String, String)> = recorded(&db, &root)
        .into_iter()
        .map(|event| (event.reason, event.changed_at))
        .collect();
    assert_eq!(
        times,
        [
            ("review_started".to_owned(), "1000".to_owned()),
            ("review_completed".to_owned(), "2000".to_owned()),
            ("required_ci_failed".to_owned(), "3000".to_owned()),
        ]
    );
}

#[test]
fn an_event_does_not_reset_how_long_an_item_has_been_stuck() {
    let (_dir, db) = open_db();
    let root = chore(&db);
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "UPDATE tasks SET status = 'active' WHERE id = '{root}';
             UPDATE task_status_audit SET changed_at = '1000' WHERE work_item_id = '{root}';"
        ))
        .unwrap();
    let entered = |db: &WorkDb| {
        db.stuck_report(0, boss_engine_utils::epoch_time::now_epoch_secs(), &|_| false)
            .unwrap()
            .rows
            .into_iter()
            .find(|row| row.work_item_id == root)
            .expect("the item is stuck")
            .entered_state_at_epoch_s
    };
    assert_eq!(entered(&db), Some(1000));

    let execution = review_execution(&db, &root);
    let mut failed = member(ReviewBatchMemberRole::ClaudeReviewer, 2, &execution);
    failed.status = ReviewBatchMemberStatus::Failed;
    let batch = create_batch(&db, &root, &[failed]);
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "DELETE FROM work_executions WHERE work_item_id = '{root}';
             UPDATE task_status_audit SET changed_at = '1000' WHERE work_item_id = '{root}';"
        ))
        .unwrap();
    db.try_advance_review_batch_quorum(&batch.id).unwrap();

    assert_eq!(reasons(&db, &root), ["review_failed"]);
    assert_eq!(entered(&db), Some(1000));
}

#[test]
fn readers_can_follow_new_events_by_cursor() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    let cursor = db.activity_cursor().unwrap();
    poll_ci(&db, &root, "fail", "one");

    let (next, targets) = db.activity_targets_after(cursor).unwrap();
    assert!(next > cursor);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].work_item_id, root);
    assert_eq!(db.activity_targets_after(next).unwrap().1, []);
}
