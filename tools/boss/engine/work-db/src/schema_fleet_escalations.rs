use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261218_2335_fleet_escalations";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS fleet_escalations (
            id TEXT PRIMARY KEY,
            episode_id TEXT NOT NULL REFERENCES fleet_episodes(id),
            condition_kind TEXT NOT NULL,
            scope_json TEXT NOT NULL,
            condition_json TEXT NOT NULL,
            reviewer_note TEXT NOT NULL,
            source TEXT NOT NULL DEFAULT 'reviewer'
                CHECK (source IN ('reviewer', 'engine_alone')),
            status TEXT NOT NULL
                CHECK (status IN ('would_have_fired', 'delivered', 'withdrawn')),
            requested_at INTEGER NOT NULL,
            delivered_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS fleet_escalations_by_episode
            ON fleet_escalations(episode_id, requested_at DESC);
        CREATE INDEX IF NOT EXISTS fleet_escalations_by_requested_at
            ON fleet_escalations(requested_at DESC);

        CREATE TABLE IF NOT EXISTS fleet_escalation_refusals (
            id TEXT PRIMARY KEY,
            episode_id TEXT NOT NULL,
            condition_kind TEXT,
            reason TEXT NOT NULL,
            detail TEXT NOT NULL,
            reviewer_note TEXT NOT NULL,
            refused_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS fleet_escalation_refusals_by_refused_at
            ON fleet_escalation_refusals(refused_at DESC);",
    )?;
    if !crate::schema_init::table_has_column(conn, "fleet_episodes", "escalation_requeued_at")? {
        conn.execute(
            "ALTER TABLE fleet_episodes ADD COLUMN escalation_requeued_at INTEGER",
            [],
        )?;
    }
    Ok(())
}
