use crate::{Connection, Result};

pub(crate) const MIGRATION_ID: &str = "20270101_1931_runbook_runs_and_steps";
pub(crate) const STEP_TITLE_ACTOR_MIGRATION_ID: &str = "20270102_1110_runbook_step_title_and_actor";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE runbook_runs (
            id TEXT PRIMARY KEY NOT NULL,
            work_item_id TEXT NOT NULL REFERENCES tasks(id),
            target_key TEXT NOT NULL DEFAULT '',
            source_kind TEXT NOT NULL CHECK(source_kind IN ('inline_description', 'repo_doc')),
            source_path TEXT,
            definition_sha256 TEXT NOT NULL,
            created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
            UNIQUE(work_item_id, target_key)
        );
        CREATE TABLE runbook_step_states (
            run_id TEXT NOT NULL REFERENCES runbook_runs(id),
            step_id TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN (
                'BLOCKED', 'READY', 'AWAITING_APPROVAL', 'AGENT_RUNNING', 'CHECKING',
                'CHECKED', 'FAILED', 'REGRESSED', 'UNVERIFIABLE_DONE')),
            check_kind TEXT NOT NULL,
            check_fingerprint_sha256 TEXT NOT NULL,
            check_stale INTEGER NOT NULL DEFAULT 0,
            active INTEGER NOT NULL DEFAULT 1,
            ordinal INTEGER NOT NULL,
            after_json TEXT NOT NULL,
            act_fingerprint_sha256 TEXT,
            last_checked_at TEXT, satisfied_at TEXT, regressed_at TEXT,
            evidence_summary TEXT, evidence_detail_json TEXT, failure_reason TEXT,
            claimed_by TEXT, claimed_at TEXT, claim_note TEXT,
            handback_json TEXT, pending_proposal_json TEXT,
            updated_at TEXT NOT NULL,
            PRIMARY KEY(run_id, step_id)
        );
        CREATE TABLE runbook_step_events (
            id TEXT PRIMARY KEY NOT NULL,
            run_id TEXT NOT NULL,
            step_id TEXT NOT NULL,
            event_kind TEXT NOT NULL,
            actor TEXT NOT NULL,
            proposal_sha256 TEXT,
            summary TEXT NOT NULL,
            detail_json TEXT,
            created_at TEXT NOT NULL,
            FOREIGN KEY(run_id, step_id) REFERENCES runbook_step_states(run_id, step_id)
        );
        CREATE INDEX runbook_step_events_history
            ON runbook_step_events(run_id, step_id, created_at);
        CREATE TRIGGER runbook_step_board_insert AFTER INSERT ON runbook_step_states BEGIN
            INSERT INTO board_changes(item_id, source)
                SELECT work_item_id, 'tasks' FROM runbook_runs WHERE id = NEW.run_id;
        END;
        CREATE TRIGGER runbook_step_board_update AFTER UPDATE ON runbook_step_states BEGIN
            INSERT INTO board_changes(item_id, source)
                SELECT work_item_id, 'tasks' FROM runbook_runs WHERE id = NEW.run_id;
        END;",
    )?;
    Ok(())
}

pub(crate) fn migrate_step_title_and_actor(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "ALTER TABLE runbook_step_states ADD COLUMN title TEXT NOT NULL DEFAULT '';
         ALTER TABLE runbook_step_states ADD COLUMN actor TEXT NOT NULL DEFAULT '';",
    )?;
    Ok(())
}
