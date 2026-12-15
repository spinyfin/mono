use super::*;

pub(crate) const MIGRATION_ID: &str = "20261215_0403_coordinator_history";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_history_sessions (
            session_id          TEXT PRIMARY KEY,
            source_kind         TEXT NOT NULL,
            generation_id       TEXT UNIQUE,
            provider_session_id TEXT,
            driver              TEXT NOT NULL,
            spawn_token         TEXT,
            start_reason        TEXT,
            handoff_write_id    TEXT,
            source_key          TEXT NOT NULL UNIQUE,
            started_at          INTEGER NOT NULL,
            ended_at            INTEGER
        );

        CREATE TABLE IF NOT EXISTS coordinator_history_turns (
            turn_uid                 TEXT PRIMARY KEY,
            session_id               TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,
            turn_seq                 INTEGER NOT NULL,
            primary_product_id       TEXT REFERENCES products(id),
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
            product_id  TEXT NOT NULL REFERENCES products(id),
            PRIMARY KEY (turn_uid, product_id)
        );
        CREATE INDEX IF NOT EXISTS idx_coord_hist_turn_products_by_product
            ON coordinator_history_turn_products(product_id, turn_uid);

        CREATE TABLE IF NOT EXISTS coordinator_history_items (
            item_uid        TEXT PRIMARY KEY,
            session_id      TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,
            turn_uid        TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
            item_id         TEXT NOT NULL,
            item_seq        INTEGER NOT NULL,
            created_at      INTEGER NOT NULL,
            item_kind       TEXT NOT NULL,
            item_json       TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_coord_hist_items_session_seq
            ON coordinator_history_items(session_id, item_seq);
        CREATE INDEX IF NOT EXISTS idx_coord_hist_items_turn_seq
            ON coordinator_history_items(turn_uid, item_seq);
        CREATE INDEX IF NOT EXISTS idx_coord_hist_items_created
            ON coordinator_history_items(created_at DESC, item_seq DESC);

        CREATE VIRTUAL TABLE IF NOT EXISTS coordinator_history_fts USING fts5(
            item_uid UNINDEXED,
            turn_uid UNINDEXED,
            searchable_text
        );",
    )?;
    Ok(())
}
