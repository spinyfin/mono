//! Tests for Review cards that wait on a person: the held-finding projection,
//! its kill switch, running required checks, and the backfill repair.
use boss_protocol::{ReviewSection, Task, TaskRuntime};
use rusqlite::params;

use crate::WorkDb;
use crate::review_scope_gate::BACKFILL_MISSING_SCOPE_DECISIONS_MIGRATION_ID;

const PR_URL: &str = "https://github.com/org/repo/pull/4600";

struct Held {
    db: WorkDb,
    path: std::path::PathBuf,
    product_id: String,
    card_id: String,
    execution_id: String,
}

/// An in-review card whose recorded verdict holds one `deferred_scope` finding
/// but never raised its owner decision: the state the backfill repairs.
fn unraised_held_finding(name: &str) -> Held {
    let dir = std::env::temp_dir().join(format!(
        "boss-review-waiting-{name}-{}-{}",
        std::process::id(),
        boss_engine_utils::epoch_time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("work.db");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = crate::test_support::create_test_product(&db);
    let card = crate::test_support::create_test_chore(&db, &product.id, "held deferred_scope finding");
    let execution = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(&card.id)
                .kind(crate::ExecutionKind::PrReview)
                .status(crate::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    let payload = serde_json::json!({
        "batch_id": "batch-held",
        "verdict": {
            "batch_id": "batch-held",
            "pr_url": PR_URL,
            "target_sha": "h-held",
            "phase": "pre_merge",
            "summary": "One deferred_scope finding held for owner.",
            "revision_warranted": false,
            "findings": [{
                "id": "C1",
                "severity": "high",
                "category": "deferred_scope",
                "confidence": "high",
                "file": "src/lib.rs",
                "location": "10",
                "title": "Undeclared deferral",
                "detail": "Missing deferral; it is held for a human decision.",
                "sources": ["claude-1"],
                "scope_expanding": true,
                "scope_reason": "A"
            }],
            "rejected": []
        }
    });
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'h-held',
                ci_required_state = 'success', review_required_state = 'unknown'
         WHERE id = ?1",
        params![card.id, PR_URL],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worker_proposals(id,execution_id,work_item_id,kind,payload_json,idempotency_key,state,created_at)
         VALUES ('wp-held',?1,?2,'review_verdict',?3,'verdict','applied','1')",
        params![execution.id, card.id, payload.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at)
         VALUES ('batch-held',?1,'base','{}','1','pre_merge',4600,?2,'completed','h-held','1')",
        params![card.id, PR_URL],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,findings_count,revision_warranted,gate_outcome,revision_task_id,created_at,batch_id,proposal_id)
         VALUES ('verdict-held',?1,?2,'h-held',1,1,'completed_with_findings',NULL,'1','batch-held','wp-held')",
        params![execution.id, card.id],
    )
    .unwrap();
    drop(conn);
    Held {
        db,
        path,
        product_id: product.id,
        card_id: card.id,
        execution_id: execution.id,
    }
}

impl Held {
    fn sql(&self, sql: &str) {
        self.db.connect().unwrap().execute_batch(sql).unwrap();
    }

    /// Reopen as an upgrading engine does, with the backfill still unapplied.
    fn upgrade(&mut self) {
        self.sql(&format!(
            "DELETE FROM schema_migrations WHERE id = '{BACKFILL_MISSING_SCOPE_DECISIONS_MIGRATION_ID}'"
        ));
        self.db = WorkDb::open(self.path.clone()).unwrap();
    }

    fn holds(&self) -> Vec<bool> {
        let conn = self.db.connect().unwrap();
        let mut stmt = conn
            .prepare("SELECT holds_merge_intent FROM pr_review_scope_decisions WHERE work_item_id = ?1")
            .unwrap();
        stmt.query_map([&self.card_id], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn board(&self) -> (Task, Vec<Task>, TaskRuntime) {
        let tree = self.db.get_work_tree(&self.product_id).unwrap();
        let (card, others): (Vec<Task>, Vec<Task>) = tree.chores.into_iter().partition(|c| c.id == self.card_id);
        let runtime = tree
            .task_runtimes
            .into_iter()
            .find(|r| r.work_item_id == self.card_id)
            .unwrap();
        (card.into_iter().next().unwrap(), others, runtime)
    }
}

#[test]
fn upgrade_raises_the_missing_decision_inside_the_migration_transaction() {
    let mut held = unraised_held_finding("upgrade");
    held.upgrade();
    assert_eq!(held.holds(), vec![true]);
    held.upgrade();
    assert_eq!(held.holds(), vec![true], "a second run must not raise it again");
}

#[test]
fn backfill_leaves_deletion_signoff_recorded_and_superseded_verdicts_alone() {
    let mut signoff = unraised_held_finding("signoff");
    signoff.sql("UPDATE tasks SET status = 'blocked', blocked_reason = 'deletion_signoff'");
    signoff.upgrade();
    assert!(signoff.holds().is_empty());

    let mut recorded = unraised_held_finding("recorded");
    recorded.upgrade();
    // The live path released this round's hold, and its chore is gone.
    recorded.sql(
        "UPDATE pr_review_scope_decisions SET holds_merge_intent = 0;
         UPDATE tasks SET deleted_at = '2' WHERE created_via LIKE 'pr_review:scope:%';",
    );
    recorded.upgrade();
    assert_eq!(recorded.holds(), vec![false]);

    let mut superseded = unraised_held_finding("superseded");
    superseded.sql(&format!(
        "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,findings_count,revision_warranted,gate_outcome,revision_task_id,created_at,batch_id)
         VALUES ('verdict-later','{}','{}','h-held',0,0,'completed_clean',NULL,'2',NULL)",
        superseded.execution_id, superseded.card_id
    ));
    superseded.upgrade();
    assert!(superseded.holds().is_empty());
}

#[test]
fn held_finding_puts_the_question_on_the_pr_card_until_it_is_closed() {
    let mut held = unraised_held_finding("projection");
    held.upgrade();

    let (card, others, runtime) = held.board();
    let chore = others
        .iter()
        .find(|c| c.created_via.starts_with("pr_review:scope:"))
        .unwrap();
    assert_eq!(card.review_section, Some(ReviewSection::NeedsAttention));
    let question = card.operator_question.expect("the PR card shows the question");
    assert_eq!(
        Some(&question),
        chore.operator_question.as_ref(),
        "one question, not a copy"
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("1 review finding held for your decision in Needs Attention")
    );
    let open: i64 = held
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM operator_questions WHERE status = 'open'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(open, 1);

    // Closing the question alone must invalidate the cached review head.
    held.sql("UPDATE operator_questions SET status = 'answered'");
    let (card, _, runtime) = held.board();
    assert_eq!(card.operator_question, None);
    assert_eq!(card.review_section, Some(ReviewSection::Ready));
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("1 review finding to read before merging")
    );
}

#[test]
fn kill_switch_restores_pending_and_refreshes_the_board_on_toggle() {
    let mut held = unraised_held_finding("switch");
    held.upgrade();
    assert_eq!(held.board().0.review_section, Some(ReviewSection::NeedsAttention));

    held.db.set_review_waiting_on_person_in_ready(false).unwrap();
    let (card, _, runtime) = held.board();
    assert_eq!(card.review_section, Some(ReviewSection::Pending));
    assert_eq!(card.operator_question, None);
    assert_ne!(
        runtime.dispatch_wait_label.as_deref(),
        Some("1 review finding held for your decision in Needs Attention")
    );

    held.db.set_review_waiting_on_person_in_ready(true).unwrap();
    assert_eq!(held.board().0.review_section, Some(ReviewSection::NeedsAttention));
}

#[test]
fn findings_with_required_checks_running_stay_pending_and_name_them() {
    let held = unraised_held_finding("running-ci");
    held.sql(
        r#"UPDATE tasks SET ci_required_state = 'in_progress',
               ci_required_detail = '[{"name":"bazel-build-test","is_required":true}]'"#,
    );
    let (card, _, runtime) = held.board();
    assert_eq!(card.review_section, Some(ReviewSection::Pending));
    let label = runtime.dispatch_wait_label.unwrap_or_default();
    assert!(label.contains("bazel-build-test"), "label must name the check: {label}");
}

#[test]
fn non_holding_projected_question_stays_visible_without_holding_merge_intent_or_review_fix_copy() {
    let mut held = unraised_held_finding("non-holding");
    held.upgrade();
    held.sql("UPDATE pr_review_scope_decisions SET holds_merge_intent = 0");

    let (card, _, _) = held.board();
    assert_eq!(card.review_section, Some(ReviewSection::NeedsAttention));
    assert!(
        card.operator_question.is_some(),
        "non-holding question must stay visible on the PR card"
    );
    assert!(
        !held.db.operator_question_holds_merge_intent(&card).unwrap(),
        "a question projected solely from non-holding decisions must not hold merge intent"
    );

    // Review-fix hold text must not claim a non-holding projected question blocks checking the fix.
    held.db
        .record_merge_intent(&held.card_id, PR_URL, Some("h-prev"))
        .unwrap();
    held.sql(
        "UPDATE merge_intents SET status = 'active', reason = 'waiting_for_review_fix',
                detail = 'Waiting for the review fix to be verified.'
         WHERE work_item_id = (SELECT work_item_id FROM pr_review_scope_decisions LIMIT 1)",
    );
    let (card_with_hold, _, _) = held.board();
    let blocking_text = card_with_hold
        .merge_blocking_state
        .as_ref()
        .map(|s| s.status_line.as_str())
        .unwrap_or_default();
    assert!(
        !blocking_text.contains("open question on this card"),
        "non-holding projected question must not be blamed for the review-fix hold: {blocking_text}"
    );

    // Once a holding decision is also open, it takes priority on the card and holds merge intent.
    held.sql("UPDATE pr_review_scope_decisions SET holds_merge_intent = 1");
    let (card_holding, _, _) = held.board();
    assert!(held.db.operator_question_holds_merge_intent(&card_holding).unwrap());
    let holding_text = card_holding
        .merge_blocking_state
        .as_ref()
        .map(|s| s.status_line.as_str())
        .unwrap_or_default();
    assert!(
        holding_text.contains("open question on this card"),
        "holding projected question must still explain the review-fix hold: {holding_text}"
    );
}
