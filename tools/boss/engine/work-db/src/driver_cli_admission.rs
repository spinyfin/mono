//! CLI admission observations are independent of provider quota holds.
use super::*;
use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION;
use std::collections::{BTreeMap, BTreeSet};
const KEY: &str = "driver_cli_admission";
const LAUNCH_KEY: &str = "driver_cli_launch_refusals";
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
    let mut entries = load_key(conn, KEY)?;
    entries.extend(load_key(conn, LAUNCH_KEY)?);
    Ok(entries)
}
fn load_key(conn: &Connection, key: &str) -> Result<BTreeMap<String, String>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [key], |r| r.get(0))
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
    /// A verified launch (or explicit reset) can clear launch-only refusals too.
    pub fn record_driver_cli_admission(&self, driver: &str, refusal: Option<&str>) -> Result<()> {
        self.update_cli_admission(driver, refusal, true, KEY)
    }
    fn update_cli_admission(&self, driver: &str, refusal: Option<&str>, clear_launch: bool, key: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previously_refused = load(&tx)?.contains_key(driver);
        write_entry(&tx, key, driver, refusal)?;
        if clear_launch {
            write_entry(&tx, LAUNCH_KEY, driver, None)?;
        }
        if previously_refused && !load(&tx)?.contains_key(driver) {
            release_admission_waits(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }
    /// A CLI/auth probe cannot establish that an unsupported KAS has recovered.
    /// Preserve its evidence until a successful launch (with admission disabled)
    /// verifies the agent server, or an explicit admission reset is requested.
    pub fn record_launch_only_cli_refusal(&self, driver: &str, error: &anyhow::Error) -> Result<bool> {
        let launch_only = error.chain().any(|cause| {
            cause
                .downcast_ref::<boss_engine_driver::kiro::classify_error::KiroPreflightError>()
                .is_some_and(|error| error.requires_launch_verification)
        });
        if launch_only {
            self.update_cli_admission(driver, Some(&format!("{error:#}")), false, LAUNCH_KEY)?;
        }
        Ok(launch_only)
    }
    /// Inconclusive observations never change the last known admission state.
    pub fn record_cli_admission_observation(&self, driver: &str, observation: anyhow::Result<()>) -> Result<()> {
        match observation {
            Ok(()) => self.update_cli_admission(driver, None, false, KEY),
            Err(error) if boss_engine_driver::is_definite_cli_refusal(&error) => {
                self.update_cli_admission(driver, Some(&format!("{error:#}")), false, KEY)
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
        let relevant = self.relevant_cli_admission_drivers()?;
        let conn = self.connect()?;
        let mut entries = refusals(&conn)?;
        entries.retain(|driver, _| relevant.contains(driver));
        Ok(entries)
    }
    /// Share-bearing drivers and drivers pinned by live work share one relevance query.
    pub fn relevant_cli_admission_drivers(&self) -> Result<BTreeSet<String>> {
        let conn = self.connect()?;
        let split = super::driver_allocation::load_driver_traffic_split_conn(&conn)?;
        let mut relevant: BTreeSet<String> = boss_engine_driver::DriverRegistry::shared()
            .slugs()
            .filter(|driver| split.share_for(driver).unwrap_or(0) > 0)
            .map(str::to_owned)
            .collect();
        let mut stmt = conn.prepare("SELECT DISTINCT COALESCE(t.driver, p.default_driver) FROM tasks t LEFT JOIN products p ON p.id=t.product_id WHERE t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')")?;
        for driver in stmt.query_map([], |row| row.get::<_, Option<String>>(0))? {
            if let Some(driver) = driver? {
                relevant.insert(driver);
            }
        }
        Ok(relevant)
    }
    pub fn driver_cli_admission_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        let enabled: Option<String> = conn
            .query_row("SELECT value FROM metadata WHERE key=?1", [FLAG], |r| r.get(0))
            .optional()?;
        Ok(enabled.as_deref() != Some("false"))
    }
    /// Bound the await and store only timely results while admission is enabled.
    pub async fn refresh_driver_cli_admission(&self, driver: &str) -> Result<()> {
        if !self.driver_cli_admission_enabled()? {
            return Ok(());
        }
        let driver_impl = boss_engine_driver::DriverRegistry::shared().require(driver)?;
        let probe = tokio::task::spawn_blocking(move || driver_impl.check_cli_admission());
        self.complete_cli_admission_probe(driver, probe).await
    }
    async fn complete_cli_admission_probe(
        &self,
        driver: &str,
        probe: tokio::task::JoinHandle<anyhow::Result<()>>,
    ) -> Result<()> {
        let observation = tokio::time::timeout(std::time::Duration::from_secs(60), probe).await??;
        if self.driver_cli_admission_enabled()? {
            self.record_cli_admission_observation(driver, observation)?;
        }
        Ok(())
    }
}

fn write_entry(conn: &Connection, key: &str, driver: &str, refusal: Option<&str>) -> Result<()> {
    let mut entries = load_key(conn, key)?;
    if let Some(reason) = refusal {
        entries.insert(driver.into(), reason.into());
    } else {
        entries.remove(driver);
    }
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, serde_json::to_string(&entries)?],
    )?;
    Ok(())
}

fn release_admission_waits(conn: &Connection) -> Result<()> {
    conn.execute("UPDATE work_executions SET dispatch_not_before=NULL, dispatch_not_before_source=NULL, dispatch_wait_reason=NULL WHERE dispatch_not_before_source=?1", [DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::open_db;
    #[tokio::test]
    async fn disabled_admission_does_not_even_resolve_the_driver() {
        let (_dir, db) = open_db();
        db.set_driver_cli_admission_enabled(false).unwrap();
        db.refresh_driver_cli_admission("unregistered-driver").await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_probe_cannot_clear_a_refusal_when_it_finishes_late() {
        let (_dir, db) = open_db();
        db.record_driver_cli_admission("kiro", Some("signed out")).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let (finished, completion) = tokio::sync::oneshot::channel();
        let probe = tokio::task::spawn_blocking(move || {
            receive.recv().unwrap();
            finished.send(()).unwrap();
            Ok(())
        });
        let (result, ()) = tokio::join!(db.complete_cli_admission_probe("kiro", probe), async {
            tokio::task::yield_now().await;
            tokio::time::advance(std::time::Duration::from_secs(61)).await;
        });
        // Release the blocking thread even if the assertion below fails.
        send.send(()).unwrap();
        completion.await.unwrap();
        assert!(result.unwrap_err().is::<tokio::time::error::Elapsed>());
        assert_eq!(db.driver_cli_refusals().unwrap()["kiro"], "signed out");
    }

    #[test]
    fn kas_refusal_survives_periodic_checks_and_flag_toggle_until_verified_launch() {
        let (_dir, db) = open_db();
        let error = boss_engine_driver::kiro::classify_error::KiroPreflightError::unsupported_agent_server_version(
            "KiroCLI/3.8.1 KAS/0.1.0",
        );
        let error = anyhow::Error::new(error).context("launch refused");
        assert!(db.record_launch_only_cli_refusal("kiro", &error).unwrap());
        let before = db.driver_cli_refusals().unwrap();
        db.record_cli_admission_observation("kiro", Ok(())).unwrap();
        db.record_cli_admission_observation(
            "kiro",
            Err(boss_engine_driver::DriverCredentialsUnavailable::new("kiro", "signed out").into()),
        )
        .unwrap();
        assert_eq!(db.driver_cli_refusals().unwrap(), before);
        // Disabling admission permits a real launch to verify the repaired KAS.
        db.set_driver_cli_admission_enabled(false).unwrap();
        assert!(db.relevant_driver_cli_refusals().unwrap().is_empty());
        db.set_driver_cli_admission_enabled(true).unwrap();
        assert_eq!(db.driver_cli_refusals().unwrap(), before);
        db.record_driver_cli_admission("kiro", None).unwrap();
        assert!(db.driver_cli_refusals().unwrap().is_empty());
    }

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
        assert!(!db.relevant_cli_admission_drivers().unwrap().contains("kiro"));
        assert!(db.relevant_cli_admission_drivers().unwrap().contains("claude"));
        assert!(crate::driver_exhaustion::available_drivers(&db.connect().unwrap(), &["kiro"], None).is_err());
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "pinned admission condition");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='kiro' WHERE id=?1", [&task.id])
            .unwrap();
        assert!(db.relevant_driver_cli_refusals().unwrap().contains_key("kiro"));
        assert!(db.relevant_cli_admission_drivers().unwrap().contains("kiro"));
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
