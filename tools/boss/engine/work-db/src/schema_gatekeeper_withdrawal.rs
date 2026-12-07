//! Retire evaluations atomically when their question is withdrawn.
use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261207_0028_gatekeeper_question_withdrawal";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS gatekeeper_question_withdrawn
         AFTER UPDATE OF status, gatekeeper_event_id ON operator_questions
         WHEN NEW.status = 'withdrawn'
           AND NEW.withdrawn_reason IS NOT 'gatekeeper_replaced'
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'question_withdrawn',
               decision_summary = 'question withdrawn: ' || COALESCE(NEW.withdrawn_reason, 'unknown reason'),
               resolved_at = strftime('%s', 'now')
           WHERE operator_question_id = NEW.id
             AND (state IN ('queued', 'evaluating')
                  OR (state = 'passthrough' AND result_question_id IS NULL));
         END;
         UPDATE gatekeeper_events
         SET state = 'resolved', disposition = 'question_withdrawn',
             decision_summary = 'question withdrawn: ' || (
                 SELECT COALESCE(q.withdrawn_reason, 'unknown reason')
                 FROM operator_questions q WHERE q.id = gatekeeper_events.operator_question_id),
             resolved_at = COALESCE(resolved_at, strftime('%s', 'now'))
         WHERE (state IN ('queued', 'evaluating') OR (state = 'passthrough' AND result_question_id IS NULL))
           AND EXISTS (SELECT 1 FROM operator_questions q
                       WHERE q.id = gatekeeper_events.operator_question_id AND q.status = 'withdrawn'
                         AND q.withdrawn_reason IS NOT 'gatekeeper_replaced');",
    )?;
    Ok(())
}
