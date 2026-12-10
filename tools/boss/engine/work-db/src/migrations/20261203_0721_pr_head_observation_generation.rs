use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: "20261203_0721_pr_head_observation_generation",
    apply: migrate,
};

fn migrate(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "tasks", "pr_head_observation_generation")? {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN pr_head_observation_generation INTEGER NOT NULL DEFAULT 0")?;
    }
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS tasks_pr_head_observation_generation
                    AFTER UPDATE OF pr_head_sha, ci_required_state, pr_status_observed_at ON tasks
                    BEGIN
                        UPDATE tasks SET pr_head_observation_generation = pr_head_observation_generation + 1
                        WHERE id = NEW.id;
                    END;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn head_observation_generation_upgrades_and_counts_identical_observations() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "PR owner");
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "DROP TRIGGER tasks_pr_head_observation_generation;
                 ALTER TABLE tasks DROP COLUMN pr_head_observation_generation;
                 DELETE FROM schema_migrations WHERE id = '20261203_0721_pr_head_observation_generation';",
            )
            .unwrap();
        }
        drop(db);
        let db = crate::WorkDb::open(path).unwrap();
        assert_eq!(db.pr_head_observation_generation(&task.id).unwrap(), 0);
        for expected in 1..=2 {
            db.set_pr_status_observation(&task.id, "mergeable", None, Some("head-a"), "123")
                .unwrap();
            assert_eq!(db.pr_head_observation_generation(&task.id).unwrap(), expected);
        }
    }
}
