//! Events from before the ledger recorded them, only where the database kept the
//! real time. Failed review batches are not backfilled: their rows cannot be
//! told apart from superseded ones.

use rusqlite::Connection;

use crate::event::{BACKGROUND_ANSWERERS, Event};
use crate::{ACTIVITY_BASIS, OWNER_QUESTION_PROPERTY, REQUIRED_CI_FAILURE_PROPERTY, REVIEW_BATCH_PROPERTY};

pub(crate) fn run(conn: &Connection) -> rusqlite::Result<()> {
    // The earliest start of a run that is known to have taken its prompt.
    let review_started = Event::builder()
        .property(REVIEW_BATCH_PROPERTY)
        .reason("review_started")
        .work_item_id("s.cycle_root_id")
        .new_value("'started'")
        .actor("'engine'")
        .changed_at("s.started_at")
        .once("'review_started:' || s.batch_id")
        .detail(", 'batch_id', s.batch_id")
        .source(
            "FROM (SELECT b.id AS batch_id, b.cycle_root_id, MIN(r.started_at) AS started_at
                       FROM pr_review_batches b
                       JOIN pr_review_batch_members m ON m.batch_id = b.id
                       JOIN work_runs r ON r.execution_id = m.execution_id
                       WHERE r.started_at IS NOT NULL
                         AND (r.prompt_confirmed = 1 OR r.semantic_turn_condition IN ('in_turn', 'ended'))
                       GROUP BY b.id) s
                 WHERE 1",
        )
        .build();

    let review_completed = Event::builder()
        .property(REVIEW_BATCH_PROPERTY)
        .reason("review_completed")
        .work_item_id("b.cycle_root_id")
        .new_value("'completed'")
        .actor("'engine'")
        .changed_at("b.completed_at")
        .once("'review_finished:' || b.id")
        .detail(", 'batch_id', b.id, 'findings_count', v.findings_count, 'revision_task_id', v.revision_task_id")
        .source(
            "FROM pr_review_batches b
                 JOIN pr_review_verdicts v ON v.batch_id = b.id
                 WHERE b.status = 'completed' AND b.completed_at IS NOT NULL
                   AND v.gate_outcome <> 'stale_head'",
        )
        .build();

    // `created_at` is when the owner first saw a card only if it was born open:
    // raised without the gatekeeper, or raised by it as a card. A question
    // promoted later, or copied from another item, has no such time.
    let needed_source = format!(
        "FROM operator_questions q
         WHERE q.status IN ('open', 'answered')
           AND q.id NOT LIKE 'oq_prom_%'
           AND COALESCE(q.answered_by, '') NOT IN {BACKGROUND_ANSWERERS}
           AND (q.gatekeeper_event_id IS NULL
                OR EXISTS (SELECT 1 FROM gatekeeper_events e
                           WHERE e.id = q.gatekeeper_event_id
                             AND e.disposition = 'raised_card'
                             AND e.result_question_id = q.id))"
    );
    let needed = Event::builder()
        .property(OWNER_QUESTION_PROPERTY)
        .reason("owner_answer_needed")
        .work_item_id("q.work_item_id")
        .new_value("'needed'")
        .actor("'engine'")
        .changed_at("q.created_at")
        .once("'question_needed:' || q.id")
        .detail(", 'question_id', q.id")
        .source(&needed_source)
        .build();

    let answered_source = format!(
        "FROM operator_questions q
         WHERE q.status = 'answered' AND q.answered_at IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM task_status_audit a
                           WHERE a.basis = '{ACTIVITY_BASIS}' AND a.property = '{OWNER_QUESTION_PROPERTY}'
                             AND a.new_value = 'answered'
                             AND json_extract(a.detail, '$.question_id') = q.id)
           AND COALESCE(q.answered_by, '') NOT IN {BACKGROUND_ANSWERERS}"
    );
    let answered = Event::builder()
        .property(OWNER_QUESTION_PROPERTY)
        .reason("owner_answered")
        .work_item_id("q.work_item_id")
        .new_value("'answered'")
        .actor("COALESCE(NULLIF(q.answered_by, ''), 'engine')")
        .changed_at("q.answered_at")
        .once("'question_answered:' || q.id")
        .detail(", 'question_id', q.id")
        .source(&answered_source)
        .build();

    // Only the current failure of the current head, and only when the ledger
    // saw CI turn `fail` after that head was recorded.
    let ci_failed = Event::builder()
        .property(REQUIRED_CI_FAILURE_PROPERTY)
        .reason("required_ci_failed")
        .work_item_id("t.id")
        .new_value("t.pr_head_sha")
        .actor("'engine'")
        .changed_at("f.changed_at")
        .once("'ci_failed:' || t.pr_url || ':' || t.pr_head_sha")
        .detail(", 'pr_url', t.pr_url, 'head_sha', t.pr_head_sha")
        .source(
            "FROM tasks t
                 JOIN task_status_audit f ON f.id = (
                     SELECT MAX(id) FROM task_status_audit
                     WHERE work_item_id = t.id AND property = 'ci_required_state' AND new_value = 'fail')
                 JOIN task_status_audit h ON h.id = (
                     SELECT MAX(id) FROM task_status_audit
                     WHERE work_item_id = t.id AND property = 'pr_head_sha')
                 WHERE t.ci_required_state = 'fail' AND t.ci_observed_head_sha = t.pr_head_sha
                   AND t.pr_head_sha <> '' AND t.pr_url IS NOT NULL
                   AND t.deleted_at IS NULL AND t.status IN ('in_review', 'blocked')
                   AND f.age_is_lower_bound = 0
                   AND h.new_value = t.pr_head_sha
                   AND CAST(h.changed_at AS INTEGER) <= CAST(f.changed_at AS INTEGER)",
        )
        .build();

    for event in [review_started, review_completed, needed, answered, ci_failed] {
        conn.execute_batch(&event.insert_sql())?;
    }
    Ok(())
}
