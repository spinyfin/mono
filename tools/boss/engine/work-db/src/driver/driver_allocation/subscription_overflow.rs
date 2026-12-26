//! Overflow-only routing for Bedrock, the pay-per-token driver.
//!
//! In [`BedrockRoutingMode::OverflowOnly`] Bedrock takes no part in the
//! traffic split. Allocation places work on the subscriptions as usual, and
//! only when that would hold the run because every subscription that could
//! take it is exhausted does [`place`] offer the run to Bedrock. Credits on
//! those subscriptions are spent first: a driver with usable credits is not
//! exhausted.

use boss_feature_flags::BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG;
use boss_protocol::{BedrockRoutingMode, BedrockRoutingSetting, EffortLevel, ReasoningMode};

use super::*;

const METADATA_KEY_BEDROCK_ROUTING_MODE: &str = "bedrock_routing_mode";

/// The stored mode and its kill switch. An absent or unrecognised mode is
/// share-of-split.
pub(crate) fn setting(conn: &Connection) -> Result<BedrockRoutingSetting> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [METADATA_KEY_BEDROCK_ROUTING_MODE],
            |row| row.get(0),
        )
        .optional()?;
    Ok(BedrockRoutingSetting {
        mode: stored
            .as_deref()
            .and_then(BedrockRoutingMode::parse)
            .unwrap_or_default(),
        overflow_enabled: metadata_flag_enabled(conn, BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG)?,
    })
}

/// Whether Bedrock is held out of the split and kept for overflow.
pub(crate) fn is_active(conn: &Connection) -> Result<bool> {
    Ok(setting(conn)?.overflow_only() && bedrock_traffic_allocation_enabled(conn)?)
}

/// The unpinned launch being placed.
#[derive(bon::Builder)]
pub(super) struct OverflowRun<'a> {
    pub work_item_id: &'a str,
    pub kind: &'a ExecutionKind,
    pub task_kind: &'a TaskKind,
    pub model_override: Option<&'a str>,
    pub design_or_investigation_tier: bool,
    pub probe: Option<&'a str>,
}

/// Offer a run the split would hold to Bedrock. Returns the Bedrock placement,
/// a wait naming what holds Bedrock (its spending limit, concurrency cap or
/// another refusal), or `held` unchanged when overflow does not apply.
pub(super) fn place(conn: &Connection, run: &OverflowRun<'_>, held: anyhow::Error) -> Result<ProbeDriverRouting> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let Some(subscriptions) = held.downcast_ref::<DriverAllocationWait>().cloned() else {
        return Err(held);
    };
    if !all_exhausted(conn, &subscriptions, run.probe, now)? || !is_routine(conn, run)? || !bedrock_eligible(conn, run)?
    {
        return Err(held);
    }
    let bedrock_hold = match crate::driver_exhaustion::available_drivers_with_model(
        conn,
        &[DRIVER_SLUG_BEDROCK],
        run.probe,
        run.model_override,
    ) {
        Ok(filtered) if !filtered.available.contains(&DRIVER_SLUG_BEDROCK) => return Err(held),
        Ok(_) => crate::kiro_concurrency::at_limit_for_driver(conn, DRIVER_SLUG_BEDROCK, run.probe, now)?
            .then(|| DriverAllocationWait::bedrock_concurrency(None, now)),
        Err(err) => match err.downcast_ref::<DriverAllocationWait>() {
            Some(wait) => Some(wait.clone()),
            None => return Err(err),
        },
    };
    let split = load_driver_traffic_split_conn(conn)?;
    if let Some(mut wait) = bedrock_hold {
        wait.overflow_from = subscriptions.drivers.clone();
        wait.drivers = subscriptions.drivers;
        wait.drivers.push(DRIVER_SLUG_BEDROCK.to_owned());
        wait.until_epoch_s = wait.until_epoch_s.min(subscriptions.until_epoch_s);
        wait.split = Some(split);
        return Err(wait.into());
    }
    Ok(ProbeDriverRouting::new(
        DriverDecision::subscription_overflow(DRIVER_SLUG_BEDROCK, split),
        subscriptions.drivers,
    ))
}

/// Whether every subscription the split offered this run is out of quota,
/// after credits. A busy, paced, signed-out or refused subscription is not.
fn all_exhausted(conn: &Connection, wait: &DriverAllocationWait, probe: Option<&str>, now: i64) -> Result<bool> {
    let entries = crate::driver_exhaustion::effective_exhaustion(conn)?;
    Ok(!wait.drivers.is_empty()
        && wait.drivers.iter().all(|driver| {
            driver != DRIVER_SLUG_BEDROCK
                && crate::driver_exhaustion::driver_blocking_until(&entries, driver, probe, now).is_some()
        }))
}

/// Routine work: an implementation or revision launch at standard reasoning
/// with trivial, small or medium effort. An unclassified effort is not
/// routine, because overflow spends money.
fn is_routine(conn: &Connection, run: &OverflowRun<'_>) -> Result<bool> {
    let implements = matches!(
        run.kind,
        ExecutionKind::TaskImplementation | ExecutionKind::ChoreImplementation | ExecutionKind::RevisionImplementation
    );
    if !implements || trial_launch_class(run.task_kind, run.kind).is_none() {
        return Ok(false);
    }
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT reasoning, effort_level FROM tasks WHERE id=?1",
            [run.work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((reasoning, effort)) = row else {
        return Ok(false);
    };
    let standard = match reasoning.as_deref() {
        None | Some("") => true,
        Some(value) => value.parse() == Ok(ReasoningMode::Standard),
    };
    let effort = effort.as_deref().and_then(|value| value.parse::<EffortLevel>().ok());
    Ok(standard
        && matches!(
            effort,
            Some(EffortLevel::Trivial | EffortLevel::Small | EffortLevel::Medium)
        ))
}

/// Whether Bedrock may run this launch at all: capability, model, tier and
/// host, the same gates the split applies.
fn bedrock_eligible(conn: &Connection, run: &OverflowRun<'_>) -> Result<bool> {
    let eligible = eligible_drivers_for(
        run.task_kind,
        run.kind,
        run.model_override,
        run.design_or_investigation_tier,
    );
    if !eligible.contains(&DRIVER_SLUG_BEDROCK) {
        return Ok(false);
    }
    if traffic_split_host_capability_enabled(conn)?
        && let Some(hosted) = crate::host_storage::hosted_drivers_on_enabled_hosts(conn)?
    {
        return Ok(hosted.contains(DRIVER_SLUG_BEDROCK));
    }
    Ok(true)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The Bedrock routing mode as the settings surfaces show it.
    pub fn bedrock_routing_setting(&self) -> Result<BedrockRoutingSetting> {
        let conn = self.connect()?;
        setting(&conn)
    }

    /// Persist the Bedrock routing mode and re-evaluate waiting work.
    pub fn set_bedrock_routing_mode(&self, mode: BedrockRoutingMode) -> Result<BedrockRoutingSetting> {
        self.write_bedrock_routing_metadata(METADATA_KEY_BEDROCK_ROUTING_MODE, mode.as_str())?;
        self.bedrock_routing_setting()
    }

    /// Mirror the `bedrock_subscription_overflow` kill switch into metadata
    /// and re-evaluate waiting work.
    pub fn set_bedrock_overflow_enforcement(&self, enabled: bool) -> Result<()> {
        self.write_bedrock_routing_metadata(BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG, &enabled.to_string())
    }

    fn write_bedrock_routing_metadata(&self, key: &str, value: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}
