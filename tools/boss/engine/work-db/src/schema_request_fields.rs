//! Add structured request content without rewriting legacy question text.

use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261215_1746_request_fields";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "ALTER TABLE operator_questions ADD COLUMN request_json TEXT;
         ALTER TABLE operator_questions ADD COLUMN subject_kind TEXT;
         ALTER TABLE operator_questions ADD COLUMN subject_key TEXT;
         UPDATE operator_questions SET subject_kind = 'work_item', subject_key = work_item_id;
         CREATE INDEX operator_questions_by_subject ON operator_questions(subject_kind, subject_key);",
    )?;
    crate::schema_gatekeeper::install_open_operator_questions_view(
        conn,
        Some(&crate::pr_flow::open_operator_questions_priority_filter_sql()),
    )
}

#[cfg(test)]
#[path = "request_admission_tests.rs"]
mod tests;
