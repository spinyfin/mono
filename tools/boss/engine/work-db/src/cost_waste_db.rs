//! The revision-chain history behind the usage report's waste breakdown.
//!
//! Telling a PR's first conflict or CI fix from a repeat needs every earlier
//! one, including those that ran before the report window, so this reads past
//! the window that [`WorkDb::usage_records_for_window`] is bounded by.

use boss_usage_report::{ChainExecutionRecord, UsageWindowRecords};

use super::*;

/// Every executed run's execution on the chains rooted at the ids in `?1`.
/// Deleted revisions stay: they still used up a round.
const CHAIN_EXECUTIONS_SQL: &str = "
    WITH RECURSIVE chain(root_id, task_id, depth) AS (
        SELECT value, value, 0 FROM json_each(?1)
        UNION ALL
        SELECT c.root_id, t.id, c.depth + 1
        FROM chain c
        JOIN tasks t ON t.parent_task_id = c.task_id AND t.kind = 'revision'
        WHERE c.depth < 64
    )
    SELECT we.id, c.root_id, t.id, t.kind = 'revision', we.kind, t.created_via, CAST(we.created_at AS INTEGER)
    FROM chain c
    JOIN tasks t ON t.id = c.task_id
    JOIN work_executions we ON we.work_item_id = t.id
    WHERE EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id)";

impl WorkDb {
    /// Fills [`UsageWindowRecords::chain_executions`] for the chains of the
    /// window's tasks.
    pub fn fill_usage_chain_executions(&self, records: &mut UsageWindowRecords) -> Result<()> {
        let mut roots: Vec<&str> = records.tasks.iter().map(|task| task.chain_root_id.as_str()).collect();
        roots.sort_unstable();
        roots.dedup();
        if roots.is_empty() {
            return Ok(());
        }
        let conn = self.connect()?;
        let executions = conn
            .prepare(CHAIN_EXECUTIONS_SQL)?
            .query_map([query_ensure::id_array(&roots)], |row| {
                Ok(ChainExecutionRecord {
                    execution_id: row.get(0)?,
                    chain_root_id: row.get(1)?,
                    task_id: row.get(2)?,
                    is_revision: row.get(3)?,
                    execution_kind: row.get(4)?,
                    created_via: row.get(5)?,
                    created_at_epoch_s: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        records.chain_executions = executions;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_product, open_db};

    #[test]
    fn chain_history_includes_earlier_and_deleted_revisions() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let conn = db.connect().unwrap();
        let task = |id: &str, kind: &str, parent: Option<&str>| {
            conn.execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, parent_task_id, created_at,
                                    updated_at, created_via)
                 VALUES (?1, ?2, ?3, ?1, '', 'done', ?4, '1', '1', 'merge-conflict:x')",
                params![id, product, kind, parent],
            )
            .unwrap();
        };
        task("root", "chore", None);
        task("early", "revision", Some("root"));
        task("late", "revision", Some("root"));
        task("unrelated", "chore", None);
        conn.execute("UPDATE tasks SET deleted_at = '9' WHERE id = 'early'", [])
            .unwrap();
        for (item, created_at) in [("early", 100), ("late", 5_000), ("unrelated", 100)] {
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, priority, created_at)
                 VALUES ('exec_' || ?1, ?1, 'revision_implementation', 'completed', '', 0, ?2)",
                params![item, created_at.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at)
                 VALUES ('run_' || ?1, 'exec_' || ?1, 'worker-1', 'completed', ?2)",
                params![item, created_at.to_string()],
            )
            .unwrap();
        }
        drop(conn);

        // Only the later revision ran inside the window; its chain is read back
        // past the window, and no other chain is.
        let mut records = db.usage_records_for_window(1_000, 10_000).unwrap();
        db.fill_usage_chain_executions(&mut records).unwrap();

        let mut chain: Vec<(&str, &str)> = records
            .chain_executions
            .iter()
            .map(|execution| (execution.task_id.as_str(), execution.chain_root_id.as_str()))
            .collect();
        chain.sort_unstable();
        assert_eq!(chain, [("early", "root"), ("late", "root")]);
    }
}
