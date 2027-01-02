//! Work priority label storage, sharing the merge label reconciliation records.
use crate::*;

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE pr_priority_labels (
            pr_url TEXT NOT NULL, label TEXT NOT NULL, state TEXT NOT NULL,
            last_attempt_at INTEGER NOT NULL DEFAULT 0, last_error TEXT,
            PRIMARY KEY (pr_url, label)
        );
        INSERT INTO pr_priority_labels
            SELECT pr_url, 'merge-requested', state, last_attempt_at, last_error
            FROM merge_priority_labels;",
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Active PR bindings with the requested work priority.
    pub fn work_priority_label_desired_prs(&self, priority: &str) -> Result<Vec<String>> {
        self.query_vec(
            "SELECT DISTINCT pr_url FROM tasks
             WHERE priority = ?1 AND deleted_at IS NULL AND parked_at IS NULL
               AND status NOT IN ('done', 'cancelled')
               AND NULLIF(TRIM(pr_url), '') IS NOT NULL",
            [priority],
            |row| row.get(0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_preserves_pending_merge_label_cleanup() {
        let conn = Connection::open_in_memory().unwrap();
        crate::merge::merge_priority_label::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO merge_priority_labels VALUES (?1, 'adding', 123, 'network error')",
            ["https://github.com/spinyfin/mono/pull/104"],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let row: (String, String, i64, String) = conn
            .query_row(
                "SELECT label, state, last_attempt_at, last_error FROM pr_priority_labels WHERE pr_url = ?1",
                ["https://github.com/spinyfin/mono/pull/104"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            ("merge-requested".into(), "adding".into(), 123, "network error".into())
        );
    }
}
