//! A recorded decision on an engine-spawned conflict-fix revision re-opens
//! its retired spawning attempt.
//!
//! The incident shape: a "Resolve merge conflict against main" revision's
//! worker escalates with `boss engine conflicts mark-failed --reason
//! product_decision_required` (retiring its `conflict_resolutions` attempt)
//! and declares blocked with a Yes/No question. The background coordinator
//! answers that question or re-briefs the revision. Either decision must
//! re-open the attempt so the revision reconciler mints one retry on the
//! parent PR's branch, instead of settling the row straight back to
//! `blocked: spawning_attempt_retired_unsuccessfully`. A retired attempt
//! with no recorded decision stays settled.

use boss_protocol::{GatekeeperResolution, OperatorAnswer};

use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::tests::gatekeeper_routing_tests::{sample_question, submit_run_done_question};

struct StoppedConflictRevision {
    product_id: String,
    crz_id: String,
    revision_id: String,
    first_exec: String,
}

fn start_run(db: &WorkDb, execution_id: &str, worker: &str) {
    db.start_execution_run(
        execution_id,
        worker,
        "mono",
        &format!("lease-{worker}"),
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();
}

fn blocked_reason(db: &WorkDb, task_id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT blocked_reason FROM tasks WHERE id = ?1",
            rusqlite::params![task_id],
            |r| r.get(0),
        )
        .unwrap()
}

/// `(old, new, basis)` for every recorded `status` change of `task_id`.
fn status_ledger(db: &WorkDb, task_id: &str) -> Vec<(Option<String>, Option<String>, String)> {
    let conn = db.connect().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT old_value, new_value, basis FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'status' ORDER BY id",
        )
        .unwrap();
    stmt.query_map(rusqlite::params![task_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A merge-conflict revision whose spawning attempt retired with
/// `product_decision_required`. With `ask`, a live worker retired it and then
/// declared blocked with a Yes/No question routed to the background
/// coordinator; without, the attempt retired before its queued run started.
fn stopped_conflict_revision(db: &WorkDb, pr_number: i64, ask: bool) -> StoppedConflictRevision {
    let product_id = make_revision_product(db, &format!("crz-decision-{pr_number}"));
    let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
    let chore_id = make_in_review_chore(db, &product_id, &pr_url);
    let crz = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: pr_url.clone(),
            pr_number,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("head-1".into()),
        })
        .unwrap()
        .unwrap();
    let revision_id = insert_conflict_revision_row(db, &product_id, &chore_id, &crz.id);
    db.set_conflict_resolution_revision_task_id(&crz.id, &revision_id)
        .unwrap();

    db.update_work_item(
        &revision_id,
        WorkItemPatch {
            autostart: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    db.reconcile_product_executions(&product_id).unwrap();
    let first = executions_for(db, &revision_id);
    assert_eq!(first.len(), 1, "{first:?}");
    let first_exec = first[0].0.clone();
    if ask {
        start_run(db, &first_exec, "worker-1");
    }

    db.mark_conflict_resolution_failed(&crz.id, "product_decision_required")
        .unwrap()
        .expect("the worker's escalation retires the attempt");

    if ask {
        let question = sample_question("Keep main's deletion of the registration test?");
        submit_run_done_question(db, &first_exec, &revision_id, &question, true, "crz-decision");
        db.record_worker_awaiting_operator_answer(&first_exec, "needs a product decision", &question)
            .unwrap()
            .expect("live execution parks the revision");
        assert_eq!(task_status(db, &revision_id), "blocked");
        assert_eq!(
            blocked_reason(db, &revision_id).as_deref(),
            Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
        );
    }
    StoppedConflictRevision {
        product_id,
        crz_id: crz.id,
        revision_id,
        first_exec,
    }
}

fn claim_gatekeeper_event(db: &WorkDb, revision_id: &str) -> GatekeeperBinding {
    let event = db
        .get_active_gatekeeper_event_for_item(revision_id)
        .unwrap()
        .expect("the question is routed to the background coordinator");
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    GatekeeperBinding {
        event_id: event.id,
        spawn_token: "session".into(),
    }
}

/// After the decision: the attempt is live again and exactly one retry is
/// queued, and it survives reconcile ticks and a worker picking it up.
fn assert_retry_dispatched_once(db: &WorkDb, stopped: &StoppedConflictRevision, name: &str) {
    let attempt = db.get_conflict_resolution(&stopped.crz_id).unwrap().unwrap();
    assert_eq!(attempt.status, "pending", "{name}: the decision re-opens the attempt");
    assert_eq!(attempt.failure_reason, None, "{name}");
    assert_eq!(attempt.finished_at, None, "{name}");

    for _ in 0..2 {
        db.reconcile_product_executions(&stopped.product_id).unwrap();
    }
    let execs = executions_for(db, &stopped.revision_id);
    assert_eq!(execs.len(), 2, "{name}: one retry, no duplicates: {execs:?}");
    assert_eq!(execs[0].0, stopped.first_exec, "{name}");
    let (retry, status) = execs[1].clone();
    assert_eq!(
        status, "ready",
        "{name}: the retry is queued for the scheduler: {execs:?}"
    );
    assert_eq!(task_status(db, &stopped.revision_id), "todo", "{name}");
    assert_eq!(blocked_reason(db, &stopped.revision_id), None, "{name}");
    let ledger = status_ledger(db, &stopped.revision_id);
    assert!(
        !ledger
            .iter()
            .any(|(_, _, basis)| basis.starts_with("reconcile_revision_execution")),
        "{name}: the retired-attempt gate never settles the row back to blocked: {ledger:?}",
    );

    let retry_exec = db.get_execution(&retry).unwrap();
    assert_eq!(retry_exec.kind, ExecutionKind::RevisionImplementation, "{name}");
    assert_eq!(
        retry_exec.pr_url.as_deref(),
        Some(attempt.pr_url.as_str()),
        "{name}: the retry pushes to the parent PR's branch"
    );

    start_run(db, &retry, "worker-2");
    db.reconcile_product_executions(&stopped.product_id).unwrap();
    assert_eq!(task_status(db, &stopped.revision_id), "active", "{name}");
    assert_eq!(executions_for(db, &stopped.revision_id).len(), 2, "{name}");
}

#[test]
fn gatekeeper_answer_on_retired_conflict_revision_dispatches_the_retry_once() {
    for value in [true, false] {
        let db = WorkDb::open(temp_db_path("crz-decision-answer")).unwrap();
        let stopped = stopped_conflict_revision(&db, 4594, true);
        // A reconcile tick while the question is pending leaves the row alone.
        db.reconcile_product_executions(&stopped.product_id).unwrap();
        assert_eq!(executions_for(&db, &stopped.revision_id).len(), 1);

        let binding = claim_gatekeeper_event(&db, &stopped.revision_id);
        db.resolve_gatekeeper_event(
            &binding,
            "Keep main's deletion; re-apply the PR's edit on top.",
            GatekeeperResolution::Answer {
                answer: Some(OperatorAnswer::YesNo { value }),
            },
        )
        .unwrap();
        assert_retry_dispatched_once(&db, &stopped, &format!("answer {value}"));
    }
}

#[test]
fn gatekeeper_rebrief_on_retired_conflict_revision_dispatches_the_retry_once() {
    let db = WorkDb::open(temp_db_path("crz-decision-rebrief")).unwrap();
    let stopped = stopped_conflict_revision(&db, 4572, true);
    let binding = claim_gatekeeper_event(&db, &stopped.revision_id);
    db.resolve_gatekeeper_event(
        &binding,
        "Re-brief with the decision.",
        GatekeeperResolution::ReBrief {
            description: "Resolve the conflict. Keep main's deletion of the registration test.".into(),
        },
    )
    .unwrap();
    assert_retry_dispatched_once(&db, &stopped, "rebrief");
}

/// No decision recorded: a pending question holds the row, and a retired
/// attempt without a question is settled by the gate, visibly in the ledger.
/// Neither re-opens the attempt or dispatches a retry.
#[test]
fn retired_conflict_revision_without_a_decision_stays_blocked() {
    let db = WorkDb::open(temp_db_path("crz-decision-none")).unwrap();
    let asked = stopped_conflict_revision(&db, 4604, true);
    for _ in 0..2 {
        db.reconcile_product_executions(&asked.product_id).unwrap();
    }
    assert_eq!(task_status(&db, &asked.revision_id), "blocked");
    assert_eq!(
        blocked_reason(&db, &asked.revision_id).as_deref(),
        Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
    );
    assert_eq!(executions_for(&db, &asked.revision_id).len(), 1);
    assert_eq!(
        db.get_conflict_resolution(&asked.crz_id).unwrap().unwrap().status,
        "failed"
    );

    let db = WorkDb::open(temp_db_path("crz-decision-none-unasked")).unwrap();
    let unasked = stopped_conflict_revision(&db, 4565, false);
    for _ in 0..2 {
        db.reconcile_product_executions(&unasked.product_id).unwrap();
    }
    assert_eq!(task_status(&db, &unasked.revision_id), "blocked");
    assert_eq!(
        blocked_reason(&db, &unasked.revision_id).as_deref(),
        Some(BLOCKED_REASON_SPAWNING_ATTEMPT_RETIRED)
    );
    let execs = executions_for(&db, &unasked.revision_id);
    assert_eq!(
        execs,
        vec![(unasked.first_exec.clone(), "abandoned".to_owned())],
        "no retry without a decision"
    );
    assert_eq!(
        db.get_conflict_resolution(&unasked.crz_id).unwrap().unwrap().status,
        "failed"
    );
    let ledger = status_ledger(&db, &unasked.revision_id);
    let (_, new, basis) = ledger.last().expect("status history");
    assert_eq!(new.as_deref(), Some("blocked"), "{ledger:?}");
    assert!(
        basis.starts_with("reconcile_revision_execution"),
        "the gate's settle is attributed in the ledger: {ledger:?}"
    );
}
