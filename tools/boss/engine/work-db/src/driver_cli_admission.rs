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
    /// Run bounded driver-owned checks outside worker launch; successful checks clear refusals.
    pub fn refresh_driver_cli_admission(&self, driver: &str) -> Result<()> {
        let driver_impl = boss_engine_driver::DriverRegistry::shared().require(driver)?;
        let refusal = driver_impl
            .check_cli_admission()
            .err()
            .map(|error| format!("{error:#}"));
        self.record_driver_cli_admission(driver, refusal.as_deref())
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
        use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product};
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "pinned admission");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='kiro' WHERE id=?1", [&task.id])
            .unwrap();
        db.record_driver_cli_admission("kiro", Some("kiro-cli version refused"))
            .unwrap();
        let execution = create_ready_chore_execution(&db, &task.id);
        assert!(
            execution
                .dispatch_wait_reason
                .as_deref()
                .unwrap()
                .contains("kiro-cli version refused")
        );
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
        db.record_driver_cli_admission("kiro", None).unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        );
    }
}
