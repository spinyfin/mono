//! Durable host credential holds, separate from expiring quota windows.
use crate::*;
use std::collections::BTreeMap;

pub use boss_engine_driver::DriverCredentialsUnavailable;
pub use boss_engine_storage_values::attention_kinds::DRIVER_CREDENTIAL_ATTENTION_KIND;

pub const DRIVER_CREDENTIAL_AVAILABILITY_FLAG: &str = "driver_credential_availability";
const KEY: &str = "driver_credential_failures";

fn missing_credential_title(driver: &str) -> String {
    if driver == boss_protocol::DRIVER_SLUG_OPENROUTER {
        "OpenRouter API key missing; add it in Settings".to_owned()
    } else {
        format!("{driver} credentials missing; sign in on the host")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DriverCredentialFailure {
    pub reason: String,
    pub generation: String,
    pub executions: Vec<String>,
}

/// Driver slugs that share a host login must share its durable hold and probe.
pub(crate) fn credential_owner(driver: &str) -> &str {
    match driver {
        boss_protocol::DRIVER_SLUG_AGY_3P => boss_protocol::DRIVER_SLUG_AGY,
        _ => driver,
    }
}

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [DRIVER_CREDENTIAL_AVAILABILITY_FLAG],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

fn load(conn: &Connection) -> Result<BTreeMap<String, DriverCredentialFailure>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [KEY], |r| r.get(0))
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .unwrap_or_else(|| Ok(BTreeMap::new()))
}

pub(crate) fn active(conn: &Connection) -> Result<BTreeMap<String, DriverCredentialFailure>> {
    if enabled(conn)? {
        load(conn)
    } else {
        Ok(BTreeMap::new())
    }
}

fn store(conn: &Connection, entries: &BTreeMap<String, DriverCredentialFailure>) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![KEY, serde_json::to_string(entries)?],
    )?;
    Ok(())
}

fn record(conn: &Connection, failure: &DriverCredentialsUnavailable, execution_id: Option<&str>) -> Result<()> {
    let mut entries = load(conn)?;
    let mut executions = entries
        .remove(&failure.driver)
        .map_or_else(Vec::new, |entry| entry.executions);
    if let Some(id) = execution_id
        && !executions.iter().any(|execution| execution == id)
    {
        executions.push(id.to_owned());
    }
    entries.insert(
        failure.driver.clone(),
        DriverCredentialFailure {
            reason: failure.to_string(),
            generation: next_id("credential"),
            executions,
        },
    );
    store(conn, &entries)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the live kill switch into allocation's transactional read model.
    /// Retain failures while disabled, so re-enabling cannot forget a bad login.
    /// Open sign-in attentions follow the switch: they close while it is off
    /// and are re-filed for still-held launches when it comes back on.
    pub fn set_driver_credential_availability(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let was_enabled = self::enabled(&tx)?;
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![DRIVER_CREDENTIAL_AVAILABILITY_FLAG, enabled.to_string()],
        )?;
        if enabled && !was_enabled {
            for (driver, failure) in load(&tx)? {
                for execution_id in &failure.executions {
                    let Some(execution) = query_execution(&tx, execution_id)? else {
                        continue;
                    };
                    if execution.status != ExecutionStatus::Ready {
                        continue;
                    }
                    let decision = crate::driver_allocation::decide_execution_driver_for_probe(
                        &tx,
                        &execution.work_item_id,
                        execution.kind,
                        Some(execution_id),
                    );
                    let waiting = decision
                        .as_ref()
                        .err()
                        .and_then(|err| err.downcast_ref::<DriverAllocationWait>());
                    if !waiting.is_some_and(|wait| {
                        wait.credentials && wait.drivers.iter().any(|slug| credential_owner(slug) == driver)
                    }) {
                        continue;
                    }
                    crate::attention_filing::upsert_execution_attention_in_tx(
                        &tx,
                        execution_id,
                        DRIVER_CREDENTIAL_ATTENTION_KIND,
                        &missing_credential_title(&driver),
                        &format!(
                            "{}\n\nNew work avoids this driver until an authentication probe succeeds. Item retries are unchanged.",
                            failure.reason
                        ),
                    )?;
                }
            }
        } else if !enabled {
            tx.execute(
                "UPDATE work_attention_items SET status='resolved', resolved_at=?1 WHERE kind=?2 AND status='open'",
                params![now_string(), DRIVER_CREDENTIAL_ATTENTION_KIND],
            )?;
        }
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    pub fn driver_credential_availability_enabled(&self) -> Result<bool> {
        enabled(&*self.connect()?)
    }

    pub fn driver_credential_failures(&self) -> Result<BTreeMap<String, DriverCredentialFailure>> {
        active(&*self.connect()?)
    }

    /// Mark the driver unavailable before releasing the failed launch's lease.
    /// No item status, retry counter, or recovery budget is changed here.
    #[doc(hidden)]
    pub fn record_driver_credential_failure(&self, failure: &DriverCredentialsUnavailable) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        record(&tx, failure, None)?;
        tx.commit()?;
        Ok(())
    }

    /// File the diagnostic with the hold, so neither can be lost independently.
    pub fn record_credential_launch_failure(&self, execution_id: &str, error: &anyhow::Error) -> Result<()> {
        let failure = error
            .downcast_ref::<DriverCredentialsUnavailable>()
            .context("expected typed driver credential failure")?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        record(&tx, failure, Some(execution_id))?;
        crate::attention_filing::upsert_execution_attention_in_tx(
            &tx,
            execution_id,
            DRIVER_CREDENTIAL_ATTENTION_KIND,
            &missing_credential_title(&failure.driver),
            &format!(
                "{error:#}\n\nNew work avoids this driver until an authentication probe succeeds. Item retries are unchanged."
            ),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Only a fresh successful probe of this failure generation may clear it.
    /// A concurrent failed launch invalidates any earlier in-flight probe.
    pub fn clear_driver_credential_failure(&self, driver: &str, generation: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut entries = load(&tx)?;
        if !entries.get(driver).is_some_and(|entry| entry.generation == generation) {
            return Ok(false);
        }
        for execution in entries.remove(driver).unwrap().executions {
            tx.execute(
                "UPDATE work_attention_items SET status='resolved', resolved_at=?1 WHERE kind=?2 AND execution_id=?3 AND status='open'",
                params![now_string(), DRIVER_CREDENTIAL_ATTENTION_KIND, execution],
            )?;
        }
        store(&tx, &entries)?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(true)
    }

    /// Close the failed launch but retain the same execution and its tracking
    /// records. Allocation either selects another allowed driver or keeps it ready.
    pub fn defer_credential_launch(&self, execution_id: &str, driver: &str) -> Result<()> {
        let wait = DriverAllocationWait::builder()
            .drivers(vec![driver.to_owned()])
            .until_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs())
            .credentials(true)
            .build();
        self.defer_provider_launch(execution_id, &wait)?;
        match self.refresh_execution_driver_decision(execution_id) {
            Ok(_) => Ok(()),
            Err(err) if err.is::<DriverAllocationWait>() => Ok(()),
            Err(err) => Err(err),
        }
    }
}
