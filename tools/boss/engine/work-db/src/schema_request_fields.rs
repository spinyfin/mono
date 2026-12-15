//! Add structured request content without rewriting legacy question text.

use crate::schema_init::table_has_column;
use crate::{Connection, Result};

pub(crate) const MIGRATION_ID: &str = "20261215_1746_request_fields";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    for column in ["request_json", "subject_kind", "subject_key"] {
        if !table_has_column(conn, "operator_questions", column)? {
            conn.execute_batch(&format!("ALTER TABLE operator_questions ADD COLUMN {column} TEXT"))?;
        }
    }
    conn.execute_batch(
        "UPDATE operator_questions SET subject_kind = 'work_item', subject_key = work_item_id
         WHERE subject_kind IS NULL AND subject_key IS NULL;
         CREATE INDEX IF NOT EXISTS operator_questions_by_subject ON operator_questions(subject_kind, subject_key);",
    )?;
    crate::schema_gatekeeper::install_open_operator_questions_view(
        conn,
        Some(&crate::pr_flow::open_operator_questions_priority_filter_sql()),
    )
}

#[cfg(test)]
#[path = "request_admission_tests.rs"]
mod tests;
