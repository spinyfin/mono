//! A review batch starting and ending. These are explicit calls rather than
//! triggers: a trigger reading the batch tables from `work_runs` would break any
//! later migration that rebuilds them.
//!
//! One `once` key covers both outcomes, so a batch ends at most once.

use rusqlite::{Connection, params};

use crate::REVIEW_BATCH_PROPERTY;
use crate::event::{CONTEXT_ACTOR, Event, NOW, enabled};

const ONCE: &str = "'review_finished:' || b.id";

/// Record that the review holding `run_id` has started, if the run has accepted
/// its prompt or taken a turn. A batch row is only a reservation. Call after any
/// write that can make that true; calls for other runs and repeats do nothing.
pub fn record_review_started(conn: &Connection, run_id: &str) -> rusqlite::Result<()> {
    let sql = Event::builder()
        .property(REVIEW_BATCH_PROPERTY)
        .reason("review_started")
        .work_item_id("b.cycle_root_id")
        .new_value("'started'")
        .actor(CONTEXT_ACTOR)
        .changed_at(NOW)
        .once("'review_started:' || b.id")
        .detail(", 'batch_id', b.id")
        .source(&format!(
            "FROM work_runs r
             JOIN pr_review_batch_members m ON m.execution_id = r.execution_id
             JOIN pr_review_batches b ON b.id = m.batch_id
             WHERE r.id = ?1 AND b.status NOT IN ('completed', 'failed')
               AND (r.prompt_confirmed = 1 OR r.semantic_turn_condition IN ('in_turn', 'ended'))
               AND {}",
            enabled()
        ))
        .build()
        .insert_sql();
    conn.execute(&sql, params![run_id])?;
    Ok(())
}

/// Why a batch is being failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewFailure {
    /// The review could not produce a verdict.
    Genuine,
    /// The review stopped mattering: the head moved or the pull request ended.
    Moot,
}

/// Record that `batch_id` completed, with its finding count and the revision it
/// created. Call after the batch is stamped `completed`, in the same
/// transaction. A verdict on a head the pull request had already left is
/// superseded and records nothing.
pub fn record_review_completed(conn: &Connection, batch_id: &str) -> rusqlite::Result<()> {
    let sql = Event::builder()
        .property(REVIEW_BATCH_PROPERTY)
        .reason("review_completed")
        .work_item_id("b.cycle_root_id")
        .new_value("'completed'")
        .actor(CONTEXT_ACTOR)
        .changed_at("COALESCE(b.completed_at, strftime('%s','now'))")
        .once(ONCE)
        .detail(", 'batch_id', b.id, 'findings_count', v.findings_count, 'revision_task_id', v.revision_task_id")
        .source(&format!(
            "FROM pr_review_batches b
             JOIN pr_review_verdicts v ON v.batch_id = b.id
             WHERE b.id = ?1 AND b.status = 'completed' AND v.gate_outcome <> 'stale_head' AND {}",
            enabled()
        ))
        .build()
        .insert_sql();
    conn.execute(&sql, params![batch_id])?;
    Ok(())
}

/// Record that `batch_id` failed. Call **before** the batch is stamped
/// `failed`: a batch that is already terminal (superseded included) records
/// nothing. So do a moot failure, a deleted root, and a root that finished
/// before a pre-merge review did.
pub fn record_review_failed(conn: &Connection, batch_id: &str, failure: ReviewFailure) -> rusqlite::Result<()> {
    if failure == ReviewFailure::Moot {
        return Ok(());
    }
    let sql = Event::builder()
        .property(REVIEW_BATCH_PROPERTY)
        .reason("review_failed")
        .work_item_id("b.cycle_root_id")
        .new_value("'failed'")
        .actor(CONTEXT_ACTOR)
        .changed_at(NOW)
        .once(ONCE)
        .detail(", 'batch_id', b.id")
        .source(&format!(
            "FROM pr_review_batches b
             JOIN tasks t ON t.id = b.cycle_root_id
             WHERE b.id = ?1 AND b.status NOT IN ('completed', 'failed')
               AND t.deleted_at IS NULL
               AND (b.phase = 'post_merge' OR t.status NOT IN ('done', 'archived'))
               AND {}",
            enabled()
        ))
        .build()
        .insert_sql();
    conn.execute(&sql, params![batch_id])?;
    Ok(())
}
