//! Maps stored engine state into a [`FleetSnapshot`]. Never probes a provider.

use std::collections::BTreeMap;
use std::str::FromStr;

use anyhow::Result;
use boss_engine_router::{
    AllowanceId, Band, BurnInterval, DriverCreditCoverage, DriverState, FleetSnapshot, Hold, IncludedBudget,
    QuotaWindow, ReviewRole, SampleStatus, WindowRole, WorkContext,
};
use boss_protocol::{
    CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX, DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK,
    DRIVER_SLUG_KIRO, DriverQuotaEntry, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaWindow, ExecutionKind,
    MINUTES_PER_WEEK, TaskKind,
};
use boss_work_db::{
    CLI_ADMISSION_RETRY_SECS, FLEET_DRIVERS, RouterFleetFinished, RouterFleetInputs, RouterFleetLive,
    RouterFleetQueued, WorkDb,
};

use crate::concurrency_cap;

/// Cache TTL and sampler cadence: a completed sample is fresh through this age.
const SAMPLE_FRESH_SECS: i64 = boss_work_db::DRIVER_QUOTA_SAMPLE_INTERVAL.as_secs() as i64;

/// Build a [`FleetSnapshot`] from stored probes, holds, launches and history.
/// Reads inside one work-db transaction and does not contact any provider.
/// Unused outside tests until shadow routing lands.
pub fn load_fleet_snapshot(db: &WorkDb, now_epoch_s: i64) -> Result<FleetSnapshot> {
    Ok(map_fleet_snapshot(
        db.load_router_fleet_inputs(now_epoch_s)?,
        now_epoch_s,
    ))
}

fn map_fleet_snapshot(inputs: RouterFleetInputs, now_epoch_s: i64) -> FleetSnapshot {
    let mut drivers = BTreeMap::new();
    for slug in FLEET_DRIVERS {
        drivers.insert(
            (*slug).to_owned(),
            DriverState {
                enabled: driver_enabled(&inputs, slug),
                credit_coverage: credit_coverage(&inputs, slug),
                ..DriverState::default()
            },
        );
    }

    apply_windows_and_burn(&mut drivers, &inputs, now_epoch_s);
    apply_quota_holds(&mut drivers, &inputs);
    apply_credential_holds(&mut drivers, &inputs);
    apply_cli_holds(&mut drivers, &inputs, now_epoch_s);
    apply_running_and_demand(&mut drivers, &inputs);
    apply_concurrency(&mut drivers, &inputs, now_epoch_s);

    FleetSnapshot {
        drivers,
        now_epoch_s,
        admission: Default::default(),
        burn_intervals: burn_intervals(&inputs),
    }
}

fn driver_enabled(inputs: &RouterFleetInputs, driver: &str) -> bool {
    let share = inputs.traffic_split.share_for(driver).unwrap_or(0);
    if share == 0 {
        return false;
    }
    if driver == DRIVER_SLUG_BEDROCK {
        inputs.bedrock_traffic_allocation
    } else {
        true
    }
}

/// Work-db stores one effective answer (switch on, observation fresh, credits
/// usable), so both router fields carry it.
fn credit_coverage(inputs: &RouterFleetInputs, driver: &str) -> Option<DriverCreditCoverage> {
    inputs
        .funded_credit_coverage
        .get(driver)
        .map(|&covered| DriverCreditCoverage {
            enabled: covered,
            available: covered,
        })
}

fn apply_windows_and_burn(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs, now: i64) {
    let by_driver = samples_by_driver(&inputs.quota_samples);
    for slug in FLEET_DRIVERS {
        let Some(state) = drivers.get_mut(*slug) else {
            continue;
        };
        let samples = by_driver.get(*slug).map(Vec::as_slice).unwrap_or(&[]);
        let Some(sample) = usable_sample(slug, samples, now) else {
            continue;
        };
        let DriverQuotaOutcome::Reading(reading) = &sample.outcome else {
            continue;
        };
        let observed = sample.observed_at_epoch_s;
        state.windows = reading
            .windows
            .iter()
            .filter_map(|limit| map_window(slug, limit, observed, now))
            .collect();
        let used_up = reading.windows.iter().any(|limit| {
            (*slug != DRIVER_SLUG_KIRO
                && (limit.is_summary || limit.applies_to_dispatch)
                && limit.used_percent >= 100.0)
                || (slug == &DRIVER_SLUG_KIRO
                    && matches!((limit.used_amount, limit.limit_amount), (Some(used), Some(total)) if used >= total))
        });
        let included_unknown = reading.windows.iter().all(is_reset_sentinel)
            || (*slug == DRIVER_SLUG_KIRO
                && !reading
                    .windows
                    .iter()
                    .any(|limit| limit.used_amount.is_some() && limit.limit_amount.is_some()));
        for window in &mut state.windows {
            window.included_budget = if used_up {
                if *slug == "claude" {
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
                    .map(|consumer| {
                        (
                            (*consumer).to_owned(),
                            worker_seconds(&inputs.live, &inputs.finished, consumer, observed, now),
                        )
                    })
                    .collect(),
            );
        }
        state.worker_seconds_since_reading = worker_seconds(&inputs.live, &inputs.finished, slug, observed, now);
    }
}

fn samples_by_driver(samples: &[DriverQuotaEntry]) -> BTreeMap<&str, Vec<&DriverQuotaEntry>> {
    let mut by_driver: BTreeMap<&str, Vec<&DriverQuotaEntry>> = BTreeMap::new();
    for sample in samples {
        by_driver.entry(sample.driver.as_str()).or_default().push(sample);
    }
    by_driver
}

/// Latest usable sample for `driver`. Kiro keeps the last current-period
/// plan reading even when later samples failed or aged.
fn usable_sample<'a>(driver: &str, samples: &'a [&DriverQuotaEntry], now: i64) -> Option<&'a DriverQuotaEntry> {
    let usable = |sample: &&DriverQuotaEntry| matches!(&sample.outcome, DriverQuotaOutcome::Reading(reading) if !reading.windows.is_empty());
    if driver == DRIVER_SLUG_KIRO {
        samples.iter().rev().copied().filter(usable).find(|sample| {
            let DriverQuotaOutcome::Reading(reading) = &sample.outcome else {
                return false;
            };
            reading.windows.iter().all(|window| {
                window
                    .resets_at_text
                    .as_deref()
                    .and_then(boss_engine_router::conservative_date_reset_epoch)
                    .is_none_or(|reset| reset > now)
            })
        })
    } else {
        samples.last().copied().filter(usable)
    }
}

fn map_window(driver: &str, limit: &DriverQuotaLimit, observed: i64, now: i64) -> Option<QuotaWindow> {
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
            } else if now.saturating_sub(observed) <= SAMPLE_FRESH_SECS {
                SampleStatus::Fresh
            } else {
                SampleStatus::Stale
            })
            .window_minutes(window_minutes(limit.window))
            .build(),
    )
}

fn allowance_for(driver: &str) -> Option<AllowanceId> {
    match driver {
        "claude" => Some(AllowanceId::Claude),
        "codex" => Some(AllowanceId::Codex),
        "grok" => Some(AllowanceId::Grok),
        "agy" => Some(AllowanceId::Gemini),
        "agy-3p" => Some(AllowanceId::ThirdParty),
        "kiro" => Some(AllowanceId::KiroPlan),
        _ => None,
    }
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

fn apply_quota_holds(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs) {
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

fn apply_credential_holds(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs) {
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
        state.holds.push(Hold {
            reason: reason.clone(),
            next_eligible_at: Some(now.saturating_add(CLI_ADMISSION_RETRY_SECS)),
        });
    }
}

fn apply_running_and_demand(drivers: &mut BTreeMap<String, DriverState>, inputs: &RouterFleetInputs) {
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
    if let Some(state) = drivers.get_mut(DRIVER_SLUG_KIRO)
        && let Some(kiro) = &inputs.kiro_concurrency
    {
        state.concurrency = Some(concurrency_cap(
            "Kiro",
            kiro.limit,
            kiro.occupancy,
            Some(kiro.last_signal.clone()),
            now,
        ));
    }
    if let Some(state) = drivers.get_mut(DRIVER_SLUG_BEDROCK) {
        state.concurrency = inputs.bedrock_concurrency.as_ref().map(|bedrock| {
            concurrency_cap(
                "Bedrock",
                bedrock.limit,
                bedrock.occupancy,
                bedrock.last_signal.clone(),
                now,
            )
        });
    }
}

fn burn_intervals(inputs: &RouterFleetInputs) -> Vec<BurnInterval> {
    let by_driver = samples_by_driver(&inputs.quota_samples);
    let mut intervals = Vec::new();
    for slug in FLEET_DRIVERS {
        let Some(allowance) = allowance_for(slug) else {
            continue;
        };
        let Some(samples) = by_driver.get(*slug) else {
            continue;
        };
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
                let native = worker_seconds(&inputs.live, &inputs.finished, slug, start_at, end_at);
                let auxiliary = if *slug == DRIVER_SLUG_AGY {
                    worker_seconds(&inputs.live, &inputs.finished, DRIVER_SLUG_AGY_3P, start_at, end_at)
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
                    crossed_reset: crossed_reset(start, end, start_at, end_at),
                    crossed_billing_period: start.resets_at_text != end.resets_at_text
                        && start.resets_at_text.is_some()
                        && end.resets_at_text.is_some(),
                });
            }
        }
    }
    intervals
}

fn crossed_reset(start: &DriverQuotaLimit, end: &DriverQuotaLimit, start_at: i64, end_at: i64) -> bool {
    match (
        start.resets_at_epoch_s.filter(|epoch| *epoch > 0),
        end.resets_at_epoch_s.filter(|epoch| *epoch > 0),
    ) {
        (Some(left), Some(right)) if left != right => true,
        (Some(reset), _) if reset > start_at && reset <= end_at => true,
        _ => false,
    }
}

fn worker_seconds(
    live: &[RouterFleetLive],
    finished: &[RouterFleetFinished],
    driver: &str,
    start: i64,
    end: i64,
) -> u64 {
    if start >= end {
        return 0;
    }
    let mut seconds = 0_u64;
    for row in finished.iter().filter(|row| row.driver == driver) {
        seconds = seconds.saturating_add(overlap(row.started_at_epoch_s, row.finished_at_epoch_s, start, end));
    }
    for row in live.iter().filter(|row| row.driver == driver) {
        let Some(started) = row.started_at_epoch_s else {
            continue;
        };
        seconds = seconds.saturating_add(overlap(started, end, start, end));
    }
    seconds
}

fn overlap(started: i64, finished: i64, start: i64, end: i64) -> u64 {
    let lo = started.max(start);
    let hi = finished.min(end);
    i64::max(hi - lo, 0) as u64
}
