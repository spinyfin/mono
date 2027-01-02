//! Persistence for the provider-stall rule ([`boss_provider_stall`]), and the
//! choice of the provider a stalled run moves to.
//!
//! The record and the exclusions live in `metadata`, so an engine restart
//! keeps the ten minutes running. A move is made by the ordinary
//! provider-limit requeue: [`begin_move_in`] excludes the refusing provider in
//! the requeue's own transaction, and allocation then picks another one.

use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};
use boss_protocol::{ExecutionKind, WorkExecution};
use boss_provider_stall::flags::PROVIDER_STALL_MOVE;
use boss_provider_stall::{Exclusions, Refusal, StallRecord, exclusion_key, stall_key};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Connection, Result, TransactionBehavior, WorkDb};

fn enabled(conn: &Connection) -> Result<bool> {
    crate::placement_switch::enabled(conn, PROVIDER_STALL_MOVE.name)
}

/// A value that does not parse is treated as absent: it must not stop every
/// later requeue of the same work.
fn load<T: DeserializeOwned>(conn: &Connection, key: &str) -> Result<Option<T>> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| row.get(0))
        .optional()?;
    Ok(value.and_then(|value| serde_json::from_str(&value).ok()))
}

fn store<T: Serialize>(conn: &Connection, key: &str, value: &T) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, serde_json::to_string(value)?],
    )?;
    Ok(())
}

fn delete(conn: &Connection, key: &str) -> Result<()> {
    conn.execute("DELETE FROM metadata WHERE key = ?1", [key])?;
    Ok(())
}

fn observe_in(conn: &Connection, execution_id: &str, refusal: Refusal<'_>) -> Result<StallRecord> {
    let key = stall_key(execution_id);
    let record = StallRecord::refused(load(conn, &key)?, refusal);
    store(conn, &key, &record)?;
    Ok(record)
}

/// Exclude `refused` for the work item if allocation then picks another
/// provider that is not itself excluded. Returns whether it did; otherwise
/// nothing changes, so pinned work and work with no alternative stay.
fn exclude_if_movable(
    conn: &Connection,
    work_item_id: &str,
    kind: ExecutionKind,
    refused: &str,
    reported_wait_secs: Option<u64>,
    now: i64,
    persist: bool,
) -> Result<bool> {
    let key = exclusion_key(work_item_id);
    let previous: Option<Exclusions> = load(conn, &key)?;
    let mut exclusions = previous.clone().unwrap_or_default();
    exclusions.exclude(refused, reported_wait_secs, now);
    store(conn, &key, &exclusions)?;
    // An allocation error (a pin, a quota or capacity hold, no funded driver)
    // means there is nowhere to move to right now.
    let movable = crate::driver_allocation::decide_execution_driver_for_probe(conn, work_item_id, kind, None)
        .ok()
        .and_then(|routing| routing.decision.driver)
        .is_some_and(|target| target != refused && !exclusions.excludes(&target, now));
    if !movable || !persist {
        match previous {
            Some(previous) => store(conn, &key, &previous)?,
            None => delete(conn, &key)?,
        }
    }
    Ok(movable)
}

/// Called by every provider-limit requeue, before the successor is allocated.
/// Records the refusal and, once the stall is due and another provider can take
/// the work, excludes the refusing one. Returns whether this requeue is a move.
pub(crate) fn begin_move_in(
    conn: &Connection,
    dead: &WorkExecution,
    driver: &str,
    signal: &ProviderLimitSignal,
    now: i64,
) -> Result<bool> {
    if signal.kind != ProviderLimitKind::RateLimit || !enabled(conn)? {
        return Ok(false);
    }
    // Review-batch members manage their own retries and driver diversity;
    // never move them through this path or record exclusions on the reviewed
    // work item.
    if crate::review_batches::member_for_execution_in(conn, &dead.id)?.is_some() {
        return Ok(false);
    }
    let wait = signal.wait_secs(now);
    let record = observe_in(
        conn,
        &dead.id,
        Refusal {
            driver,
            tool_ended_at: None,
            retry_after_secs: wait,
            now,
        },
    )?;
    if !record.due(now) {
        return Ok(false);
    }
    exclude_if_movable(conn, &dead.work_item_id, dead.kind.clone(), driver, wait, now, true)
}

/// Hold a Bedrock retry until the stall is due when another provider can take
/// it. Probe without retaining exclusions: the successor stays on its provider
/// until the deadline, and ordinary exhaustion still applies without a move.
pub(crate) fn pending_move_until_in(
    conn: &Connection,
    dead: &WorkExecution,
    driver: &str,
    signal: &ProviderLimitSignal,
    now: i64,
) -> Result<Option<i64>> {
    if signal.kind != ProviderLimitKind::RateLimit
        || !enabled(conn)?
        || crate::review_batches::member_for_execution_in(conn, &dead.id)?.is_some()
    {
        return Ok(None);
    }
    let Some(record) = load::<StallRecord>(conn, &stall_key(&dead.id))? else {
        return Ok(None);
    };
    if record.due(now)
        || !exclude_if_movable(
            conn,
            &dead.work_item_id,
            dead.kind.clone(),
            driver,
            signal.wait_secs(now),
            now,
            false,
        )?
    {
        return Ok(None);
    }
    Ok(Some(
        record.first_refusal_at.saturating_add(boss_provider_stall::STALL_SECS),
    ))
}

/// Hand a stalled run's record to the run that continues it. A move ends the
/// stall instead.
pub(crate) fn carry_in(conn: &Connection, dead_execution_id: &str, successor_id: &str, moved: bool) -> Result<()> {
    let key = stall_key(dead_execution_id);
    let Some(record) = load::<StallRecord>(conn, &key)? else {
        return Ok(());
    };
    delete(conn, &key)?;
    if !moved {
        store(conn, &stall_key(successor_id), &record.carried())?;
    }
    Ok(())
}

/// Remove the providers that are excluded for `work_item_id` from `eligible`.
/// If every usable funded driver is excluded, return a bounded dispatch hold
/// until the earliest exclusion expires or an alternative returns.
pub(crate) fn drop_excluded_drivers(
    conn: &Connection,
    work_item_id: &str,
    bedrock_traffic: bool,
    eligible: &mut Vec<&'static str>,
) -> Result<()> {
    let Some(exclusions) = load::<Exclusions>(conn, &exclusion_key(work_item_id))? else {
        return Ok(());
    };
    if !enabled(conn)? {
        return Ok(());
    }
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let split = crate::driver_allocation::load_driver_traffic_split_conn(conn)?;
    let usable = |driver: &str| bedrock_traffic || driver != boss_protocol::DRIVER_SLUG_BEDROCK;
    let funded = |driver: &'static str| split.driver_for_bucket_among(0, &[driver]).is_ok();
    let any_funded = eligible.iter().any(|&driver| usable(driver) && funded(driver));
    let held: Vec<&'static str> = eligible
        .iter()
        .copied()
        .filter(|&driver| usable(driver) && exclusions.excludes(driver, now) && (funded(driver) || !any_funded))
        .collect();
    eligible.retain(|driver| !exclusions.excludes(driver, now));
    let has_alternative = eligible
        .iter()
        .any(|&driver| usable(driver) && (funded(driver) || !any_funded));
    if !has_alternative && !held.is_empty() {
        let until_epoch_s = held
            .iter()
            .filter_map(|driver| exclusions.excluded_until(driver, now))
            .min()
            .unwrap_or(now);
        return Err(anyhow::Error::new(
            crate::driver_exhaustion::DriverAllocationWait::builder()
                .drivers(held.into_iter().map(str::to_owned).collect())
                .until_epoch_s(until_epoch_s)
                .split(split)
                .provider_rate_limit_exclusion(true)
                .build(),
        ));
    }
    Ok(())
}

impl WorkDb {
    /// Mirror the `provider_stall_move` kill switch. Off also ignores the
    /// exclusions already recorded.
    pub fn set_provider_stall_move(&self, enabled: bool) -> Result<()> {
        crate::placement_switch::set(self, PROVIDER_STALL_MOVE.name, enabled)
    }

    /// Record a refusal of a live run and return its stall.
    pub fn observe_provider_refusal(&self, execution_id: &str, refusal: Refusal<'_>) -> Result<StallRecord> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = observe_in(&tx, execution_id, refusal)?;
        tx.commit()?;
        Ok(record)
    }

    /// The stall of a run, if it has one.
    pub fn provider_stall(&self, execution_id: &str) -> Result<Option<StallRecord>> {
        let conn = self.connect()?;
        load(&conn, &stall_key(execution_id))
    }

    /// Update a run's stall from what it is doing now: a completed tool call
    /// ends it, and an answer from the provider means it is no longer waiting.
    pub fn settle_provider_stall(&self, execution_id: &str, tool_ended_at: Option<&str>, answered: bool) -> Result<()> {
        let key = stall_key(execution_id);
        let mut conn = self.connect()?;
        // Called for every live worker on every sweep: take no write lock
        // for the usual run that has no stall.
        if load::<StallRecord>(&conn, &key)?.is_none() {
            return Ok(());
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(mut record) = load::<StallRecord>(&tx, &key)? {
            if record.progressed(tool_ended_at) {
                delete(&tx, &key)?;
            } else if answered && record.waiting {
                record.waiting = false;
                store(&tx, &key, &record)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Whether a requeue of this run away from `driver` would reach another
    /// provider. Changes nothing.
    pub fn provider_move_available(
        &self,
        execution_id: &str,
        driver: &str,
        reported_wait_secs: Option<u64>,
        now: i64,
    ) -> Result<bool> {
        let execution = self.get_execution(execution_id)?;
        let mut conn = self.connect()?;
        // Dropped without commit: the trial exclusion is never stored.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if crate::review_batches::member_for_execution_in(&tx, execution_id)?.is_some() {
            return Ok(false);
        }
        exclude_if_movable(
            &tx,
            &execution.work_item_id,
            execution.kind,
            driver,
            reported_wait_secs,
            now,
            false,
        )
    }
}
