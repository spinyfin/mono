//! Equivalence tests comparing indexed and prepared worker-seconds against a
//! naive overlap scan, and prepared exclusion against the production mapper.

use std::collections::BTreeMap;

use boss_engine_router::{AllowanceId, FleetSnapshot};
use boss_protocol::{
    BedrockConcurrencyLimit, DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_KIRO,
    DRIVER_SLUG_OPENROUTER, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaLimit, DriverQuotaOutcome,
    DriverQuotaReading, DriverQuotaWindow, DriverTrafficSplit, KiroConcurrencyLimit,
};
use boss_work_db::{RouterFleetFinished, RouterFleetInputs, RouterFleetLive};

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

fn native_driver(allowance: AllowanceId) -> Option<&'static str> {
    DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
        .iter()
        .copied()
        .find(|slug| crate::snapshot::allowance_for(slug) == Some(allowance))
}

fn assert_worker_seconds_match_naive(snapshot: &FleetSnapshot, inputs: &RouterFleetInputs, now: i64, label: &str) {
    for interval in &snapshot.burn_intervals {
        let native = native_driver(interval.allowance).unwrap_or_else(|| panic!("{label}: native driver"));
        assert_eq!(
            interval.native_worker_seconds,
            ref_worker_seconds(
                &inputs.live,
                &inputs.finished,
                native,
                interval.start_epoch_s,
                interval.end_epoch_s
            ),
            "{label} native {native} {}..{}",
            interval.start_epoch_s,
            interval.end_epoch_s
        );
        let expected_aux = if interval.allowance == AllowanceId::Gemini {
            ref_worker_seconds(
                &inputs.live,
                &inputs.finished,
                DRIVER_SLUG_AGY_3P,
                interval.start_epoch_s,
                interval.end_epoch_s,
            )
        } else {
            0
        };
        assert_eq!(
            interval.auxiliary_worker_seconds, expected_aux,
            "{label} aux {}..{}",
            interval.start_epoch_s, interval.end_epoch_s
        );
    }
    for (slug, state) in &snapshot.drivers {
        let Some(window) = state.windows.first() else {
            continue;
        };
        assert_eq!(
            state.worker_seconds_since_reading,
            ref_worker_seconds(&inputs.live, &inputs.finished, slug, window.observed_at_epoch_s, now),
            "{label} worker_seconds_since_reading {slug}"
        );
        for window in &state.windows {
            let Some(by_consumer) = &window.worker_seconds_by_consumer else {
                continue;
            };
            for (consumer, secs) in by_consumer {
                assert_eq!(
                    *secs,
                    ref_worker_seconds(
                        &inputs.live,
                        &inputs.finished,
                        consumer,
                        window.observed_at_epoch_s,
                        now
                    ),
                    "{label} window consumer {consumer}"
                );
            }
        }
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

    let mut concurrency_slots = BTreeMap::new();
    let mut kiro_slots = 0_u32;
    let mut bedrock_slots = 0_u32;
    for row in &live {
        match row.driver.as_str() {
            DRIVER_SLUG_KIRO => {
                concurrency_slots.insert(row.execution_id.clone(), DRIVER_SLUG_KIRO.to_owned());
                kiro_slots = kiro_slots.saturating_add(1);
            }
            DRIVER_SLUG_BEDROCK => {
                concurrency_slots.insert(row.execution_id.clone(), DRIVER_SLUG_BEDROCK.to_owned());
                bedrock_slots = bedrock_slots.saturating_add(1);
            }
            _ => {}
        }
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
            occupancy: kiro_slots.max(2),
            last_signal: "throttle".to_owned(),
            last_signal_epoch_s: base_now - 10,
            next_increase_epoch_s: base_now + 60,
        })
        .bedrock_concurrency(bedrock_cap(1, bedrock_slots.max(1), "429", base_now - 10))
        .concurrency_slots(concurrency_slots)
        .build()
}

#[test]
fn indexed_and_prepared_snapshots_match_reference_across_generated_histories() {
    let base_now = 1_767_139_200; // 2025-12-31T00:00:00Z
    for seed in 1..=30_u64 {
        let inputs = generate_inputs(seed, base_now);
        let prepared = PreparedFleetSnapshot::new(&inputs);

        for delta_now in [0, 30, SAMPLE_FRESH_SECS + 1, 1_500] {
            let now = base_now + delta_now;
            let actual_indexed = map_fleet_snapshot(inputs.clone(), now);
            assert_worker_seconds_match_naive(
                &actual_indexed,
                &inputs,
                now,
                &format!("seed={seed} delta_now={delta_now} indexed"),
            );
            let actual_prepared = prepared.with_snapshot("exec_missing", now, Clone::clone);
            assert_eq!(
                actual_prepared, actual_indexed,
                "seed={seed} delta_now={delta_now} (prepared vs indexed)"
            );
            assert_worker_seconds_match_naive(
                &actual_prepared,
                &inputs,
                now,
                &format!("seed={seed} delta_now={delta_now} prepared"),
            );
        }

        for live in &inputs.live {
            let now = base_now + 20;
            let expected = map_fleet_snapshot(inputs.excluding_execution(&live.execution_id), now);
            let actual_prepared = prepared.with_snapshot(&live.execution_id, now, Clone::clone);
            assert_eq!(
                actual_prepared, expected,
                "seed={seed} excluding={} ({})",
                live.execution_id, live.driver
            );
        }

        let expected = map_fleet_snapshot(inputs.clone(), base_now);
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
        .concurrency_slots(BTreeMap::from([
            ("exec_kiro".to_owned(), DRIVER_SLUG_KIRO.to_owned()),
            ("exec_bedrock".to_owned(), DRIVER_SLUG_BEDROCK.to_owned()),
        ]))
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

    let kiro_full = full.drivers[DRIVER_SLUG_KIRO].concurrency.as_ref().unwrap();
    assert_eq!(kiro_full.occupancy, 1);
    assert!(kiro_full.at_limit());
    assert!(kiro_full.reason.is_some());
    let without_kiro = prepared.with_snapshot("exec_kiro", now, Clone::clone);
    let kiro_excl = without_kiro.drivers[DRIVER_SLUG_KIRO].concurrency.as_ref().unwrap();
    assert_eq!(kiro_excl.occupancy, 0);
    assert!(!kiro_excl.at_limit());
    assert!(kiro_excl.reason.is_none());
    let kiro_restored = prepared.with_snapshot("none", now, Clone::clone);
    let kiro_back = kiro_restored.drivers[DRIVER_SLUG_KIRO].concurrency.as_ref().unwrap();
    assert_eq!(kiro_back.occupancy, 1);
    assert!(kiro_back.at_limit());
    assert!(kiro_back.reason.is_some());

    let bedrock_full = kiro_restored.drivers[DRIVER_SLUG_BEDROCK].concurrency.as_ref().unwrap();
    assert_eq!(bedrock_full.occupancy, 1);
    assert!(bedrock_full.at_limit());
    assert!(bedrock_full.reason.is_some());
    let without_bedrock = prepared.with_snapshot("exec_bedrock", now, Clone::clone);
    let bedrock_excl = without_bedrock.drivers[DRIVER_SLUG_BEDROCK]
        .concurrency
        .as_ref()
        .unwrap();
    assert_eq!(bedrock_excl.occupancy, 0);
    assert!(!bedrock_excl.at_limit());
    assert!(bedrock_excl.reason.is_none());
    let bedrock_restored = prepared.with_snapshot("none", now, Clone::clone);
    let bedrock_back = bedrock_restored.drivers[DRIVER_SLUG_BEDROCK]
        .concurrency
        .as_ref()
        .unwrap();
    assert_eq!(bedrock_back.occupancy, 1);
    assert!(bedrock_back.at_limit());
    assert!(bedrock_back.reason.is_some());
}
