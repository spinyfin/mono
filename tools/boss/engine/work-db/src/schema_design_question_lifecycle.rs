//! Durable collection boundary for proposal-backed design questions.
//!
//! `collection_required` marks a design-question group that was fed by
//! `boss propose design-question`. `collection_execution_id` records the
//! execution that supplied its latest question, and
//! `collection_complete_at` is stamped when that execution finishes with an
//! open design PR. Recovery waits for that boundary before creating the
//! single answer revision.
use crate::{Connection, Result};

pub(crate) const MIGRATION_ID: &str = "20270102_1900_design_question_lifecycle";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "ALTER TABLE attention_groups ADD COLUMN collection_required INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE attention_groups ADD COLUMN collection_execution_id TEXT;
         ALTER TABLE attention_groups ADD COLUMN collection_complete_at TEXT;",
    )?;
    Ok(())
}
