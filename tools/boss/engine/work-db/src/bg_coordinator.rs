//! Durable identity and bounded queue reads for the unattended coordinator.
use super::*;
use crate::gatekeeper::{GATEKEEPER_EVENT_SELECT, map_gatekeeper_event};
use boss_protocol::GatekeeperEvent;

const RECORD: &str = "bg_coordinator.session";
pub(crate) const AVAILABLE: &str = "bg_coordinator.available";
pub(super) const MIGRATION_ID: &str = "20261204_1824_background_coordinator_session_index";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS gatekeeper_events_by_generation_state
        ON gatekeeper_events(coordinator_spawn_token, state) WHERE coordinator_spawn_token IS NOT NULL;",
    )?;
    Ok(())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct BgCoordinatorRecord {
    pub spawn_token: String,
    pub generation_id: String,
    pub model: String,
    pub pane_id: Option<String>,
    pub started_at: i64,
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn bg_coordinator_record(&self) -> Result<Option<BgCoordinatorRecord>> {
        self.get_metadata(RECORD)?
            .map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }

    pub fn save_bg_coordinator_record(&self, record: &BgCoordinatorRecord) -> Result<()> {
        self.set_metadata(RECORD, &serde_json::to_string(record)?)
    }

    /// Written before ingress starts and whenever hosting health changes.
    /// Ingress reads this in its own transaction, including completion paths.
    pub fn set_bg_coordinator_available(&self, available: bool) -> Result<()> {
        self.set_metadata(AVAILABLE, if available { "true" } else { "false" })
    }

    pub fn active_bg_coordinator_events(&self) -> Result<Vec<GatekeeperEvent>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "{GATEKEEPER_EVENT_SELECT} WHERE state IN ('queued', 'evaluating') ORDER BY created_at, id"
        ))?;
        collect_rows(stmt.query_map([], map_gatekeeper_event)?)
    }

    pub fn bg_coordinator_finished_count(&self, spawn_token: &str) -> Result<u64> {
        Ok(self.connect()?.query_row(
            "SELECT COUNT(*) FROM gatekeeper_events WHERE coordinator_spawn_token = ?1 AND state IN ('resolved', 'passthrough')",
            [spawn_token],
            |row| row.get(0),
        )?)
    }

    pub fn bg_coordinator_peak_context(&self, spawn_token: &str) -> Result<u64> {
        Ok(self.connect()?.query_row(
            "SELECT COALESCE(MAX(peak_context_tokens), 0) FROM coordinator_usage_slices WHERE spawn_token = ?1",
            [spawn_token],
            |row| row.get(0),
        )?)
    }
}

pub(crate) fn unavailable(conn: &Connection) -> Result<bool> {
    // An absent marker preserves the standalone DB API's routing semantics.
    // Engine startup explicitly closes ingress until preflight/adoption succeeds.
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value FROM metadata WHERE key = ?1), 'true') <> 'true'",
        [AVAILABLE],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_index_is_installed_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        db.connect()
            .unwrap()
            .execute_batch("DROP INDEX gatekeeper_events_by_generation_state")
            .unwrap();
        db.connect()
            .unwrap()
            .execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
            .unwrap();
        drop(db);
        let db = WorkDb::open(dir.path().join("state.db")).unwrap();
        let plan: String = db.connect().unwrap().query_row(
            "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM gatekeeper_events WHERE coordinator_spawn_token = 'generation' AND state IN ('resolved', 'passthrough')",
            [], |row| row.get(3)).unwrap();
        assert!(plan.contains("gatekeeper_events_by_generation_state"), "{plan}");
    }

    #[test]
    fn background_identity_does_not_overwrite_interactive_identity() {
        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "interactive", "opus", None)
            .unwrap();
        db.save_bg_coordinator_record(&BgCoordinatorRecord {
            spawn_token: "background".into(),
            generation_id: "generation".into(),
            model: "opus".into(),
            pane_id: None,
            started_at: 1,
        })
        .unwrap();
        assert_eq!(db.bg_coordinator_record().unwrap().unwrap().spawn_token, "background");
        assert_eq!(
            db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
            "interactive"
        );
        assert_eq!(db.bg_coordinator_peak_context("background").unwrap(), 0);
        assert_eq!(db.bg_coordinator_finished_count("background").unwrap(), 0);
        let product = crate::test_support::create_product(&db);
        for (idx, state) in ["evaluating", "resolved", "passthrough"].into_iter().enumerate() {
            let task = crate::test_support::create_active_chore(&db, &product, &format!("item-{idx}"));
            let exec = crate::test_support::create_execution_started_now(&db, &task);
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, created_at,
                     original_payload_json, state, task_description_sha256, task_snapshot_updated_at,
                     trigger_kind, coordinator_spawn_token)
                     VALUES (?1, ?2, ?3, ?4, '100', '{}', ?5, 'sha', '100', 'live_blocked', 'background')",
                    params![format!("ev-{idx}"), task, product, exec, state],
                )
                .unwrap();
        }
        assert_eq!(db.bg_coordinator_finished_count("background").unwrap(), 2);
        for available in [false, true] {
            db.set_bg_coordinator_available(available).unwrap();
            assert_eq!(unavailable(&db.connect().unwrap()).unwrap(), !available);
        }
    }
}
