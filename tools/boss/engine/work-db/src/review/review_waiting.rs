//! Runtime policy and projections for Review cards that wait on a person.
use std::collections::HashMap;

use boss_protocol::{Task, TaskKind, TaskStatus};

use crate::{Connection, Result, TransactionBehavior, WorkDb};

const FLAG: &str = "review_waiting_on_person_in_ready";

/// [`enabled`] as a scalar SQL expression, for a caller folding it into a query.
pub(crate) const ENABLED_SQL: &str =
    "COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'review_waiting_on_person_in_ready'), 1)";

/// Whether the `review_waiting_on_person_in_ready` kill switch is on. Default on.
pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(&format!("SELECT {ENABLED_SQL}"), [], |row| row.get(0))?)
}

/// [`enabled`] for projections, which keep the default when the read fails.
pub(crate) fn enabled_or_default(conn: &Connection) -> bool {
    enabled(conn).unwrap_or_else(|error| {
        tracing::warn!(?error, "review waiting policy lookup failed; keeping the default");
        true
    })
}

impl WorkDb {
    pub fn review_waiting_on_person_in_ready(&self) -> Result<bool> {
        enabled(&*self.connect()?)
    }

    /// Mirror the kill switch and invalidate retained board projections in
    /// the same transaction, so toggling it requires no task edit or restart.
    pub fn set_review_waiting_on_person_in_ready(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value != excluded.value",
            [FLAG, if enabled { "true" } else { "false" }],
        )?;
        if changed != 0 {
            tx.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Show a PR card the open scope question that holds its review findings.
///
/// The question stays the decision chore's own: the card carries the same view,
/// with the same question id, so answering it from either card records one
/// answer. No second question is created.
pub(crate) fn project_scope_questions<'a>(conn: &Connection, cards: impl Iterator<Item = &'a mut Task>) {
    if !enabled_or_default(conn) {
        return;
    }
    let mut eligible: HashMap<String, &mut Task> = cards
        .filter(|card| {
            card.kind != TaskKind::Revision
                && card.operator_question.is_none()
                && card.pr_url.as_deref().is_some_and(|url| !url.is_empty())
                && matches!(card.status, TaskStatus::InReview | TaskStatus::Blocked)
        })
        .map(|card| (card.id.clone(), card))
        .collect();
    if eligible.is_empty() {
        return;
    }
    if let Err(error) = attach_held_questions(conn, &mut eligible) {
        tracing::warn!(?error, "scope question projection onto PR cards failed");
    }
}

fn attach_held_questions(conn: &Connection, cards: &mut HashMap<String, &mut Task>) -> Result<()> {
    let ids = serde_json::to_string(&cards.keys().collect::<Vec<_>>())?;
    // Oldest first: a card holding several rounds asks them one at a time.
    let mut stmt = conn.prepare(
        "SELECT d.work_item_id, q.view_json
         FROM pr_review_scope_decisions d
         JOIN tasks chore ON chore.id = d.decision_task_id AND chore.deleted_at IS NULL
         JOIN open_operator_questions q ON q.work_item_id = chore.id
         WHERE d.answer = 'unanswered' AND d.work_item_id IN (SELECT value FROM json_each(?1))
         ORDER BY d.raised_at, chore.id",
    )?;
    let rows = stmt
        .query_map([ids], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (card_id, json) in rows {
        let Some(card) = cards.get_mut(&card_id) else {
            continue;
        };
        if card.operator_question.is_some() {
            continue;
        }
        let mut view = crate::forwarded_question::parse(&json)?;
        if !view.provenance.as_ref().is_some_and(|p| p.forwarded_rewrite) {
            crate::finding_confirmation::present_operator_question_view(&mut view);
        }
        card.operator_question = Some(view);
    }
    Ok(())
}

/// Tables behind the card's held-finding count and projected question. Their
/// writes must invalidate the review cache and reach the PR card's board patch.
/// The journal triggers deliberately avoid the `board_changes_` prefix, which
/// the journal's own trigger refinement drops and regenerates.
pub(crate) fn migrate_scope_decision_invalidation(conn: &Connection) -> Result<()> {
    const DECISION_OWNERS: &str = "SELECT work_item_id FROM pr_review_scope_decisions WHERE decision_task_id = {row}";
    let mut sql = String::new();
    for (operation, row) in [("INSERT", "NEW"), ("UPDATE", "NEW"), ("DELETE", "OLD")] {
        let name = operation.to_ascii_lowercase();
        let owners = DECISION_OWNERS.replace("{row}", &format!("{row}.work_item_id"));
        sql.push_str(&format!(
            "CREATE TRIGGER IF NOT EXISTS board_review_epoch_scope_decision_{name}
             AFTER {operation} ON pr_review_scope_decisions
             BEGIN
                 INSERT INTO board_review_epoch(work_item_id, epoch) VALUES ({row}.work_item_id, 1)
                 ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
             END;
             CREATE TRIGGER IF NOT EXISTS scope_decision_journal_{name}
             AFTER {operation} ON pr_review_scope_decisions
             BEGIN
                 INSERT INTO board_changes(item_id, source)
                 VALUES ({row}.work_item_id, 'pr_review_scope_decisions');
             END;
             CREATE TRIGGER IF NOT EXISTS board_review_epoch_scope_question_{name}
             AFTER {operation} ON operator_questions
             BEGIN
                 INSERT INTO board_review_epoch(work_item_id, epoch)
                 SELECT work_item_id, 1 FROM ({owners}) WHERE true
                 ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
             END;
             CREATE TRIGGER IF NOT EXISTS scope_question_journal_{name}
             AFTER {operation} ON operator_questions
             BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT DISTINCT work_item_id, 'operator_questions' FROM ({owners});
             END;"
        ));
    }
    let owners = DECISION_OWNERS.replace("{row}", "NEW.id");
    sql.push_str(&format!(
        "CREATE TRIGGER IF NOT EXISTS board_review_epoch_scope_chore_delete
         AFTER UPDATE OF deleted_at ON tasks
         BEGIN
             INSERT INTO board_review_epoch(work_item_id, epoch)
             SELECT work_item_id, 1 FROM ({owners}) WHERE true
             ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         END;
         CREATE TRIGGER IF NOT EXISTS scope_chore_journal_delete
         AFTER UPDATE OF deleted_at ON tasks
         BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT DISTINCT work_item_id, 'tasks' FROM ({owners});
         END;"
    ));
    conn.execute_batch(&sql)?;
    Ok(())
}
