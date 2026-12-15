//! Independent migration for the request content contract (design §3).
//!
//! Adds the nullable `request_json` value, plus the indexed subject columns
//! that let a write path ending a subject find the requests that depend on
//! it. Existing rows are backfilled to the work-item subject they already have
//! through `work_item_id`; their `request_json` stays NULL.

use anyhow::Result;
use rusqlite::Connection;

use crate::schema_init::table_has_column;

pub(super) const MIGRATION_ID: &str = "20261215_0900_request_fields";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "operator_questions", "request_json")? {
        conn.execute_batch("ALTER TABLE operator_questions ADD COLUMN request_json TEXT")?;
    }
    if !table_has_column(conn, "operator_questions", "subject_kind")? {
        conn.execute_batch("ALTER TABLE operator_questions ADD COLUMN subject_kind TEXT")?;
    }
    if !table_has_column(conn, "operator_questions", "subject_key")? {
        conn.execute_batch("ALTER TABLE operator_questions ADD COLUMN subject_key TEXT")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS operator_questions_by_subject
             ON operator_questions(subject_kind, subject_key);
         UPDATE operator_questions
             SET subject_kind = 'work_item', subject_key = work_item_id
             WHERE subject_kind IS NULL OR subject_key IS NULL;",
    )?;
    // Rebuild the open-question view so `request` reaches the board. Keep the
    // origin-gap priority filter installed by the latest earlier migration.
    let filter = crate::pr_flow::open_operator_questions_priority_filter_sql();
    crate::schema_gatekeeper::install_open_operator_questions_view(conn, Some(&filter))?;
    Ok(())
}
