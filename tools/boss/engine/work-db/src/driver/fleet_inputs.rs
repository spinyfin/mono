//! One-transaction read of the stored state the router fleet snapshot needs.
//!
//! This module never probes a provider. Mapping into router types lives in
//! `router-fleet` so this crate does not depend on the policy crate.

use std::collections::BTreeMap;

use boss_protocol::{
    BedrockConcurrencyLimit, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DriverQuotaEntry, DriverTrafficSplit,
    KiroConcurrencyLimit,
};
use rusqlite::Connection;

use crate::*;

/// Stored engine state for one fleet snapshot. Loaded inside one deferred
/// transaction.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RouterFleetInputs {
    pub traffic_split: DriverTrafficSplit,
    pub bedrock_traffic_allocation: bool,
    pub openrouter_traffic_allocation: bool,
    /// Effective per-driver routing switches, including unset switches derived
    /// from the current split. Empty falls back to the split in the adapter.
    #[builder(default)]
    pub route_driver_switches: BTreeMap<String, bool>,
    pub openrouter_max_workers: u32,
    pub quota_samples: Vec<DriverQuotaEntry>,
    pub funded_credit_coverage: BTreeMap<String, bool>,
    pub exhaustion: BTreeMap<String, DriverExhaustion>,
    pub credential_failures: BTreeMap<String, DriverCredentialFailure>,
    pub cli_refusals: BTreeMap<String, String>,
    pub live: Vec<RouterFleetLive>,
    pub queued: Vec<RouterFleetQueued>,
    pub finished: Vec<RouterFleetFinished>,
    pub kiro_concurrency: Option<KiroConcurrencyLimit>,
    pub bedrock_concurrency: Option<BedrockConcurrencyLimit>,
    /// Executions counted in a concurrency occupancy above, by id, with the
    /// driver whose slot each holds.
    #[builder(default)]
    pub(crate) concurrency_slots: BTreeMap<String, String>,
}

/// A live launch (`claimed` / `running` / `waiting_human`) with a resolved driver.
#[derive(Debug, Clone)]
pub struct RouterFleetLive {
    pub execution_id: String,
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

impl RouterFleetInputs {
    /// Executions counted in Kiro or Bedrock concurrency occupancy, keyed by
    /// execution id with the driver slug whose slot each holds.
    pub fn concurrency_slots(&self) -> &BTreeMap<String, String> {
        &self.concurrency_slots
    }

    /// The fleet as `execution_id` sees it when it is admitted: without itself,
    /// so a claimed row can fill the slot it already holds. A read made before
    /// the row was live holds nothing to remove.
    pub(crate) fn excluding_execution(&self, execution_id: &str) -> Self {
        let mut fleet = self.clone();
        fleet.live.retain(|row| row.execution_id != execution_id);
        let occupancy = match fleet.concurrency_slots.remove(execution_id).as_deref() {
            Some(boss_protocol::DRIVER_SLUG_KIRO) => fleet.kiro_concurrency.as_mut().map(|cap| &mut cap.occupancy),
            Some(boss_protocol::DRIVER_SLUG_BEDROCK) => {
                fleet.bedrock_concurrency.as_mut().map(|cap| &mut cap.occupancy)
            }
            _ => None,
        };
        if let Some(occupancy) = occupancy {
            *occupancy = occupancy.saturating_sub(1);
        }
        fleet
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read every input the router fleet snapshot needs inside one deferred
    /// transaction. The adapter that maps this into a `FleetSnapshot` lives in
    /// `router-fleet`.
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
    let mut inputs = load_router_fleet_state_conn(conn, now_epoch_s)?;
    inputs.quota_samples = super::driver_quota_history::load_quota_samples(conn, since, now_epoch_s)?
        .into_iter()
        .map(|row| row.entry)
        .collect();
    inputs.queued = load_queued(conn)?;
    inputs.finished = load_finished(conn, since, now_epoch_s)?;
    Ok(inputs)
}

/// Canonical rendering of the fleet state routing reads, for change detection.
/// It renders what [`load_router_fleet_state_conn`] loads, so a new state input
/// is covered without listing it here. Holds are taken as active at
/// `now_epoch_s`, so an expiry changes the result. `excluding_execution_id`
/// keeps a row's own `ready <-> claimed` transitions out of it.
pub(crate) fn router_fleet_signature_conn(
    conn: &Connection,
    now_epoch_s: i64,
    excluding_execution_id: Option<&str>,
) -> Result<String> {
    let mut state = load_router_fleet_state_conn(conn, now_epoch_s)?;
    if let Some(execution_id) = excluding_execution_id {
        state = state.excluding_execution(execution_id);
    }
    state.live.sort_by(|a, b| a.execution_id.cmp(&b.execution_id));
    // A hold waiting on a preparing probe is renewed from `now` on every read.
    let rolling = now_epoch_s.saturating_add(super::driver_exhaustion::DRIVER_PROBE_HOLD_SECS);
    for entry in state.exhaustion.values_mut() {
        if entry.until_epoch_s == rolling {
            entry.until_epoch_s = 0;
        }
        if entry.refusal_until_epoch_s == Some(rolling) {
            entry.refusal_until_epoch_s = Some(0);
        }
    }
    // Probe window counters accumulate without changing what may be admitted,
    // and the progress sentence is rendered from them.
    if let Some(bedrock) = state.bedrock_concurrency.as_mut() {
        bedrock.probe_active_secs = None;
        bedrock.probe_admitted_requests = None;
        bedrock.probe_throttled_attempts = None;
        bedrock.progress_line = None;
    }
    // Quota samples are append-only history: a marker stands for them.
    let quota_marker = super::driver_quota_history::quota_sample_marker(conn)?;
    Ok(format!("{state:?} {quota_marker:?}"))
}

/// Every input except the histories (quota samples, queued and finished runs).
fn load_router_fleet_state_conn(conn: &Connection, now_epoch_s: i64) -> Result<RouterFleetInputs> {
    let traffic_split = super::driver_allocation::load_driver_traffic_split_conn(conn)?;
    let bedrock_traffic_allocation = super::driver_allocation::bedrock_traffic_allocation_enabled(conn)?;
    let openrouter_traffic_allocation = super::driver_allocation::openrouter_traffic_allocation_enabled(conn)?;
    let route_driver_switches = crate::route_flags::load_route_driver_switches_conn(conn)?;
    let openrouter_max_workers = crate::openrouter_concurrency::max_workers_setting(conn)?.max_workers;
    let (mut exhaustion, _) = super::driver_exhaustion::reconcile_view_at(conn, now_epoch_s)?;
    super::driver_exhaustion::credits::project_at(conn, &mut exhaustion, now_epoch_s)?;
    exhaustion.retain(|driver, entry| {
        entry.until_epoch_s > now_epoch_s
            && !entry.covered_by_credits()
            && !crate::kiro_concurrency::is_kiro_credit_rate_entry(driver, entry)
    });
    let stored_credentials = super::driver_credentials::active(conn)?;
    let mut credential_failures = BTreeMap::new();
    for driver in &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        if let Some(failure) = stored_credentials.get(super::driver_credentials::credential_owner(driver)) {
            credential_failures.insert((*driver).to_owned(), failure.clone());
        }
    }
    let cli_refusals = super::driver_cli_admission::refusals_at(conn, now_epoch_s)?;
    let mut funded_credit_coverage = crate::agy_credits::available(conn, now_epoch_s)?;
    for driver in [DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX] {
        funded_credit_coverage.insert(
            driver.to_owned(),
            super::driver_exhaustion::credits::available(conn, driver, now_epoch_s)?,
        );
    }
    let live = load_live(conn)?;
    let kiro_concurrency = crate::kiro_concurrency::projected_status(conn, now_epoch_s)?;
    let bedrock_concurrency = crate::kiro_concurrency::bedrock_limit_status(conn)?;
    Ok(RouterFleetInputs {
        traffic_split,
        bedrock_traffic_allocation,
        openrouter_traffic_allocation,
        route_driver_switches,
        openrouter_max_workers,
        quota_samples: Vec::new(),
        funded_credit_coverage,
        exhaustion,
        credential_failures,
        cli_refusals,
        live,
        queued: Vec::new(),
        finished: Vec::new(),
        kiro_concurrency,
        bedrock_concurrency,
        concurrency_slots: crate::kiro_concurrency::slot_holders(conn)?,
    })
}

fn load_live(conn: &Connection) -> Result<Vec<RouterFleetLive>> {
    Ok(super::execution_slices::query_live_executions(conn, true)?
        .into_iter()
        .map(|row| RouterFleetLive {
            execution_id: row.id,
            driver: row.driver,
            started_at_epoch_s: row.started_at,
        })
        .collect())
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
    Ok(
        super::execution_slices::query_finished_since(conn, since_epoch_s, until_epoch_s)?
            .into_iter()
            .map(|row| RouterFleetFinished {
                driver: row.driver,
                started_at_epoch_s: row.started_at,
                finished_at_epoch_s: row.finished_at,
            })
            .collect(),
    )
}
