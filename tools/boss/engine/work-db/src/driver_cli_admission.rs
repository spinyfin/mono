//! CLI admission observations are independent of provider quota holds.
use super::*;
use std::collections::BTreeMap;
const KEY: &str = "driver_cli_admission";
const FLAG: &str = "driver_cli_admission_enabled";

pub(crate) fn refusals(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let enabled: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [FLAG], |r| r.get(0))
        .optional()?;
    if enabled.as_deref() == Some("false") {
        return Ok(BTreeMap::new());
    }
    load(conn)
}
fn load(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [KEY], |r| r.get(0))
        .optional()?;
    raw.map(|v| serde_json::from_str(&v).map_err(Into::into))
        .unwrap_or_else(|| Ok(BTreeMap::new()))
}
#[work_db_boundary::instrument]
impl WorkDb {
    pub fn set_driver_cli_admission_enabled(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![FLAG, enabled.to_string()],
        )?;
        if !enabled {
            release_admission_waits(&conn)?;
        }
        Ok(())
    }
    pub fn driver_cli_refusals(&self) -> Result<BTreeMap<String, String>> {
        let conn = self.connect()?;
        load(&conn)
    }
    pub fn record_driver_cli_admission(&self, driver: &str, refusal: Option<&str>) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut entries = load(&tx)?;
        let recovered = refusal.is_none() && entries.contains_key(driver);
        if let Some(reason) = refusal {
            entries.insert(driver.into(), reason.into());
        } else {
            entries.remove(driver);
        }
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![KEY, serde_json::to_string(&entries)?],
        )?;
        if recovered {
            release_admission_waits(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }
    /// Inconclusive observations never change the last known admission state.
    pub fn record_cli_admission_observation(&self, driver: &str, observation: anyhow::Result<()>) -> Result<()> {
        match observation {
            Ok(()) => self.record_driver_cli_admission(driver, None),
            Err(error) if boss_engine_driver::is_definite_cli_refusal(&error) => {
                self.record_driver_cli_admission(driver, Some(&format!("{error:#}")))
            }
            Err(error) => {
                tracing::warn!(
                    driver,
                    ?error,
                    "CLI admission observation inconclusive; retaining previous state"
                );
                Ok(())
            }
        }
    }
    /// Conditions concern only drivers allocated traffic or explicitly pinned work.
    pub fn relevant_driver_cli_refusals(&self) -> Result<BTreeMap<String, String>> {
        let conn = self.connect()?;
        let split = super::driver_allocation::load_driver_traffic_split_conn(&conn)?;
        // Flag-gated: with admission off nothing is observed or routed on.
        let mut entries = refusals(&conn)?;
        let mut relevant = std::collections::BTreeSet::new();
        let mut stmt = conn.prepare("SELECT DISTINCT COALESCE(t.driver, p.default_driver) FROM tasks t LEFT JOIN products p ON p.id=t.product_id WHERE t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')")?;
        for driver in stmt.query_map([], |row| row.get::<_, Option<String>>(0))? {
            if let Some(driver) = driver? {
                relevant.insert(driver);
            }
        }
        entries.retain(|driver, _| split.share_for(driver).unwrap_or(0) > 0 || relevant.contains(driver));
        Ok(entries)
    }
    /// Run bounded driver-owned checks outside worker launch; successful checks clear refusals.
    pub fn refresh_driver_cli_admission(&self, driver: &str) -> Result<()> {
        let driver_impl = boss_engine_driver::DriverRegistry::shared().require(driver)?;
        self.record_cli_admission_observation(driver, driver_impl.check_cli_admission())
    }
}

fn release_admission_waits(conn: &Connection) -> Result<()> {
    conn.execute("UPDATE work_executions SET dispatch_not_before=NULL, dispatch_not_before_source=NULL, dispatch_wait_reason=NULL WHERE dispatch_not_before_source='driver_cli_admission'", [])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::open_db;
    #[test]
    fn inconclusive_observations_preserve_both_admitted_and_refused_states() {
        let (_dir, db) = open_db();
        for previous in [None, Some("sign in on the host")] {
            db.record_driver_cli_admission("grok", previous).unwrap();
            for error in [
                anyhow::anyhow!("probe timeout"),
                std::io::Error::other("scratch directory unavailable").into(),
                boss_engine_driver::kiro::classify_error::KiroPreflightError::network_failure("offline").into(),
            ] {
                db.record_cli_admission_observation("grok", Err(error)).unwrap();
                assert_eq!(
                    db.driver_cli_refusals().unwrap().get("grok").map(String::as_str),
                    previous
                );
            }
        }
        db.record_cli_admission_observation("grok", Ok(())).unwrap();
        assert!(db.driver_cli_refusals().unwrap().is_empty());
    }

    #[test]
    fn unused_driver_is_excluded_without_a_condition_until_pinned() {
        use crate::test_support::{create_test_chore, create_test_product};
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        db.record_driver_cli_admission("kiro", Some("install kiro-cli"))
            .unwrap();
        assert!(db.relevant_driver_cli_refusals().unwrap().is_empty());
        assert!(crate::driver_exhaustion::available_drivers(&db.connect().unwrap(), &["kiro"], None).is_err());
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "pinned admission condition");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='kiro' WHERE id=?1", [&task.id])
            .unwrap();
        assert!(db.relevant_driver_cli_refusals().unwrap().contains_key("kiro"));
        db.record_cli_admission_observation("kiro", Ok(())).unwrap();
        assert!(db.relevant_driver_cli_refusals().unwrap().is_empty());
    }

    #[test]
    fn refused_driver_routes_around_and_pins_wait_until_recovery_or_flag_off() {
        let (_dir, db) = open_db();
        let split = boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50);
        db.set_driver_traffic_split(split).unwrap();
        let reason = "observed CLI 2; only CLI 1 admitted";
        db.record_driver_cli_admission("claude", Some(reason)).unwrap();
        assert_eq!(db.driver_cli_refusals().unwrap()["claude"], reason);
        let availability = db.driver_availability().unwrap();
        assert_eq!(availability.effective.unwrap().share_for("claude"), Some(0));
        assert_eq!(availability.effective.unwrap().share_for("agy"), Some(100));
        assert!(availability.exclusions.iter().any(|v| v.contains(reason)));
        let conn = db.connect().unwrap();
        let err = crate::driver_exhaustion::available_drivers(&conn, &["claude"], None).unwrap_err();
        assert!(err.to_string().contains(reason));
        drop(conn);
        db.set_review_quota_hold(false).unwrap();
        let conn = db.connect().unwrap();
        assert!(crate::driver_exhaustion::available_drivers_for_review_pool(&conn, &["claude"], None).is_err());
        drop(conn);
        db.set_driver_cli_admission_enabled(false).unwrap();
        assert_eq!(db.driver_availability().unwrap().effective, Some(split));
        assert!(crate::driver_exhaustion::available_drivers(&db.connect().unwrap(), &["claude"], None).is_ok());
        db.set_driver_cli_admission_enabled(true).unwrap();
        db.record_driver_cli_admission("claude", None).unwrap();
        assert!(db.driver_cli_refusals().unwrap().is_empty());
        assert_eq!(db.driver_availability().unwrap().effective, Some(split));
    }
    #[test]
    fn pinned_execution_is_held_and_released_when_admission_recovers() {
        use crate::test_support::{create_test_chore_manual, create_test_product};
        for driver in ["kiro", "agy", "agy-3p", "grok"] {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            let task = create_test_chore_manual(&db, &product.id, "pinned admission");
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET driver=?2 WHERE id=?1", params![task.id, driver])
                .unwrap();
            db.record_cli_admission_observation(
                driver,
                Err(boss_engine_driver::DriverCredentialsUnavailable::new(driver, "fixture sign-in refusal").into()),
            )
            .unwrap();
            let prepared = db
                .prepare_board_execution(
                    boss_protocol::RequestExecutionInput::builder()
                        .work_item_id(&task.id)
                        .build(),
                    |_| false,
                )
                .unwrap();
            assert!(!prepared.claimed);
            assert!(prepared.rollback.is_none());
            let execution = prepared.execution;
            assert_eq!(execution.status, ExecutionStatus::Ready);
            let displayed = crate::queued_wait::for_execution(
                &db.connect().unwrap(),
                Some(&execution),
                boss_engine_utils::epoch_time::now_epoch_secs(),
            )
            .unwrap();
            assert_eq!(displayed.reason.as_deref(), Some("driver_cli_admission"));
            assert!(displayed.label.unwrap().contains("fixture sign-in refusal"));
            assert!(
                execution
                    .dispatch_wait_reason
                    .as_deref()
                    .unwrap()
                    .contains("fixture sign-in refusal")
            );
            assert_eq!(
                db.claim_execution_for_dispatch(&execution.id).unwrap(),
                DispatchClaimOutcome::Rejected
            );
            db.record_cli_admission_observation(driver, Ok(())).unwrap();
            assert_eq!(
                db.claim_execution_for_dispatch(&execution.id).unwrap(),
                DispatchClaimOutcome::Won
            );
        }
    }
}
