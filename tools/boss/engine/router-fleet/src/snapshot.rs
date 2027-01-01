//! Maps stored engine state into a [`FleetSnapshot`]. Never probes a provider.

use std::collections::BTreeMap;
use std::str::FromStr;

use anyhow::Result;
use boss_engine_router::{
    AllowanceId, Band, BurnInterval, ConcurrencyCap, DriverCreditCoverage, DriverState, FleetSnapshot, Hold,
    IncludedBudget, QuotaWindow, ReviewRole, SampleStatus, WindowRole, WorkContext,
};
use boss_protocol::{
    CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX, DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK,
    DRIVER_SLUG_KIRO, DRIVER_SLUG_OPENROUTER, DriverQuotaEntry, DriverQuotaLimit, DriverQuotaOutcome,
    DriverQuotaWindow, DriverTrafficSplit, ExecutionKind, MINUTES_PER_WEEK, TaskKind,
};
use boss_work_db::{
    CLI_ADMISSION_RETRY_SECS, CONCURRENCY_RECHECK_SECS, RouterFleetInputs, RouterFleetLive, RouterFleetQueued, WorkDb,
};

use crate::prepared::{DRIVER_COUNT, DriverFinishedIndex, build_finished_indices, driver_index};

/// Cache TTL and sampler cadence: a completed sample is fresh through this age.
const SAMPLE_FRESH_SECS: i64 = boss_work_db::DRIVER_QUOTA_SAMPLE_INTERVAL.as_secs() as i64;

/// Build a [`FleetSnapshot`] from stored probes, holds, launches and history.
/// Reads inside one work-db transaction and does not contact any provider.
pub fn load_fleet_snapshot(db: &WorkDb, now_epoch_s: i64) -> Result<FleetSnapshot> {
    Ok(map_fleet_snapshot(
        db.load_router_fleet_inputs(now_epoch_s)?,
        now_epoch_s,
    ))
}

pub(crate) fn map_fleet_snapshot(inputs: RouterFleetInputs, now_epoch_s: i64) -> FleetSnapshot {
    let finished_indices = build_finished_indices(&inputs.finished);
    let live_by_driver = group_live_by_driver(&inputs.live);
    let samples_by_driver = group_samples_by_driver(&inputs.quota_samples);

    let mut drivers = BTreeMap::new();
    for slug in &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        drivers.insert(
            (*slug).to_owned(),
            DriverState {
                enabled: driver_enabled(&inputs, slug),
                credit_coverage: credit_coverage(&inputs, slug),
                ..DriverState::default()
            },
        );
    }

    for (di, slug) in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.iter().enumerate() {
        let Some(state) = drivers.get_mut(*slug) else {
            continue;
        };
        populate_driver_windows(
            state,
            slug,
            &samples_by_driver[di],
            now_epoch_s,
            |driver, start, end| indexed_worker_seconds(&finished_indices, &live_by_driver, driver, start, end),
        );
    }
    apply_quota_holds(&mut drivers, &inputs);
    apply_credential_holds(&mut drivers, &inputs);
    apply_cli_holds(&mut drivers, &inputs, now_epoch_s);
    apply_running_and_demand(&mut drivers, &inputs);
    apply_concurrency(&mut drivers, &inputs, now_epoch_s);

    let burn_intervals = build_burn_intervals(&samples_by_driver, |driver, start, end| {
        indexed_worker_seconds(&finished_indices, &live_by_driver, driver, start, end)
    });

    FleetSnapshot {
        drivers,
        now_epoch_s,
        admission: Default::default(),
        burn_intervals,
    }
}

pub(crate) fn driver_enabled(inputs: &RouterFleetInputs, driver: &str) -> bool {
    // The adapter's switch is authoritative for the seven routed drivers.
    // OpenRouter has no route_driver switch and keeps its allocation flag.
    let switch = boss_work_db::route_driver_flag_name(driver)
        .and_then(|flag| inputs.route_driver_switches.get(flag).copied())
        .or_else(|| inputs.route_driver_switches.get(driver).copied());
    if let Some(enabled) = switch {
        return enabled;
    }
    let share = inputs.traffic_split.share_for(driver).unwrap_or(0);
    if share == 0 {
        return false;
    }
    match driver {
        DRIVER_SLUG_BEDROCK => inputs.bedrock_traffic_allocation,
        DRIVER_SLUG_OPENROUTER => inputs.openrouter_traffic_allocation,
        _ => true,
    }
}

/// Work-db stores one effective answer (switch on, observation fresh, credits
/// usable), so both router fields carry it.
pub(crate) fn credit_coverage(inputs: &RouterFleetInputs, driver: &str) -> Option<DriverCreditCoverage> {
    inputs
        .funded_credit_coverage
        .get(driver)
        .map(|&covered| DriverCreditCoverage {
            enabled: covered,
            available: covered,
        })
}

pub(crate) fn populate_driver_windows<S>(
    state: &mut DriverState,
    slug: &str,
    samples: &[S],
    now: i64,
    mut worker_seconds_fn: impl FnMut(&str, i64, i64) -> u64,
) where
    S: std::borrow::Borrow<DriverQuotaEntry>,
{
    state.windows.clear();
    state.worker_seconds_since_reading = 0;
    let Some(usable) = usable_sample(slug, samples, now) else {
        return;
    };
    let UsableSample {
        observed,
        windows,
        carried_over,
    } = usable;
    state.windows = windows
        .iter()
        .filter_map(|limit| map_window(slug, limit, observed, carried_over, now))
        .collect();
    let used_up = windows.iter().any(|limit| {
        (slug != DRIVER_SLUG_KIRO && (limit.is_summary || limit.applies_to_dispatch) && limit.used_percent >= 100.0)
            || (slug == DRIVER_SLUG_KIRO
                && matches!((limit.used_amount, limit.limit_amount), (Some(used), Some(total)) if used >= total))
    });
    let included_unknown = windows.iter().all(|limit| is_reset_sentinel(limit))
        || (slug == DRIVER_SLUG_KIRO
            && !windows
                .iter()
                .any(|limit| limit.used_amount.is_some() && limit.limit_amount.is_some()));
    for window in &mut state.windows {
        window.included_budget = if used_up {
            if slug == "claude" {
                IncludedBudget::InferredUsedUp
            } else {
                IncludedBudget::UsedUp
            }
        } else if included_unknown {
            IncludedBudget::Unknown
        } else {
            IncludedBudget::Available
        };
        window.worker_seconds_by_consumer = Some(
            window
                .allowance
                .consumers()
                .iter()
                .map(|consumer| ((*consumer).to_owned(), worker_seconds_fn(consumer, observed, now)))
                .collect(),
        );
    }
    state.worker_seconds_since_reading = worker_seconds_fn(slug, observed, now);
}

pub(crate) fn group_samples_by_driver<'a>(
    samples: &'a [DriverQuotaEntry],
) -> [Vec<&'a DriverQuotaEntry>; DRIVER_COUNT] {
    let mut by_driver: [Vec<&'a DriverQuotaEntry>; DRIVER_COUNT] = std::array::from_fn(|_| Vec::new());
    for sample in samples {
        if let Some(di) = driver_index(sample.driver.as_str()) {
            by_driver[di].push(sample);
        }
    }
    by_driver
}

fn group_live_by_driver<'a>(live: &'a [RouterFleetLive]) -> [Vec<&'a RouterFleetLive>; DRIVER_COUNT] {
    let mut by_driver: [Vec<&'a RouterFleetLive>; DRIVER_COUNT] = std::array::from_fn(|_| Vec::new());
    for row in live {
        if let Some(di) = driver_index(row.driver.as_str()) {
            by_driver[di].push(row);
        }
    }
    by_driver
}

fn indexed_worker_seconds(
    finished_indices: &[DriverFinishedIndex; DRIVER_COUNT],
    live_by_driver: &[Vec<&RouterFleetLive>; DRIVER_COUNT],
    driver: &str,
    start: i64,
    end: i64,
) -> u64 {
    if start >= end {
        return 0;
    }
    let Some(di) = driver_index(driver) else {
        return 0;
    };
    let mut seconds = finished_indices[di].overlap(start, end);
    for row in &live_by_driver[di] {
        let Some(started) = row.started_at_epoch_s else {
            continue;
        };
        seconds = seconds.saturating_add(overlap(started, end, start, end));
    }
    seconds
}

/// The windows of one stored reading that still describe the current period.
pub(crate) struct UsableSample<'a> {
    pub(crate) observed: i64,
    pub(crate) windows: Vec<&'a DriverQuotaLimit>,
    /// Read from an earlier sample because later probes failed. Never fresh.
    pub(crate) carried_over: bool,
}

/// Latest usable sample for `driver`. A failed probe keeps the last successful
/// reading: Kiro keeps its current-period plan reading, and other drivers keep
/// each window whose reset has not passed, marked stale.
pub(crate) fn usable_sample<'a, S>(driver: &str, samples: &'a [S], now: i64) -> Option<UsableSample<'a>>
where
    S: std::borrow::Borrow<DriverQuotaEntry>,
{
    let readings = || {
        samples.iter().rev().filter_map(|sample| {
            let entry = sample.borrow();
            match &entry.outcome {
                DriverQuotaOutcome::Reading(reading) => Some((entry, reading)),
                DriverQuotaOutcome::Unavailable { .. } => None,
            }
        })
    };
    let (sample, reading, carried_over) = if driver == DRIVER_SLUG_KIRO {
        let (sample, reading) = readings().find(|(_, reading)| {
            !reading.windows.is_empty()
                && reading.windows.iter().all(|window| {
                    window
                        .resets_at_text
                        .as_deref()
                        .and_then(boss_engine_router::conservative_date_reset_epoch)
                        .is_none_or(|reset| reset > now)
                })
        })?;
        (sample, reading, false)
    } else {
        let (sample, reading) = readings().next()?;
        let carried_over = samples
            .last()
            .is_some_and(|latest| !std::ptr::eq(latest.borrow(), sample));
        (sample, reading, carried_over)
    };
    let observed = sample.observed_at_epoch_s;
    let windows: Vec<_> = reading
        .windows
        .iter()
        .filter(|limit| !carried_over || !reset_passed(limit, observed, now))
        .collect();
    (!windows.is_empty()).then_some(UsableSample {
        observed,
        windows,
        carried_over,
    })
}

/// Whether the window read at `observed` has reset by `now`. Without a reported
/// reset instant or date, a window has reset once its whole length has elapsed.
fn reset_passed(limit: &DriverQuotaLimit, observed: i64, now: i64) -> bool {
    let minutes = i64::from(window_minutes(limit.window));
    limit
        .resets_at_epoch_s
        .filter(|epoch| *epoch > 0)
        .or_else(|| {
            limit
                .resets_at_text
                .as_deref()
                .and_then(boss_engine_router::conservative_date_reset_epoch)
        })
        .or_else(|| (minutes > 0).then(|| observed.saturating_add(minutes * 60)))
        .is_some_and(|reset| reset <= now)
}

fn map_window(
    driver: &str,
    limit: &DriverQuotaLimit,
    observed: i64,
    carried_over: bool,
    now: i64,
) -> Option<QuotaWindow> {
    let allowance = allowance_for(driver)?;
    let sentinel = is_reset_sentinel(limit);
    let date_only = limit.resets_at_text.as_deref().is_some_and(is_date_only);
    Some(
        QuotaWindow::builder()
            .id(limit.id.clone())
            .allowance(allowance)
            .role(if limit.applies_to_dispatch {
                WindowRole::DispatchLimit
            } else {
                WindowRole::Pacing
            })
            .used_bps(used_bps(limit.used_percent))
            .maybe_credits_used_milli(amount_milli(limit.used_amount))
            .maybe_credits_total_milli(amount_milli(limit.limit_amount))
            .observed_at_epoch_s(observed)
            .maybe_resets_at_epoch_s(limit.resets_at_epoch_s.filter(|epoch| *epoch > 0))
            .maybe_resets_at_date(date_only.then(|| limit.resets_at_text.clone()).flatten())
            .reset_is_bound(date_only)
            .status(if sentinel {
                SampleStatus::ResetSentinel
            } else if !carried_over && now.saturating_sub(observed) <= SAMPLE_FRESH_SECS {
                SampleStatus::Fresh
            } else {
                SampleStatus::Stale
            })
            .window_minutes(window_minutes(limit.window))
            .build(),
    )
}

pub(crate) fn allowance_for(driver: &str) -> Option<AllowanceId> {
    AllowanceId::bindings(driver).first().copied()
}

fn used_bps(percent: f64) -> u32 {
    if !percent.is_finite() || percent <= 0.0 {
        return 0;
    }
    (percent * 100.0).round().clamp(0.0, f64::from(u32::MAX)) as u32
}

fn amount_milli(amount: Option<f64>) -> Option<u64> {
    let value = amount.filter(|value| value.is_finite() && *value >= 0.0)?;
    let milli = (value * 1000.0).round();
    (milli >= 0.0 && milli <= u64::MAX as f64).then_some(milli as u64)
}

fn is_date_only(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..].iter().all(u8::is_ascii_digit)
}

fn is_reset_sentinel(limit: &DriverQuotaLimit) -> bool {
    limit.resets_at_epoch_s.filter(|epoch| *epoch > 0).is_none()
        && limit.resets_at_text.as_deref().is_none_or(str::is_empty)
        && limit.used_percent == 0.0
}

fn window_minutes(window: DriverQuotaWindow) -> u32 {
    match window {
        DriverQuotaWindow::Weekly => MINUTES_PER_WEEK,
        DriverQuotaWindow::Other { minutes } => minutes,
    }
}

pub(crate) fn apply_quota_holds(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs) {
    for (driver, entry) in &inputs.exhaustion {
        let Some(state) = drivers.get_mut(driver) else {
            continue;
        };
        state.holds.push(Hold {
            reason: entry.effective_refusal_message().to_owned(),
            next_eligible_at: Some(entry.until_epoch_s),
        });
    }
    let gemini_holds = drivers
        .get(DRIVER_SLUG_AGY)
        .map(|state| state.holds.clone())
        .unwrap_or_default();
    if let Some(agy_3p) = drivers.get_mut(DRIVER_SLUG_AGY_3P) {
        for hold in gemini_holds {
            agy_3p.holds.push(hold);
        }
    }
}

pub(crate) fn apply_credential_holds(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs) {
    for (driver, failure) in &inputs.credential_failures {
        let Some(state) = drivers.get_mut(driver) else {
            continue;
        };
        state.holds.push(Hold {
            reason: failure.reason.clone(),
            next_eligible_at: None,
        });
    }
}

fn apply_cli_holds(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs, now: i64) {
    for (driver, reason) in &inputs.cli_refusals {
        let Some(state) = drivers.get_mut(driver) else {
            continue;
        };
        state.holds.push(cli_hold(reason, now));
    }
}

/// The hold a CLI admission refusal puts on its driver.
pub(crate) fn cli_hold(reason: &str, now: i64) -> Hold {
    Hold {
        reason: reason.to_owned(),
        next_eligible_at: Some(now.saturating_add(CLI_ADMISSION_RETRY_SECS)),
    }
}

pub(crate) fn apply_running_and_demand(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs) {
    for live in &inputs.live {
        if let Some(state) = drivers.get_mut(live.driver.as_str()) {
            state.running = state.running.saturating_add(1);
        }
    }
    for queued in &inputs.queued {
        let Some(state) = drivers.get_mut(queued.driver.as_str()) else {
            continue;
        };
        match queued_band(queued) {
            Band::Finish => state.queued_finish = state.queued_finish.saturating_add(1),
            Band::Start => state.queued_start = state.queued_start.saturating_add(1),
            Band::Background => state.queued_background = state.queued_background.saturating_add(1),
        }
    }
}

fn queued_band(queued: &RouterFleetQueued) -> Band {
    let Ok(execution_kind) = ExecutionKind::from_str(&queued.execution_kind) else {
        return Band::Start;
    };
    let task_kind = queued
        .task_kind
        .as_deref()
        .and_then(|kind| TaskKind::from_str(kind).ok())
        .unwrap_or(TaskKind::Task);
    let review_role = (execution_kind == ExecutionKind::PrReview).then(|| {
        if queued.created_via.starts_with(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX) {
            ReviewRole::PostMerge
        } else {
            ReviewRole::Solo
        }
    });
    WorkContext {
        execution_kind,
        task_kind,
        created_via: queued.created_via.clone(),
        review_role,
        critical: queued.critical,
    }
    .band()
}

fn apply_concurrency(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs, now: i64) {
    let caps = CapReadings::from_inputs(inputs);
    for (slug, state) in drivers.iter_mut() {
        caps.apply(slug, state, None, now);
    }
}

/// One stored concurrency cap: `(limit, occupancy, last signal)`.
type CapReading = (u32, u32, Option<String>);

/// The concurrency caps of the drivers that have one.
#[derive(Debug, Clone)]
pub(crate) struct CapReadings {
    kiro: Option<CapReading>,
    bedrock: Option<CapReading>,
    openrouter_max_workers: u32,
}

impl CapReadings {
    pub(crate) fn from_inputs(inputs: &RouterFleetInputs) -> Self {
        Self {
            kiro: inputs
                .kiro_concurrency
                .as_ref()
                .map(|kiro| (kiro.limit, kiro.occupancy, Some(kiro.last_signal.clone()))),
            bedrock: inputs
                .bedrock_concurrency
                .as_ref()
                .map(|bedrock| (bedrock.limit, bedrock.occupancy, bedrock.last_signal.clone())),
            openrouter_max_workers: inputs.openrouter_max_workers,
        }
    }

    /// Set the cap of driver `slug`, if it has one. `excluded_slot` is the
    /// driver whose stored occupancy still counts the execution being routed.
    /// `state.running` must already be set.
    pub(crate) fn apply(&self, slug: &str, state: &mut DriverState, excluded_slot: Option<&str>, now: i64) {
        let (label, reading) = match slug {
            DRIVER_SLUG_KIRO => ("Kiro", self.kiro.as_ref()),
            DRIVER_SLUG_BEDROCK => ("Bedrock", self.bedrock.as_ref()),
            DRIVER_SLUG_OPENROUTER => {
                state.concurrency = Some(concurrency_cap(
                    "OpenRouter",
                    self.openrouter_max_workers,
                    state.running,
                    None,
                    now,
                ));
                return;
            }
            _ => return,
        };
        state.concurrency = reading.map(|(limit, occupancy, signal)| {
            let occupancy = if excluded_slot == Some(slug) {
                occupancy.saturating_sub(1)
            } else {
                *occupancy
            };
            concurrency_cap(label, *limit, occupancy, signal.clone(), now)
        });
    }
}

pub(crate) fn concurrency_cap(
    label: &str,
    limit: u32,
    occupancy: u32,
    signal: Option<String>,
    now_epoch_s: i64,
) -> ConcurrencyCap {
    let mut cap = ConcurrencyCap {
        limit,
        occupancy,
        next_eligible_at: None,
        reason: None,
    };
    if cap.at_limit() {
        cap.next_eligible_at = Some(now_epoch_s.saturating_add(CONCURRENCY_RECHECK_SECS));
        let base = format!("{label} concurrency cap reached ({occupancy}/{limit})");
        cap.reason = Some(match signal.filter(|signal| !signal.is_empty()) {
            Some(signal) => format!("{base}: {signal}"),
            None => base,
        });
    }
    cap
}

pub(crate) fn build_burn_intervals(
    by_driver: &[Vec<&DriverQuotaEntry>; DRIVER_COUNT],
    mut worker_seconds_fn: impl FnMut(&str, i64, i64) -> u64,
) -> Vec<BurnInterval> {
    let mut intervals = Vec::new();
    for (di, slug) in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.iter().enumerate() {
        let Some(allowance) = allowance_for(slug) else {
            continue;
        };
        let samples = &by_driver[di];
        if samples.is_empty() {
            continue;
        }
        let mut by_window: BTreeMap<&str, Vec<(i64, &DriverQuotaLimit)>> = BTreeMap::new();
        for sample in samples {
            let DriverQuotaOutcome::Reading(reading) = &sample.outcome else {
                continue;
            };
            for limit in &reading.windows {
                by_window
                    .entry(limit.id.as_str())
                    .or_default()
                    .push((sample.observed_at_epoch_s, limit));
            }
        }
        for (window_id, points) in by_window {
            for pair in points.windows(2) {
                let (start_at, start) = pair[0];
                let (end_at, end) = pair[1];
                if end_at <= start_at {
                    continue;
                }
                let native = worker_seconds_fn(slug, start_at, end_at);
                let auxiliary = if *slug == DRIVER_SLUG_AGY {
                    worker_seconds_fn(DRIVER_SLUG_AGY_3P, start_at, end_at)
                } else {
                    0
                };
                intervals.push(BurnInterval {
                    allowance,
                    window_id: window_id.to_owned(),
                    start_epoch_s: start_at,
                    end_epoch_s: end_at,
                    start_used_bps: used_bps(start.used_percent),
                    end_used_bps: used_bps(end.used_percent),
                    start_credits_milli: amount_milli(start.used_amount),
                    end_credits_milli: amount_milli(end.used_amount),
                    native_worker_seconds: native,
                    auxiliary_worker_seconds: auxiliary,
                    crossed_reset: start.reset_marks().crossed_reset(end.reset_marks(), end_at),
                    crossed_billing_period: start.resets_at_text != end.resets_at_text
                        && start.resets_at_text.is_some()
                        && end.resets_at_text.is_some(),
                });
            }
        }
    }
    intervals
}

pub(crate) fn overlap(started: i64, finished: i64, start: i64, end: i64) -> u64 {
    let lo = started.max(start);
    let hi = finished.min(end);
    i64::max(hi - lo, 0) as u64
}
