use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261215_1609_fleet_episodes";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS fleet_episodes (
            id TEXT PRIMARY KEY,
            condition_kind TEXT NOT NULL,
            scope_json TEXT NOT NULL,
            condition_json TEXT NOT NULL,
            opened_at INTEGER NOT NULL,
            closed_at INTEGER,
            review_state TEXT NOT NULL DEFAULT 'suppressed'
                CHECK (review_state IN ('suppressed', 'queued', 'evaluating', 'reviewed')),
            coordinator_spawn_token TEXT,
            review_started_at INTEGER,
            evaluation_attempts INTEGER NOT NULL DEFAULT 0,
            reviewed_at INTEGER,
            review_decision TEXT CHECK (review_decision IN ('acted', 'waited', 'escalated')),
            decision_summary TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS fleet_episodes_one_active_scope
            ON fleet_episodes(condition_kind, scope_json) WHERE closed_at IS NULL;
        CREATE INDEX IF NOT EXISTS fleet_episodes_review_queue ON fleet_episodes(review_state, opened_at)
            WHERE closed_at IS NULL;
        CREATE INDEX IF NOT EXISTS fleet_episodes_by_reviewer ON fleet_episodes(coordinator_spawn_token, review_state)
            WHERE coordinator_spawn_token IS NOT NULL;
        CREATE TABLE IF NOT EXISTS fleet_episode_actions (
            id TEXT PRIMARY KEY,
            gatekeeper_event_id TEXT NOT NULL REFERENCES fleet_episodes(id),
            action_kind TEXT NOT NULL,
            target_id TEXT NOT NULL,
            detail_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS fleet_episode_actions_by_episode ON fleet_episode_actions(gatekeeper_event_id, created_at);",
    )?;
    Ok(())
}
