//! Equivalence tests comparing the indexed snapshot and prepared snapshot
//! against a direct reference implementation over generated histories.

use std::collections::BTreeMap;

use boss_engine_router::{
    AllowanceId, BurnInterval, ConcurrencyCap, DriverCreditCoverage, DriverState, FleetSnapshot, Hold, IncludedBudget,
    QuotaWindow, SampleStatus, WindowRole,
};
use boss_protocol::{
    BedrockConcurrencyLimit, DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_KIRO,
    DRIVER_SLUG_OPENROUTER, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaLimit, DriverQuotaOutcome,
    DriverQuotaReading, DriverQuotaWindow, DriverTrafficSplit, KiroConcurrencyLimit, MINUTES_PER_WEEK,
};
use boss_work_db::{
    CLI_ADMISSION_RETRY_SECS, CONCURRENCY_RECHECK_SECS, RouterFleetFinished, RouterFleetInputs, RouterFleetLive,
};

use super::PreparedFleetSnapshot;
use crate::snapshot::map_fleet_snapshot;

const SAMPLE_FRESH_SECS: i64 = boss_work_db::DRIVER_QUOTA_SAMPLE_INTERVAL.as_secs() as i64;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn range_usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn range_i64(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next_u64() as i64).rem_euclid(hi - lo)
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }
}

fn ref_overlap(started: i64, finished: i64, start: i64, end: i64) -> u64 {
    let lo = started.max(start);
    let hi = finished.min(end);
    i64::max(hi - lo, 0) as u64
}

fn ref_worker_seconds(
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
        seconds = seconds.saturating_add(ref_overlap(row.started_at_epoch_s, row.finished_at_epoch_s, start, end));
    }
    for row in live.iter().filter(|row| row.driver == driver) {
        let Some(started) = row.started_at_epoch_s else {
            continue;
        };
        seconds = seconds.saturating_add(ref_overlap(started, end, start, end));
    }
    seconds
}

fn ref_used_bps(percent: f64) -> u32 {
    if !percent.is_finite() || percent <= 0.0 {
        return 0;
    }
    (percent * 100.0).round().clamp(0.0, f64::from(u32::MAX)) as u32
}

fn ref_amount_milli(amount: Option<f64>) -> Option<u64> {
    let value = amount.filter(|value| value.is_finite() && *value >= 0.0)?;
    let milli = (value * 1000.0).round();
    (milli >= 0.0 && milli <= u64::MAX as f64).then_some(milli as u64)
}

fn ref_window_minutes(window: DriverQuotaWindow) -> u32 {
    match window {
        DriverQuotaWindow::Weekly => MINUTES_PER_WEEK,
        DriverQuotaWindow::Other { minutes } => minutes,
    }
}

fn ref_is_sentinel(limit: &DriverQuotaLimit) -> bool {
    limit.resets_at_epoch_s.filter(|epoch| *epoch > 0).is_none()
        && limit.resets_at_text.as_deref().is_none_or(str::is_empty)
        && limit.used_percent == 0.0
}

fn ref_reset_passed(limit: &DriverQuotaLimit, observed: i64, now: i64) -> bool {
    let minutes = i64::from(ref_window_minutes(limit.window));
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

fn ref_map_fleet_snapshot(inputs: &RouterFleetInputs, excluding: Option<&str>, now: i64) -> FleetSnapshot {
    let live: Vec<&RouterFleetLive> = inputs
        .live
        .iter()
        .filter(|row| excluding.is_none_or(|id| row.execution_id != id))
        .collect();
    let live_owned: Vec<RouterFleetLive> = live.into_iter().cloned().collect();

    let mut drivers = BTreeMap::new();
    for slug in crate::snapshot::fleet_drivers() {
        let share = inputs.traffic_split.share_for(slug).unwrap_or(0);
        let enabled = if share == 0 {
            false
        } else {
            match *slug {
                DRIVER_SLUG_BEDROCK => inputs.bedrock_traffic_allocation,
                DRIVER_SLUG_OPENROUTER => inputs.openrouter_traffic_allocation,
                _ => true,
            }
        };
        drivers.insert(
            (*slug).to_owned(),
            DriverState {
                enabled,
                credit_coverage: inputs
                    .funded_credit_coverage
                    .get(*slug)
                    .map(|&covered| DriverCreditCoverage {
                        enabled: covered,
                        available: covered,
                    }),
                ..DriverState::default()
            },
        );
    }

    let mut by_driver: BTreeMap<&str, Vec<&DriverQuotaEntry>> = BTreeMap::new();
    for sample in &inputs.quota_samples {
        by_driver.entry(sample.driver.as_str()).or_default().push(sample);
    }

    for slug in &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        let Some(state) = drivers.get_mut(*slug) else {
            continue;
        };
        let samples = by_driver.get(*slug).map(Vec::as_slice).unwrap_or(&[]);
        let readings = || {
            samples.iter().rev().filter_map(|sample| match &sample.outcome {
                DriverQuotaOutcome::Reading(reading) => Some((*sample, reading)),
                DriverQuotaOutcome::Unavailable { .. } => None,
            })
        };
        let found = if *slug == DRIVER_SLUG_KIRO {
            readings()
                .find(|(_, reading)| {
                    !reading.windows.is_empty()
                        && reading.windows.iter().all(|window| {
                            window
                                .resets_at_text
                                .as_deref()
                                .and_then(boss_engine_router::conservative_date_reset_epoch)
                                .is_none_or(|reset| reset > now)
                        })
                })
                .map(|(s, r)| (s, r, false))
        } else {
            readings()
                .next()
                .map(|(s, r)| (s, r, samples.last().is_some_and(|l| !std::ptr::eq(*l, s))))
        };
        let Some((sample, reading, carried_over)) = found else {
            continue;
        };
        let observed = sample.observed_at_epoch_s;
        let windows: Vec<_> = reading
            .windows
            .iter()
            .filter(|limit| !carried_over || !ref_reset_passed(limit, observed, now))
            .collect();
        if windows.is_empty() {
            continue;
        }
        state.windows = windows
            .iter()
            .filter_map(|limit| {
                let allowance = AllowanceId::bindings(slug).first().copied()?;
                let sentinel = ref_is_sentinel(limit);
                let date_only = limit
                    .resets_at_text
                    .as_deref()
                    .is_some_and(|t| t.len() == 10 && t.as_bytes()[4] == b'-' && t.as_bytes()[7] == b'-');
                Some(
                    QuotaWindow::builder()
                        .id(limit.id.clone())
                        .allowance(allowance)
                        .role(if limit.applies_to_dispatch {
                            WindowRole::DispatchLimit
                        } else {
                            WindowRole::Pacing
                        })
                        .used_bps(ref_used_bps(limit.used_percent))
                        .maybe_credits_used_milli(ref_amount_milli(limit.used_amount))
                        .maybe_credits_total_milli(ref_amount_milli(limit.limit_amount))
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
                        .window_minutes(ref_window_minutes(limit.window))
                        .build(),
                )
            })
            .collect();
        let used_up = windows.iter().any(|limit| {
            (*slug != DRIVER_SLUG_KIRO
                && (limit.is_summary || limit.applies_to_dispatch)
                && limit.used_percent >= 100.0)
                || (*slug == DRIVER_SLUG_KIRO
                    && matches!((limit.used_amount, limit.limit_amount), (Some(used), Some(total)) if used >= total))
        });
        let included_unknown = windows.iter().all(|limit| ref_is_sentinel(limit))
            || (*slug == DRIVER_SLUG_KIRO
                && !windows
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
                            ref_worker_seconds(&live_owned, &inputs.finished, consumer, observed, now),
                        )
                    })
                    .collect(),
            );
        }
        state.worker_seconds_since_reading = ref_worker_seconds(&live_owned, &inputs.finished, slug, observed, now);
    }

    for (driver, reason) in &inputs.cli_refusals {
        if let Some(state) = drivers.get_mut(driver) {
            state.holds.push(Hold {
                reason: reason.clone(),
                next_eligible_at: Some(now.saturating_add(CLI_ADMISSION_RETRY_SECS)),
            });
        }
    }
    for row in &live_owned {
        if let Some(state) = drivers.get_mut(row.driver.as_str()) {
            state.running = state.running.saturating_add(1);
        }
    }
    if let Some(state) = drivers.get_mut(DRIVER_SLUG_KIRO)
        && let Some(kiro) = &inputs.kiro_concurrency
    {
        let occ = kiro.occupancy;
        let mut cap = ConcurrencyCap {
            limit: kiro.limit,
            occupancy: occ,
            next_eligible_at: None,
            reason: None,
        };
        if cap.at_limit() {
            cap.next_eligible_at = Some(now.saturating_add(CONCURRENCY_RECHECK_SECS));
            cap.reason = Some(if kiro.last_signal.is_empty() {
                format!("Kiro concurrency cap reached ({occ}/{})", kiro.limit)
            } else {
                format!(
                    "Kiro concurrency cap reached ({occ}/{}): {}",
                    kiro.limit, kiro.last_signal
                )
            });
        }
        state.concurrency = Some(cap);
    }
    if let Some(state) = drivers.get_mut(DRIVER_SLUG_BEDROCK)
        && let Some(bedrock) = &inputs.bedrock_concurrency
    {
        let occ = bedrock.occupancy;
        let mut cap = ConcurrencyCap {
            limit: bedrock.limit,
            occupancy: occ,
            next_eligible_at: None,
            reason: None,
        };
        if cap.at_limit() {
            cap.next_eligible_at = Some(now.saturating_add(CONCURRENCY_RECHECK_SECS));
            cap.reason = Some(match bedrock.last_signal.as_deref().filter(|s| !s.is_empty()) {
                Some(sig) => format!("Bedrock concurrency cap reached ({occ}/{}): {sig}", bedrock.limit),
                None => format!("Bedrock concurrency cap reached ({occ}/{})", bedrock.limit),
            });
        }
        state.concurrency = Some(cap);
    }
    if let Some(state) = drivers.get_mut(DRIVER_SLUG_OPENROUTER) {
        let occ = state.running;
        let mut cap = ConcurrencyCap {
            limit: inputs.openrouter_max_workers,
            occupancy: occ,
            next_eligible_at: None,
            reason: None,
        };
        if cap.at_limit() {
            cap.next_eligible_at = Some(now.saturating_add(CONCURRENCY_RECHECK_SECS));
            cap.reason = Some(format!(
                "OpenRouter concurrency cap reached ({occ}/{})",
                inputs.openrouter_max_workers
            ));
        }
        state.concurrency = Some(cap);
    }

    let mut burn_intervals = Vec::new();
    for slug in &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        let Some(allowance) = AllowanceId::bindings(slug).first().copied() else {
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
                let native = ref_worker_seconds(&live_owned, &inputs.finished, slug, start_at, end_at);
                let auxiliary = if *slug == DRIVER_SLUG_AGY {
                    ref_worker_seconds(&live_owned, &inputs.finished, DRIVER_SLUG_AGY_3P, start_at, end_at)
                } else {
                    0
                };
                burn_intervals.push(BurnInterval {
                    allowance,
                    window_id: window_id.to_owned(),
                    start_epoch_s: start_at,
                    end_epoch_s: end_at,
                    start_used_bps: ref_used_bps(start.used_percent),
                    end_used_bps: ref_used_bps(end.used_percent),
                    start_credits_milli: ref_amount_milli(start.used_amount),
                    end_credits_milli: ref_amount_milli(end.used_amount),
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

    FleetSnapshot {
        drivers,
        now_epoch_s: now,
        admission: Default::default(),
        burn_intervals,
    }
}

fn bedrock_cap(limit: u32, occupancy: u32, last_signal: &str, last_signal_epoch_s: i64) -> BedrockConcurrencyLimit {
    BedrockConcurrencyLimit {
        limit,
        max_limit: limit,
        occupancy,
        adaptive_enabled: false,
        probe_active_secs: None,
        probe_admitted_requests: None,
        probe_throttled_attempts: None,
        step_up_min_active_secs: None,
        step_up_min_admitted_requests: None,
        step_up_max_throttled_bps: None,
        next_limit: None,
        progress_line: None,
        last_signal_epoch_s: Some(last_signal_epoch_s),
        last_signal: Some(last_signal.to_owned()),
    }
}

fn generate_inputs(seed: u64, base_now: i64) -> RouterFleetInputs {
    let mut rng = Rng(seed);
    let drivers = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER;
    let start = base_now - 4_000;

    let mut quota_samples = Vec::new();
    let sample_count = rng.range_usize(40) + 5;
    for _ in 0..sample_count {
        let driver = drivers[rng.range_usize(drivers.len())];
        // Intentionally mix unsorted and duplicate timestamps.
        let at = rng.range_i64(start, base_now + 50);
        let entry = if rng.chance(1, 5) {
            DriverQuotaEntry {
                driver: driver.to_owned(),
                observed_at_epoch_s: at,
                outcome: DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::Timeout,
                    reason: "timeout".to_owned(),
                },
            }
        } else if driver == DRIVER_SLUG_KIRO {
            let used = rng.range_i64(0, 120) as f64;
            let reset = if rng.chance(1, 2) { "2025-12-30" } else { "2026-02-01" };
            DriverQuotaEntry {
                driver: driver.to_owned(),
                observed_at_epoch_s: at,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![
                        DriverQuotaLimit::builder()
                            .id("plan")
                            .label("plan")
                            .applies_to_dispatch(false)
                            .used_percent(used)
                            .window(DriverQuotaWindow::Other { minutes: 0 })
                            .resets_at_text(reset)
                            .source("gen")
                            .used_amount(used)
                            .limit_amount(100.0)
                            .build(),
                    ],
                    0,
                )),
            }
        } else {
            let mut windows = Vec::new();
            let w_count = rng.range_usize(2) + 1;
            for wi in 0..w_count {
                let id = if wi == 0 { "weekly" } else { "five-hour" };
                let used = if rng.chance(1, 8) {
                    0.0
                } else {
                    rng.range_i64(0, 105) as f64
                };
                let reset = if rng.chance(1, 4) {
                    None
                } else {
                    Some(rng.range_i64(base_now - 1_000, base_now + 2_000))
                };
                windows.push(
                    DriverQuotaLimit::builder()
                        .id(id)
                        .label(id)
                        .applies_to_dispatch(wi == 0)
                        .used_percent(used)
                        .window(if wi == 0 {
                            DriverQuotaWindow::Weekly
                        } else {
                            DriverQuotaWindow::Other { minutes: 300 }
                        })
                        .maybe_resets_at_epoch_s(reset)
                        .source("gen")
                        .build(),
                );
            }
            DriverQuotaEntry {
                driver: driver.to_owned(),
                observed_at_epoch_s: at,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(windows, 0)),
            }
        };
        quota_samples.push(entry);
    }

    let mut finished = Vec::new();
    let finished_count = rng.range_usize(80) + 10;
    for _ in 0..finished_count {
        let driver = drivers[rng.range_usize(drivers.len())];
        let s = rng.range_i64(start - 500, base_now + 100);
        // Include zero-length and reversed spans as well as normal runs.
        let delta = match rng.range_usize(10) {
            0 => 0,
            1 => -rng.range_i64(1, 100),
            _ => rng.range_i64(1, 800),
        };
        finished.push(RouterFleetFinished {
            driver: driver.to_owned(),
            started_at_epoch_s: s,
            finished_at_epoch_s: s + delta,
        });
    }

    let mut live = Vec::new();
    let live_count = rng.range_usize(12) + 2;
    for i in 0..live_count {
        let driver = drivers[rng.range_usize(drivers.len())];
        // Include a run starting before the earliest quota sample and runs without started_at.
        let started_at = match rng.range_usize(6) {
            0 => None,
            1 => Some(start - 1_000),
            _ => Some(rng.range_i64(start, base_now + 100)),
        };
        live.push(RouterFleetLive {
            execution_id: format!("exec_{i}"),
            driver: driver.to_owned(),
            started_at_epoch_s: started_at,
        });
    }

    let mut cli_refusals = BTreeMap::new();
    if rng.chance(1, 2) {
        cli_refusals.insert(
            drivers[rng.range_usize(drivers.len())].to_owned(),
            "signed out".to_owned(),
        );
    }

    RouterFleetInputs::builder()
        .traffic_split(DriverTrafficSplit {
            claude: 20,
            codex: 20,
            grok: 15,
            agy: 15,
            agy_3p: 10,
            kiro: 10,
            bedrock: 5,
            openrouter: 5,
            openrouter_ergo: 0,
        })
        .bedrock_traffic_allocation(rng.chance(1, 2))
        .openrouter_traffic_allocation(rng.chance(1, 2))
        .openrouter_max_workers(rng.range_usize(4) as u32 + 1)
        .quota_samples(quota_samples)
        .funded_credit_coverage(BTreeMap::new())
        .exhaustion(BTreeMap::new())
        .credential_failures(BTreeMap::new())
        .cli_refusals(cli_refusals)
        .live(live)
        .queued(Vec::new())
        .finished(finished)
        .kiro_concurrency(KiroConcurrencyLimit {
            limit: 2,
            occupancy: 2,
            last_signal: "throttle".to_owned(),
            last_signal_epoch_s: base_now - 10,
            next_increase_epoch_s: base_now + 60,
        })
        .bedrock_concurrency(bedrock_cap(1, 1, "429", base_now - 10))
        .build()
}

#[test]
fn indexed_and_prepared_snapshots_match_reference_across_generated_histories() {
    let base_now = 1_767_139_200; // 2025-12-31T00:00:00Z
    for seed in 1..=30_u64 {
        let inputs = generate_inputs(seed, base_now);
        let prepared = PreparedFleetSnapshot::new(&inputs);

        // Full snapshot equivalence without exclusion across varying clocks.
        for delta_now in [0, 30, SAMPLE_FRESH_SECS + 1, 1_500] {
            let now = base_now + delta_now;
            let expected = ref_map_fleet_snapshot(&inputs, None, now);
            let actual_indexed = map_fleet_snapshot(inputs.clone(), now);
            assert_eq!(actual_indexed, expected, "seed={seed} delta_now={delta_now} (indexed)");

            let actual_prepared = prepared.with_snapshot("exec_missing", now, Clone::clone);
            assert_eq!(
                actual_prepared, expected,
                "seed={seed} delta_now={delta_now} (prepared, no exclusion)"
            );
        }

        // Repeated calls with different excluded live executions verify
        // dirty-interval restoration as well as live/auxiliary exclusion.
        for live in &inputs.live {
            let now = base_now + 20;
            let expected = ref_map_fleet_snapshot(&inputs, Some(&live.execution_id), now);
            let actual_prepared = prepared.with_snapshot(&live.execution_id, now, Clone::clone);
            assert_eq!(
                actual_prepared, expected,
                "seed={seed} excluding={} ({})",
                live.execution_id, live.driver
            );
        }

        // Verify returning to no exclusion restores every dirty interval cleanly.
        let expected = ref_map_fleet_snapshot(&inputs, None, base_now);
        let restored = prepared.with_snapshot("exec_missing", base_now, Clone::clone);
        assert_eq!(restored, expected, "seed={seed} restore after exclusions");
    }
}

#[test]
fn prepared_snapshot_excludes_agy_3p_and_concurrency_slots_identically() {
    let now = 1_767_139_200;
    let start = now - 600;
    let mid = now - 300;
    let inputs = RouterFleetInputs::builder()
        .traffic_split(DriverTrafficSplit {
            claude: 20,
            codex: 20,
            grok: 15,
            agy: 15,
            agy_3p: 10,
            kiro: 10,
            bedrock: 5,
            openrouter: 5,
            openrouter_ergo: 0,
        })
        .bedrock_traffic_allocation(true)
        .openrouter_traffic_allocation(true)
        .openrouter_max_workers(2)
        .quota_samples(vec![
            DriverQuotaEntry {
                driver: DRIVER_SLUG_AGY.to_owned(),
                observed_at_epoch_s: start,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![
                        DriverQuotaLimit::builder()
                            .id("gemini-weekly")
                            .label("gemini-weekly")
                            .applies_to_dispatch(true)
                            .used_percent(10.0)
                            .window(DriverQuotaWindow::Weekly)
                            .resets_at_epoch_s(now + 3_600)
                            .source("t")
                            .build(),
                    ],
                    0,
                )),
            },
            DriverQuotaEntry {
                driver: DRIVER_SLUG_AGY.to_owned(),
                observed_at_epoch_s: mid,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![
                        DriverQuotaLimit::builder()
                            .id("gemini-weekly")
                            .label("gemini-weekly")
                            .applies_to_dispatch(true)
                            .used_percent(12.0)
                            .window(DriverQuotaWindow::Weekly)
                            .resets_at_epoch_s(now + 3_600)
                            .source("t")
                            .build(),
                    ],
                    0,
                )),
            },
            DriverQuotaEntry {
                driver: DRIVER_SLUG_AGY_3P.to_owned(),
                observed_at_epoch_s: start,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![
                        DriverQuotaLimit::builder()
                            .id("3p-weekly")
                            .label("3p-weekly")
                            .applies_to_dispatch(true)
                            .used_percent(5.0)
                            .window(DriverQuotaWindow::Weekly)
                            .resets_at_epoch_s(now + 3_600)
                            .source("t")
                            .build(),
                    ],
                    0,
                )),
            },
            DriverQuotaEntry {
                driver: DRIVER_SLUG_AGY_3P.to_owned(),
                observed_at_epoch_s: mid,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![
                        DriverQuotaLimit::builder()
                            .id("3p-weekly")
                            .label("3p-weekly")
                            .applies_to_dispatch(true)
                            .used_percent(8.0)
                            .window(DriverQuotaWindow::Weekly)
                            .resets_at_epoch_s(now + 3_600)
                            .source("t")
                            .build(),
                    ],
                    0,
                )),
            },
        ])
        .funded_credit_coverage(BTreeMap::new())
        .exhaustion(BTreeMap::new())
        .credential_failures(BTreeMap::new())
        .cli_refusals(BTreeMap::new())
        .live(vec![
            RouterFleetLive {
                execution_id: "exec_agy3p".to_owned(),
                driver: DRIVER_SLUG_AGY_3P.to_owned(),
                started_at_epoch_s: Some(start + 100),
            },
            RouterFleetLive {
                execution_id: "exec_bedrock".to_owned(),
                driver: DRIVER_SLUG_BEDROCK.to_owned(),
                started_at_epoch_s: Some(start + 50),
            },
            RouterFleetLive {
                execution_id: "exec_kiro".to_owned(),
                driver: DRIVER_SLUG_KIRO.to_owned(),
                started_at_epoch_s: Some(start + 50),
            },
            RouterFleetLive {
                execution_id: "exec_openrouter".to_owned(),
                driver: DRIVER_SLUG_OPENROUTER.to_owned(),
                started_at_epoch_s: Some(start + 50),
            },
        ])
        .queued(Vec::new())
        .finished(Vec::new())
        .kiro_concurrency(KiroConcurrencyLimit {
            limit: 1,
            occupancy: 1,
            last_signal: "rate".to_owned(),
            last_signal_epoch_s: now - 10,
            next_increase_epoch_s: now + 60,
        })
        .bedrock_concurrency(bedrock_cap(1, 1, "429", now - 10))
        .build();
    let prepared = PreparedFleetSnapshot::new(&inputs);

    // Excluding agy-3p removes it from BOTH Gemini auxiliary and ThirdParty native.
    let without_3p = prepared.with_snapshot("exec_agy3p", now, Clone::clone);
    let gemini = without_3p
        .burn_intervals
        .iter()
        .find(|i| i.allowance == AllowanceId::Gemini)
        .unwrap();
    let third = without_3p
        .burn_intervals
        .iter()
        .find(|i| i.allowance == AllowanceId::ThirdParty)
        .unwrap();
    assert_eq!(gemini.auxiliary_worker_seconds, 0);
    assert_eq!(third.native_worker_seconds, 0);

    // Next call without exclusion restores both intervals.
    let full = prepared.with_snapshot("none", now, Clone::clone);
    let gemini_full = full
        .burn_intervals
        .iter()
        .find(|i| i.allowance == AllowanceId::Gemini)
        .unwrap();
    let third_full = full
        .burn_intervals
        .iter()
        .find(|i| i.allowance == AllowanceId::ThirdParty)
        .unwrap();
    assert_eq!(gemini_full.auxiliary_worker_seconds, 200);
    assert_eq!(third_full.native_worker_seconds, 200);

    // Excluding openrouter reduces its running/occupancy count.
    let without_or = prepared.with_snapshot("exec_openrouter", now, Clone::clone);
    assert_eq!(without_or.drivers[DRIVER_SLUG_OPENROUTER].running, 0);
    assert_eq!(
        without_or.drivers[DRIVER_SLUG_OPENROUTER]
            .concurrency
            .as_ref()
            .unwrap()
            .occupancy,
        0
    );
}
