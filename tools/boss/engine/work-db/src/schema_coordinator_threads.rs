use super::*;

pub(crate) const MIGRATION_ID: &str = "20261215_0639_coordinator_threads";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_threads (
            id                  TEXT PRIMARY KEY,
            primary_product_id  TEXT NOT NULL REFERENCES products(id),
            product_source      TEXT NOT NULL,
            title               TEXT NOT NULL,
            title_source        TEXT NOT NULL,
            status_line         TEXT NOT NULL DEFAULT '',
            status              TEXT NOT NULL CHECK (status IN ('active','reported','resolved','closed','expired')),
            creation_trigger    TEXT NOT NULL,
            primary_project_id  TEXT REFERENCES projects(id),
            session_mode        TEXT NOT NULL DEFAULT 'tagged' CHECK (session_mode IN ('tagged','forked')),
            fork_generation_id  TEXT,
            pending_notice_text TEXT,
            created_at          INTEGER NOT NULL,
            updated_at          INTEGER NOT NULL,
            last_activity_at    INTEGER NOT NULL,
            reported_at         INTEGER,
            last_seen_at        INTEGER,
            unrelated_turns_since_report INTEGER NOT NULL DEFAULT 0,
            closed_at           INTEGER,
            close_reason        TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_coord_threads_primary_project
            ON coordinator_threads(primary_project_id) WHERE primary_project_id IS NOT NULL;

        CREATE TABLE IF NOT EXISTS coordinator_thread_products (
            thread_id   TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            product_id  TEXT NOT NULL REFERENCES products(id),
            added_at    INTEGER NOT NULL,
            PRIMARY KEY (thread_id, product_id)
        );
        CREATE INDEX IF NOT EXISTS idx_coord_thread_products_by_product
            ON coordinator_thread_products(product_id, thread_id);

        CREATE TABLE IF NOT EXISTS coordinator_thread_links (
            thread_id    TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            target_kind  TEXT NOT NULL,
            target_id    TEXT NOT NULL,
            product_id   TEXT,
            created_at   INTEGER NOT NULL,
            PRIMARY KEY (thread_id, target_kind, target_id)
        );
        CREATE INDEX IF NOT EXISTS idx_coord_thread_links_by_target
            ON coordinator_thread_links(target_kind, target_id);

        CREATE TABLE IF NOT EXISTS coordinator_thread_items (
            thread_id      TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            item_uid       TEXT NOT NULL REFERENCES coordinator_history_items(item_uid) ON DELETE CASCADE,
            turn_uid       TEXT REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
            tag_source     TEXT NOT NULL,
            created_at     INTEGER NOT NULL,
            PRIMARY KEY (thread_id, item_uid)
        );
        CREATE INDEX IF NOT EXISTS idx_coord_thread_items_by_item
            ON coordinator_thread_items(item_uid);
        CREATE INDEX IF NOT EXISTS idx_coord_thread_items_by_turn
            ON coordinator_thread_items(turn_uid);
        CREATE INDEX IF NOT EXISTS idx_coord_thread_items_by_thread
            ON coordinator_thread_items(thread_id, turn_uid, item_uid);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_coord_threads_open_project ON coordinator_threads(primary_project_id) WHERE primary_project_id IS NOT NULL AND status IN ('active','reported') AND creation_trigger != 'manual';",
    )?;
    Ok(())
}

pub(crate) const OVERRIDES_MIGRATION_ID: &str = "20261223_1800_coordinator_thread_overrides";

/// Add the manual status override and mark parent-project links that were added
/// on a work item's behalf. Existing rows cannot say who added them, so a project
/// link with a linked work item in that project is taken to be derived.
pub(super) fn migrate_overrides(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "coordinator_threads", "manual_status_line")? {
        conn.execute_batch("ALTER TABLE coordinator_threads ADD COLUMN manual_status_line TEXT")?;
    }
    if !crate::schema_init::table_has_column(conn, "coordinator_thread_links", "derived")? {
        conn.execute_batch(
            "ALTER TABLE coordinator_thread_links ADD COLUMN derived INTEGER NOT NULL DEFAULT 0;
            UPDATE coordinator_thread_links SET derived=1
                WHERE target_kind='project' AND EXISTS(
                    SELECT 1 FROM coordinator_thread_links w JOIN tasks t ON t.id=w.target_id
                    WHERE w.thread_id=coordinator_thread_links.thread_id AND w.target_kind='work_item'
                      AND t.project_id=coordinator_thread_links.target_id);",
        )?;
    }
    Ok(())
}
