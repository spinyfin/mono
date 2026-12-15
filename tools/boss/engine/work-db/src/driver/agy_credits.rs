//! Fresh credit observations supplement, but never erase, subscription quota.
use crate::*;
use std::collections::BTreeMap;

pub const AGY_CREDIT_FRESHNESS_SECS: i64 = 30 * 60;

const FLAG: &str = "agy_credit_aware";
const KEY: &str = "agy_credit_observations";

pub(crate) fn is_agy(driver: &str) -> bool {
    matches!(driver, "agy" | "agy-3p")
}

fn credit_aware(conn: &Connection) -> Result<bool> {
    let flag: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [FLAG], |row| row.get(0))
        .optional()?;
    Ok(flag.as_deref() != Some("false"))
}

pub(crate) fn available(conn: &Connection, now: i64) -> Result<BTreeMap<String, bool>> {
    if !credit_aware(conn)? {
        return Ok(BTreeMap::new());
    }
    let entries = load(conn)?;
    Ok(entries
        .into_iter()
        .map(|(driver, entry)| {
            let fresh = entry.observed_at_epoch_s <= now
                && now.saturating_sub(entry.observed_at_epoch_s) <= AGY_CREDIT_FRESHNESS_SECS;
            let usable = matches!(entry.outcome, boss_protocol::DriverQuotaOutcome::Reading(ref reading)
            if reading.credits.is_some_and(|credits| credits.available()));
            (driver, fresh && usable)
        })
        .collect())
}

fn load(conn: &Connection) -> Result<BTreeMap<String, boss_protocol::DriverQuotaEntry>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [KEY], |row| row.get(0))
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .unwrap_or_else(|| Ok(BTreeMap::new()))
}

/// Persist launch context separately from replaceable provider observations.
pub(crate) fn remember_execution(conn: &Connection, execution: &str, driver: &str, now: i64) -> Result<()> {
    if is_agy(driver) {
        let credits = available(conn, now)?.get(driver).copied().unwrap_or(false);
        conn.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![
                format!("agy_execution_credits:{execution}:{driver}"),
                credits.to_string()
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn execution_had_credits(conn: &Connection, execution: &str, driver: &str) -> Result<bool> {
    if !is_agy(driver) {
        return Ok(false);
    }
    let context: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [format!("agy_execution_credits:{execution}:{driver}")],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(context) = context {
        return Ok(context == "true");
    }
    // Conservative compatibility for workers launched before context tracking.
    Ok(matches!(load(conn)?.get(driver), Some(entry)
        if matches!(&entry.outcome, boss_protocol::DriverQuotaOutcome::Reading(reading)
            if reading.credits.is_some_and(|credits| credits.available()))))
}

pub(crate) fn record(conn: &Connection, entry: &boss_protocol::DriverQuotaEntry, now: i64) -> Result<bool> {
    if !is_agy(&entry.driver) {
        return Ok(false);
    }
    let previously_available = available(conn, now)?.get(&entry.driver).copied().unwrap_or(false);
    let mut entries = load(conn)?;
    if credit_aware(conn)?
        && let boss_protocol::DriverQuotaOutcome::Reading(reading) = &entry.outcome
        && reading
            .credits
            .is_none_or(|state| state.enabled.is_none() || state.remaining_credits.is_none())
    {
        tracing::warn!(driver = %entry.driver, "agy credit state unknown; retaining quota-only dispatch policy");
    }
    entries.insert(entry.driver.clone(), entry.clone());
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![KEY, serde_json::to_string(&entries)?],
    )?;
    let currently_available = available(conn, now)?.get(&entry.driver).copied().unwrap_or(false);
    Ok(previously_available != currently_available)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The admission store is also the source for credit condition evidence.
    pub fn recorded_credit_entries(&self) -> Result<Vec<boss_protocol::DriverQuotaEntry>> {
        let conn = self.connect()?;
        Ok(load(&conn)?.into_values().collect())
    }

    /// Project runtime changes into every transactional admission path immediately.
    pub fn set_agy_credit_aware(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![FLAG, if enabled { "true" } else { "false" }],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_pacing::refresh_quota_and_pacing_waiters(&tx, &mut pending)?;
        crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "agy_credits_tests.rs"]
mod tests;
