use super::*;

pub(crate) const MIGRATION_ID: &str = "20261211_1948_candidate_tasks";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS candidate_tasks (
            id TEXT PRIMARY KEY,
            product_id TEXT NOT NULL REFERENCES products(id),
            project_id TEXT REFERENCES projects(id),
            name TEXT NOT NULL,
            description TEXT NOT NULL,
            rationale TEXT NOT NULL CHECK(length(trim(rationale)) > 0),
            effort TEXT,
            work_kind TEXT,
            state TEXT NOT NULL DEFAULT 'unreviewed'
                CHECK(state IN ('unreviewed', 'kept', 'rejected', 'accepted')),
            rejection_reason TEXT,
            accepted_task_id TEXT REFERENCES tasks(id),
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            rejected_at TEXT,
            CHECK((state = 'accepted') = (accepted_task_id IS NOT NULL))
        );
        CREATE INDEX IF NOT EXISTS candidate_tasks_product_state ON candidate_tasks(product_id, state, rejected_at);
        CREATE TABLE IF NOT EXISTS candidate_origins (
            candidate_id TEXT NOT NULL REFERENCES candidate_tasks(id),
            source_key TEXT NOT NULL UNIQUE,
            work_item_id TEXT NOT NULL,
            chain_root_id TEXT NOT NULL,
            pr_url TEXT,
            rationale TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY(candidate_id, source_key)
        );
        CREATE INDEX IF NOT EXISTS candidate_origins_work_item ON candidate_origins(work_item_id);",
    )?;
    Ok(())
}
