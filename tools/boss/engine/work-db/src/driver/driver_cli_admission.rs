//! CLI admission observations are independent of provider quota holds.
use crate::*;
use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION;
use std::collections::{BTreeMap, BTreeSet};
const KEY: &str = "driver_cli_admission";
const LAUNCH_KEY: &str = "driver_cli_launch_refusals";
const RETRY_KEY: &str = "driver_cli_launch_retry_after";
const FLAG: &str = "driver_cli_admission_enabled";

pub(crate) fn refusals(conn: &Connection) -> Result<BTreeMap<String, String>> {
    refusals_at(conn, boss_engine_utils::epoch_time::now_epoch_secs())
}

pub(crate) fn refusals_at(conn: &Connection, now: i64) -> Result<BTreeMap<String, String>> {
    let enabled: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [FLAG], |r| r.get(0))
        .optional()?;
    if enabled.as_deref() == Some("false") {
        return Ok(BTreeMap::new());
    }
    let mut entries = load_key(conn, KEY)?;
    let retry_after = load_key(conn, RETRY_KEY)?;
    entries.extend(load_key(conn, LAUNCH_KEY)?.into_iter().filter(|(driver, _)| {
        retry_after
            .get(driver)
            .and_then(|v| v.parse::<i64>().ok())
            .is_none_or(|deadline| now < deadline)
    }));
    Ok(entries)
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
    /// Successful launches only update enabled admission and only clear stored refusals.
    pub fn record_verified_cli_launch(&self, driver: &str) -> Result<()> {
        if self.driver_cli_admission_enabled()? {
            self.record_driver_cli_admission(driver, None)?;
        }
        Ok(())
    }
    fn update_cli_admission(&self, driver: &str, refusal: Option<&str>, clear_launch: bool, key: &str) -> Result<()> {
        let mut conn = self.connect()?;
        if refusal.is_none() && !load(&conn)?.contains_key(driver) {
            return Ok(());
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previously_refused = load(&tx)?.contains_key(driver);
        write_entry(&tx, key, driver, refusal)?;
        if clear_launch {
            write_entry(&tx, LAUNCH_KEY, driver, None)?;
            write_entry(&tx, RETRY_KEY, driver, None)?;
        }
        if previously_refused && !load(&tx)?.contains_key(driver) {
            release_admission_waits(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }
    /// A CLI/auth probe cannot establish that an unsupported KAS has recovered.
    /// Retained verifier diagnostics carry the same evidence across process boundaries.
    /// Surface recovery instructions with the refusal until a verified launch or reset.
    pub fn record_launch_only_cli_refusal(&self, driver: &str, error: &anyhow::Error) -> Result<bool> {
        let diagnostics = format!("{error:#}");
        let recovered = (driver == "kiro")
            .then(|| boss_engine_driver::kiro::classify_error::launch_refusal_from_diagnostics(&diagnostics))
            .flatten();
        let launch_only = recovered.is_some()
            || error.chain().any(|cause| {
                cause
                    .downcast_ref::<boss_engine_driver::kiro::classify_error::KiroPreflightError>()
                    .is_some_and(|error| error.requires_launch_verification)
            });
        if launch_only {
            let reason = format!(
                "{diagnostics}; Recovery: repair Kiro/KAS on this Mac. Boss will allow Kiro to verify recovery on its next launch after a five-minute hold; other drivers retain their admission protection."
            );
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            write_entry(&tx, LAUNCH_KEY, driver, Some(&reason))?;
            let retry_after = (boss_engine_utils::epoch_time::now_epoch_secs() + 300).to_string();
            write_entry(&tx, RETRY_KEY, driver, Some(&retry_after))?;
            tx.commit()?;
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
    /// Conditions concern drivers allocated traffic, explicitly pinned work, or
    /// Bedrock while overflow-only mode is active.
    pub fn relevant_driver_cli_refusals(&self) -> Result<BTreeMap<String, String>> {
        let relevant = self.relevant_cli_admission_drivers()?;
        let conn = self.connect()?;
        let mut entries = refusals(&conn)?;
        entries.retain(|driver, _| relevant.contains(driver));
        Ok(entries)
    }
    /// Share-bearing, pinned, and overflow-eligible drivers share one relevance query.
    pub fn relevant_cli_admission_drivers(&self) -> Result<BTreeSet<String>> {
        let conn = self.connect()?;
        let split = crate::driver_allocation::load_driver_traffic_split_conn(&conn)?;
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
        if crate::driver_allocation::subscription_overflow::is_active(&conn)? {
            relevant.insert(boss_protocol::DRIVER_SLUG_BEDROCK.to_owned());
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
        let harness = driver_impl.descriptor().harness;
        let probe = tokio::task::spawn_blocking(move || driver_impl.check_cli_admission());
        self.complete_cli_admission_probe(driver, harness, probe).await
    }
    async fn complete_cli_admission_probe(
        &self,
        driver: &str,
        harness: &str,
        probe: tokio::task::JoinHandle<anyhow::Result<()>>,
    ) -> Result<()> {
        let observation = tokio::time::timeout(std::time::Duration::from_secs(60), probe).await??;
        if self.driver_cli_admission_enabled()?
            && boss_engine_driver::DriverRegistry::shared()
                .require(driver)?
                .descriptor()
                .harness
                == harness
        {
            self.record_cli_admission_observation(driver, observation)?;
        }
        Ok(())
    }
}

fn write_entry(conn: &Connection, key: &str, driver: &str, refusal: Option<&str>) -> Result<()> {
    let mut entries = load_key(conn, key)?;
    if let Some(reason) = refusal {
        entries.insert(driver.into(), reason.into());
    } else if entries.remove(driver).is_none() {
        return Ok(());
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
    #[test]
    fn successful_launch_without_refusal_does_not_create_metadata() {
        let (_dir, db) = open_db();
        db.record_verified_cli_launch("kiro").unwrap();
        let conn = db.connect().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM metadata WHERE key IN (?1, ?2)",
                params![KEY, LAUNCH_KEY],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        drop(conn);
        db.record_driver_cli_admission("kiro", Some("refused")).unwrap();
        db.set_driver_cli_admission_enabled(false).unwrap();
        db.record_verified_cli_launch("kiro").unwrap();
        assert_eq!(db.driver_cli_refusals().unwrap()["kiro"], "refused");
    }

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
        let (result, ()) = tokio::join!(
            db.complete_cli_admission_probe("kiro", boss_engine_driver::HARNESS_KIRO, probe),
            async {
                tokio::task::yield_now().await;
                tokio::time::advance(std::time::Duration::from_secs(61)).await;
            }
        );
        // Release the blocking thread even if the assertion below fails.
        send.send(()).unwrap();
        completion.await.unwrap();
        assert!(result.unwrap_err().is::<tokio::time::error::Elapsed>());
        assert_eq!(db.driver_cli_refusals().unwrap()["kiro"], "signed out");
    }

    #[tokio::test]
    async fn old_harness_probe_cannot_restore_a_refusal_after_live_rollback() {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(true);
        let (_dir, db) = open_db();
        let probe = tokio::task::spawn_blocking(|| {
            Err(boss_engine_driver::CliAdmissionRefusal("opencode missing".into()).into())
        });
        boss_engine_driver::set_bedrock_opencode_acp_enabled(false);
        db.complete_cli_admission_probe("bedrock", boss_engine_driver::HARNESS_OPENCODE, probe)
            .await
            .unwrap();
        assert!(!db.driver_cli_refusals().unwrap().contains_key("bedrock"));
    }

    #[test]
    fn kas_refusal_survives_probes_and_retries_after_hold_until_verified_launch() {
        let (_dir, db) = open_db();
        let error = anyhow::anyhow!(
            "PromptNotDelivered: configuration integrity check failed before brief delivery: unsupported Kiro/KAS version\nBOSS_KIRO_LAUNCH_REFUSAL={{\"kind\": \"unsupported_agent_server_version\", \"observed\": \"KiroCLI/3.8.1 KAS/0.1.0\"}}"
        );
        assert!(db.record_launch_only_cli_refusal("kiro", &error).unwrap());
        let before = db.driver_cli_refusals().unwrap();
        let availability = db.driver_availability().unwrap();
        assert!(
            availability
                .exclusions
                .iter()
                .any(|reason| reason.contains("Recovery:"))
        );

        db.record_cli_admission_observation("kiro", Ok(())).unwrap();
        db.record_cli_admission_observation(
            "kiro",
            Err(boss_engine_driver::DriverCredentialsUnavailable::new("kiro", "signed out").into()),
        )
        .unwrap();
        assert_eq!(db.driver_cli_refusals().unwrap(), before);
        // Toggling admission alone must not discard launch evidence.
        db.set_driver_cli_admission_enabled(false).unwrap();
        assert!(db.relevant_driver_cli_refusals().unwrap().is_empty());
        db.set_driver_cli_admission_enabled(true).unwrap();
        assert_eq!(db.driver_cli_refusals().unwrap(), before);
        db.record_cli_admission_observation("kiro", Ok(())).unwrap();
        db.record_driver_cli_admission("grok", Some("signed out")).unwrap();
        // Expire only Kiro's hold, allowing a verifying launch with admission still on.
        write_entry(&db.connect().unwrap(), RETRY_KEY, "kiro", Some("0")).unwrap();
        assert!(!refusals(&db.connect().unwrap()).unwrap().contains_key("kiro"));
        assert_eq!(db.driver_cli_refusals().unwrap()["kiro"], before["kiro"]);
        assert_eq!(refusals(&db.connect().unwrap()).unwrap()["grok"], "signed out");
        // Another refusal renews the hold without losing admission for other drivers.
        assert!(db.record_launch_only_cli_refusal("kiro", &error).unwrap());
        assert!(refusals(&db.connect().unwrap()).unwrap().contains_key("kiro"));
        write_entry(&db.connect().unwrap(), RETRY_KEY, "kiro", Some("0")).unwrap();
        db.record_verified_cli_launch("kiro").unwrap();
        assert!(!db.driver_cli_refusals().unwrap().contains_key("kiro"));
        assert_eq!(db.driver_cli_refusals().unwrap()["grok"], "signed out");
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
