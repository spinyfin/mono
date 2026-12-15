//! Perpetual coordinator chat history schema.
//!
//! One early independent UTC migration creates the durable cross-session
//! conversation archive: sessions, turn spans, per-product turn memberships,
//! archived items, and an FTS5 index over redacted searchable text. The raw
//! ACP wire journal remains in `GenerationStore` with its own 14-day / 256 MiB
//! retention; this schema has no time-based retention by default.

use super::{Connection, Result};

pub(crate) const MIGRATION_ID: &str = "20261215_0900_coordinator_history";

/// Idempotent: creates the coordinator history tables, indexes, and FTS5
/// index when they do not already exist.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_history_sessions (
             session_id       TEXT PRIMARY KEY,
             source_kind      TEXT NOT NULL,
             generation_id    TEXT UNIQUE,
             driver           TEXT NOT NULL,
             spawn_token      TEXT,
             start_reason     TEXT,
             handoff_write_id TEXT,
             source_key       TEXT NOT NULL UNIQUE,
             started_at       INTEGER NOT NULL,
             ended_at         INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_coord_hist_sessions_started
             ON coordinator_history_sessions(started_at DESC, session_id DESC);

         CREATE TABLE IF NOT EXISTS coordinator_history_turns (
             turn_uid                 TEXT PRIMARY KEY,
             session_id               TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,
             turn_seq                 INTEGER NOT NULL,
             primary_product_id       TEXT,
             product_source           TEXT NOT NULL,
             compaction_before        INTEGER NOT NULL DEFAULT 0,
             latent_work_items_json   TEXT NOT NULL DEFAULT '[]',
             referenced_entities_json TEXT NOT NULL DEFAULT '[]',
             owner_excerpt            TEXT NOT NULL DEFAULT '',
             reply_excerpt            TEXT NOT NULL DEFAULT '',
             started_at               INTEGER NOT NULL,
             ended_at                 INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_coord_hist_turns_time
             ON coordinator_history_turns(started_at DESC, turn_uid DESC);
         CREATE INDEX IF NOT EXISTS idx_coord_hist_turns_session
             ON coordinator_history_turns(session_id, turn_seq);

         CREATE TABLE IF NOT EXISTS coordinator_history_turn_products (
             turn_uid    TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
             product_id  TEXT NOT NULL,
             PRIMARY KEY (turn_uid, product_id)
         );
         CREATE INDEX IF NOT EXISTS idx_coord_hist_turn_products_by_product
             ON coordinator_history_turn_products(product_id, turn_uid);

         CREATE TABLE IF NOT EXISTS coordinator_history_items (
             item_uid    TEXT PRIMARY KEY,
             session_id  TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,
             turn_uid    TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
             item_id     TEXT NOT NULL,
             item_seq    INTEGER NOT NULL,
             created_at  INTEGER NOT NULL,
             item_kind   TEXT NOT NULL,
             item_json   TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_coord_hist_items_session_seq
             ON coordinator_history_items(session_id, item_seq);
         CREATE INDEX IF NOT EXISTS idx_coord_hist_items_turn_seq
             ON coordinator_history_items(turn_uid, item_seq);
         CREATE INDEX IF NOT EXISTS idx_coord_hist_items_created
             ON coordinator_history_items(created_at DESC, item_seq DESC);
         CREATE INDEX IF NOT EXISTS idx_coord_hist_items_page
             ON coordinator_history_items(created_at DESC, item_uid DESC);

         CREATE VIRTUAL TABLE IF NOT EXISTS coordinator_history_fts USING fts5(
             item_uid UNINDEXED,
             turn_uid UNINDEXED,
             searchable_text
         );",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    #[test]
    fn migration_creates_history_tables_and_is_idempotent() {
        let (_dir, db) = test_support::open_db();
        let conn = db.connect().unwrap();
        for table in [
            "coordinator_history_sessions",
            "coordinator_history_turns",
            "coordinator_history_turn_products",
            "coordinator_history_items",
            "coordinator_history_fts",
        ] {
            let exists: i64 = conn
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = ?1", [table], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(exists, 1, "{table} missing after fresh init");
        }
        // Re-running the migration body must not error or duplicate rows.
        migrate(&conn).unwrap();
        let ledger: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                [MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ledger, 1);
    }
}
