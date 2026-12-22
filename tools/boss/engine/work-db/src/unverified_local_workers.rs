//! Storage support for recovering local executions whose worker cannot be
//! verified at engine startup.
//!
//! A local run row is created before its tmux identity is persisted, so an
//! engine restart inside that window leaves an execution that is recorded as
//! running with no pane to find. The startup scan in
//! `boss_engine::unverified_local_workers` decides, per execution, whether such
//! a row still has a live process or is a spawn that never completed; this
//! module supplies the candidate query, the per-execution terminalization, and
//! the migration that clears the global dispatch hold earlier builds stored.
//! No state of one execution gates dispatch of any other.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

use super::WorkDb;

/// `metadata` key under which earlier builds persisted the global
/// local-dispatch hold.
const LEGACY_HOLD_METADATA_KEY: &str = "local_worker_startup_quarantine";

/// `work_attention_items.kind` earlier builds filed alongside the hold.
const LEGACY_HOLD_ATTENTION_KIND: &str = "local_worker_startup_quarantine";

/// Migration id for [`migrate_clear_legacy_dispatch_hold`].
pub(super) const CLEAR_LEGACY_HOLD_MIGRATION_ID: &str = "20261130_1700_clear_local_dispatch_hold";

/// Reason recorded on an execution whose spawn was cut short by an engine
/// restart and whose worker left no trace.
pub const INTERRUPTED_SPAWN_REASON: &str = "worker spawn interrupted: no pane found after engine restart";

/// Drop the stored local-dispatch hold and resolve its attention items, so an
/// engine that was holding dispatch when this build ships is unblocked by
/// installing it. Idempotent: a database that never held anything is left
/// untouched.
pub(super) fn migrate_clear_legacy_dispatch_hold(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM metadata WHERE key = ?1", [LEGACY_HOLD_METADATA_KEY])?;
    conn.execute(
        "UPDATE work_attention_items SET status = 'resolved', resolved_at = ?2
         WHERE kind = ?1 AND status != 'resolved'",
        rusqlite::params![LEGACY_HOLD_ATTENTION_KIND, super::now_string()],
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Executions whose latest run is local and lacks a complete tmux identity,
    /// as `(execution_id, work_item_id)` pairs. Includes live rows and interrupted
    /// spawns orphaned by an earlier startup that still hold their lease, so a
    /// restart between orphaning and release cannot strand their work.
    ///
    /// Parked and pre-dispatch states (`waiting_review`, `waiting_merge`,
    /// `waiting_dependency`, `queued`, `ready`, `claimed`) are excluded —
    /// their worker has already exited by design or has not started yet, matching
    /// [`boss_protocol::ExecutionStatus::is_live`].
    pub fn local_workers_without_tmux_identity(&self) -> Result<Vec<(String, String)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT e.id, e.work_item_id FROM work_executions e
             JOIN work_runs r ON r.id = (
                 SELECT latest.id FROM work_runs latest WHERE latest.execution_id = e.id
                 ORDER BY latest.created_at DESC, latest.id DESC LIMIT 1
             )
             WHERE (e.status IN ('running', 'waiting_human')
                    OR (e.status = 'orphaned' AND e.last_error = ?1 AND e.cube_lease_id IS NOT NULL))
               AND r.host_id = 'local'
               AND (r.tmux_session_name IS NULL OR r.tmux_spawn_token IS NULL OR r.tmux_server_label IS NULL)",
        )?;
        stmt.query_map([INTERRUPTED_SPAWN_REASON], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Epoch seconds of the newest durable write (`created_at`, `started_at`,
    /// `finished_at`) on `execution_id`'s latest local run row, or `None` when
    /// no local run exists. Used at startup to prove a pre-reboot run dead
    /// even if its recorded pid has since been recycled by the OS.
    pub fn latest_local_run_last_write_epoch(&self, execution_id: &str) -> Result<Option<i64>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT MAX(
                 CAST(created_at AS INTEGER),
                 CAST(COALESCE(started_at, '0') AS INTEGER),
                 CAST(COALESCE(finished_at, '0') AS INTEGER)
             ) FROM work_runs
             WHERE execution_id = ?1 AND host_id = 'local'
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            [execution_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()
        .map(Option::flatten)
        .map_err(Into::into)
    }

    /// Terminalize one execution whose spawn was interrupted by an engine
    /// restart: release its persona and mark it `orphaned` with
    /// [`INTERRUPTED_SPAWN_REASON`]. The startup caller must preserve and release
    /// the workspace through the inferred-death gates: a no-pid row cannot
    /// initiate its own release from the ordinary lease sweep.
    pub fn reap_interrupted_local_spawn(&self, execution_id: &str) -> Result<crate::WorkExecution> {
        if let Err(error) = self.release_persona(execution_id) {
            tracing::error!(execution_id, %error, "startup: could not release persona of interrupted spawn");
        }
        self.mark_execution_orphaned(execution_id, INTERRUPTED_SPAWN_REASON)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkDbTestCreators;
    use crate::{CreateChoreInput, RequestExecutionInput};

    #[test]
    fn upgrade_clears_a_stored_hold_and_its_attention_so_dispatch_works() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        let product_id = crate::test_support::create_product(&db);
        let held = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name("held")
                    .build(),
            )
            .unwrap();
        db.set_metadata(
            LEGACY_HOLD_METADATA_KEY,
            &serde_json::json!({"executions": {"exec_historical": held.id}, "scan_error": null}).to_string(),
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_attention_items
                     (id, execution_id, work_item_id, kind, status, title, body_markdown, created_at)
                 VALUES ('attn_hold', NULL, ?1, ?2, 'open', 'held', 'held', '2026-01-01T00:00:00Z')",
                rusqlite::params![held.id, LEGACY_HOLD_ATTENTION_KIND],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM schema_migrations WHERE id = ?1",
                [CLEAR_LEGACY_HOLD_MIGRATION_ID],
            )
            .unwrap();
        drop(db);

        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();

        assert_eq!(upgraded.get_metadata(LEGACY_HOLD_METADATA_KEY).unwrap(), None);
        let status: String = upgraded
            .connect()
            .unwrap()
            .query_row(
                "SELECT status FROM work_attention_items WHERE id = 'attn_hold'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "resolved");
        // Dispatch needs no manual step: both the previously held task and an
        // unrelated one can be requested straight away.
        let other = upgraded
            .create_chore(CreateChoreInput::builder().product_id(product_id).name("other").build())
            .unwrap();
        for id in [held.id, other.id] {
            upgraded
                .request_execution(RequestExecutionInput::builder().work_item_id(id).build())
                .unwrap();
        }
        drop(dir);
    }

    #[test]
    fn upgrade_is_a_no_op_on_a_database_that_never_held_dispatch() {
        let (_dir, db) = crate::test_support::open_db();
        {
            let conn = db.connect().unwrap();
            migrate_clear_legacy_dispatch_hold(&conn).unwrap();
            migrate_clear_legacy_dispatch_hold(&conn).unwrap();
        }
        assert_eq!(db.get_metadata(LEGACY_HOLD_METADATA_KEY).unwrap(), None);
    }

    #[test]
    fn candidates_are_non_terminal_local_runs_without_a_tmux_identity() {
        let (_dir, db) = crate::test_support::open_db();
        assert!(db.local_workers_without_tmux_identity().unwrap().is_empty());
        let product_id = crate::test_support::create_product(&db);
        let chore = db
            .create_chore(CreateChoreInput::builder().product_id(product_id).name("c").build())
            .unwrap();
        let execution = db
            .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
            .unwrap();
        db.start_execution_run(
            &execution.id,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            "/tmp/workspace",
        )
        .unwrap();
        assert_eq!(
            db.local_workers_without_tmux_identity().unwrap(),
            vec![(execution.id.clone(), chore.id)]
        );
        db.mark_execution_orphaned(&execution.id, "gone").unwrap();
        assert!(db.local_workers_without_tmux_identity().unwrap().is_empty());
    }

    #[test]
    fn parked_and_pre_dispatch_executions_are_not_candidates() {
        let (_dir, db) = crate::test_support::open_db();
        let product_id = crate::test_support::create_product(&db);
        let non_live_statuses = [
            "queued",
            "ready",
            "waiting_dependency",
            "claimed",
            "waiting_review",
            "waiting_merge",
        ];
        for status in non_live_statuses {
            let chore = db
                .create_chore(
                    CreateChoreInput::builder()
                        .product_id(product_id.clone())
                        .name(format!("parked-{status}"))
                        .build(),
                )
                .unwrap();
            let execution = db
                .request_execution(RequestExecutionInput::builder().work_item_id(chore.id).build())
                .unwrap();
            db.start_execution_run(
                &execution.id,
                "worker-1",
                "repo",
                "lease",
                "workspace",
                "/tmp/workspace",
            )
            .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = ?1 WHERE id = ?2",
                    rusqlite::params![status, execution.id],
                )
                .unwrap();
        }
        assert!(
            db.local_workers_without_tmux_identity().unwrap().is_empty(),
            "parked and pre-dispatch executions must not be reaped as interrupted spawns"
        );

        let waiting_human_chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("waiting-human")
                    .build(),
            )
            .unwrap();
        let waiting_human_exec = db
            .request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(waiting_human_chore.id.clone())
                    .build(),
            )
            .unwrap();
        db.start_execution_run(
            &waiting_human_exec.id,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            "/tmp/workspace",
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'waiting_human' WHERE id = ?1",
                [&waiting_human_exec.id],
            )
            .unwrap();
        assert_eq!(
            db.local_workers_without_tmux_identity().unwrap(),
            vec![(waiting_human_exec.id, waiting_human_chore.id)]
        );
    }

    #[test]
    fn latest_local_run_last_write_epoch_reads_newest_timestamp() {
        let (_dir, db) = crate::test_support::open_db();
        assert_eq!(db.latest_local_run_last_write_epoch("missing").unwrap(), None);
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
             VALUES ('exec-1', 'wi-1', 'chore_implementation', 'running', 'https://github.com/test/repo', '100')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, started_at, finished_at, host_id)
             VALUES ('run-1', 'exec-1', 'worker-1', 'running', '100', '250', '400', 'local')",
            [],
        )
        .unwrap();
        drop(conn);
        assert_eq!(db.latest_local_run_last_write_epoch("exec-1").unwrap(), Some(400));
    }
}
