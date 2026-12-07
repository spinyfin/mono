//! Retire evaluations atomically when their question is withdrawn.
use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261207_0028_gatekeeper_question_withdrawal";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    // Live and one-shot repair only terminalize still-active evaluations.
    // Passthrough rows whose question later withdraws (including fail-open
    // when the task cannot hold an open card) keep their passthrough
    // disposition so they remain in the Bypassed / degraded-passthrough
    // counts. Human dismissal (`dismissed`) is `superseded_by_operator` via
    // `gatekeeper_operator_question_edit`; this trigger must not overwrite it.
    // Historical passthrough rows with a withdrawn question cannot be told
    // apart from those genuine bypasses, so the backfill leaves them alone.
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS gatekeeper_question_withdrawn;
         CREATE TRIGGER gatekeeper_question_withdrawn
         AFTER UPDATE OF status, gatekeeper_event_id ON operator_questions
         WHEN NEW.status = 'withdrawn'
           AND NEW.withdrawn_reason IS NOT 'gatekeeper_replaced'
           AND NEW.withdrawn_reason IS NOT 'dismissed'
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'question_withdrawn',
               decision_summary = 'question withdrawn: ' || COALESCE(NEW.withdrawn_reason, 'unknown reason'),
               resolved_at = strftime('%s', 'now')
           WHERE operator_question_id = NEW.id
             AND state IN ('queued', 'evaluating');
         END;
         UPDATE gatekeeper_events
         SET state = 'resolved', disposition = 'question_withdrawn',
             decision_summary = 'question withdrawn: ' || (
                 SELECT COALESCE(q.withdrawn_reason, 'unknown reason')
                 FROM operator_questions q WHERE q.id = gatekeeper_events.operator_question_id),
             resolved_at = COALESCE(resolved_at, strftime('%s', 'now'))
         WHERE state IN ('queued', 'evaluating')
           AND EXISTS (SELECT 1 FROM operator_questions q
                       WHERE q.id = gatekeeper_events.operator_question_id AND q.status = 'withdrawn'
                         AND q.withdrawn_reason IS NOT 'gatekeeper_replaced'
                         AND q.withdrawn_reason IS NOT 'dismissed');",
    )?;
    Ok(())
}
