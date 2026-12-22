//! One-transaction read of the stored state the router fleet snapshot needs.
//!
//! This module never probes a provider. Mapping into router types lives in
//! `router-fleet` so this crate does not depend on the policy crate.

use std::collections::BTreeMap;

use boss_protocol::{
    BedrockConcurrencyLimit, DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE,
    DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK, DRIVER_SLUG_KIRO, DriverQuotaEntry, DriverTrafficSplit, KiroConcurrencyLimit,
};
use rusqlite::{Connection, params};

use crate::*;

/// Drivers the fleet snapshot always includes. A missing map entry is
/// unavailable; a zero share is present and disabled.
pub const FLEET_DRIVERS: &[&str] = &[
    DRIVER_SLUG_CLAUDE,
    DRIVER_SLUG_CODEX,
    DRIVER_SLUG_GROK,
    DRIVER_SLUG_AGY,
    DRIVER_SLUG_AGY_3P,
    DRIVER_SLUG_KIRO,
    DRIVER_SLUG_BEDROCK,
];

/// Stored engine state for one fleet snapshot. Loaded inside one deferred
/// transaction.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RouterFleetInputs {
    pub traffic_split: DriverTrafficSplit,
    pub bedrock_traffic_allocation: bool,
    pub quota_samples: Vec<DriverQuotaEntry>,
    pub exhaustion: BTreeMap<String, DriverExhaustion>,
    pub credential_failures: BTreeMap<String, DriverCredentialFailure>,
    pub cli_refusals: BTreeMap<String, String>,
    pub live: Vec<RouterFleetLive>,
    pub queued: Vec<RouterFleetQueued>,
    pub finished: Vec<RouterFleetFinished>,
    pub kiro_concurrency: Option<KiroConcurrencyLimit>,
    pub bedrock_concurrency: Option<BedrockConcurrencyLimit>,
}

/// A live launch (`claimed` / `running` / `waiting_human`) with a resolved driver.
#[derive(Debug, Clone)]
pub struct RouterFleetLive {
    pub driver: String,
    pub started_at_epoch_s: Option<i64>,
}

/// A queued or ready execution with a resolved driver, for demand bands.
#[derive(Debug, Clone)]
pub struct RouterFleetQueued {
    pub driver: String,
    pub execution_kind: String,
    pub task_kind: Option<String>,
    pub created_via: String,
    pub critical: bool,
}

/// A finished execution overlapping the quota-history lookback.
#[derive(Debug, Clone)]
pub struct RouterFleetFinished {
    pub driver: String,
    pub started_at_epoch_s: i64,
    pub finished_at_epoch_s: i64,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read every input the router fleet snapshot needs inside one deferred
    /// transaction. The adapter that maps this into a `FleetSnapshot` lives in
    /// `router-fleet` and is unused outside tests until shadow routing lands.
    pub fn load_router_fleet_inputs(&self, now_epoch_s: i64) -> Result<RouterFleetInputs> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        let inputs = load_router_fleet_inputs_conn(&tx, now_epoch_s)?;
        tx.commit()?;
        Ok(inputs)
    }
}

pub(crate) fn load_router_fleet_inputs_conn(conn: &Connection, now_epoch_s: i64) -> Result<RouterFleetInputs> {
    let since = now_epoch_s.saturating_sub(DRIVER_QUOTA_RETENTION_DAYS.saturating_mul(86_400));
    let traffic_split = super::driver_allocation::load_driver_traffic_split_conn(conn)?;
    let bedrock_traffic_allocation = super::driver_allocation::bedrock_traffic_allocation_enabled(conn)?;
    let quota_samples = super::driver_quota_history::load_quota_samples(conn, since, now_epoch_s)?
        .into_iter()
        .map(|row| row.entry)
        .collect();
    let (mut exhaustion, _) = super::driver_exhaustion::reconcile_view(conn)?;
    super::driver_exhaustion::credits::project(conn, &mut exhaustion)?;
    exhaustion.retain(|driver, entry| {
        entry.until_epoch_s > now_epoch_s
            && !entry.covered_by_credits()
            && !crate::kiro_concurrency::is_kiro_credit_rate_entry(driver, entry)
    });
    let stored_credentials = super::driver_credentials::active(conn)?;
    let mut credential_failures = BTreeMap::new();
    for driver in FLEET_DRIVERS {
        if let Some(failure) = stored_credentials.get(super::driver_credentials::credential_owner(driver)) {
            credential_failures.insert((*driver).to_owned(), failure.clone());
        }
    }
    let cli_refusals = super::driver_cli_admission::refusals(conn)?;
    let live = load_live(conn)?;
    let queued = load_queued(conn)?;
    let finished = load_finished(conn, since, now_epoch_s)?;
    let kiro_concurrency = crate::kiro_concurrency::status(conn, now_epoch_s)?;
    let bedrock_concurrency = crate::kiro_concurrency::bedrock_limit_status(conn)?;
    Ok(RouterFleetInputs {
        traffic_split,
        bedrock_traffic_allocation,
        quota_samples,
        exhaustion,
        credential_failures,
        cli_refusals,
        live,
        queued,
        finished,
        kiro_concurrency,
        bedrock_concurrency,
    })
}

fn load_live(conn: &Connection) -> Result<Vec<RouterFleetLive>> {
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(we.driver, edd.driver), CAST(we.started_at AS INTEGER)
           FROM work_executions we
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          WHERE we.status IN ('claimed', 'running', 'waiting_human')",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<i64>>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (Some(driver), started_at) = row? else {
            continue;
        };
        if !driver.is_empty() {
            out.push(RouterFleetLive {
                driver,
                started_at_epoch_s: started_at,
            });
        }
    }
    Ok(out)
}

fn load_queued(conn: &Connection) -> Result<Vec<RouterFleetQueued>> {
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(we.driver, edd.driver, t.driver),
                we.kind,
                t.kind,
                COALESCE(we.created_via, t.created_via, ''),
                t.priority
           FROM work_executions we
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
           LEFT JOIN tasks t ON t.id = we.work_item_id
          WHERE we.status IN ('queued', 'ready')",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (Some(driver), execution_kind, task_kind, created_via, priority) = row? else {
            continue;
        };
        if driver.is_empty() {
            continue;
        }
        out.push(RouterFleetQueued {
            driver,
            execution_kind,
            task_kind,
            created_via,
            critical: priority.as_deref().is_some_and(crate::critical_priority::is_critical),
        });
    }
    Ok(out)
}

fn load_finished(conn: &Connection, since_epoch_s: i64, until_epoch_s: i64) -> Result<Vec<RouterFleetFinished>> {
    if since_epoch_s >= until_epoch_s {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(we.driver, edd.driver),
                CAST(we.started_at AS INTEGER),
                CAST(we.finished_at AS INTEGER)
           FROM work_executions we
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          WHERE CAST(we.finished_at AS INTEGER) > ?1
            AND CAST(we.finished_at AS INTEGER) <= ?2
            AND we.started_at IS NOT NULL",
    )?;
    let rows = stmt.query_map(params![since_epoch_s, until_epoch_s], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, Option<i64>>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (Some(driver), Some(started_at), Some(finished_at)) = row? else {
            continue;
        };
        if !driver.is_empty() && finished_at > started_at {
            out.push(RouterFleetFinished {
                driver,
                started_at_epoch_s: started_at,
                finished_at_epoch_s: finished_at,
            });
        }
    }
    Ok(out)
}
