//! Performance budget and equivalence tests for fleet snapshot mapping and
//! prepared shadow routing.

use std::collections::BTreeMap;
use std::time::Instant;

use boss_engine_router_fleet::PolicyShadowRouter;
use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaLimit,
    DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow, DriverTrafficSplit, ExecutionKind, TaskKind,
};
use boss_work_db::{RouterFleetFinished, RouterFleetInputs, RouterFleetLive, ShadowRouteRequest, ShadowRouter};

fn realistic_inputs(now: i64, finished_runs: usize, sample_days: i64, sample_interval_s: i64) -> RouterFleetInputs {
    let span_s = sample_days * 86_400;
    let start = now - span_s;
    let mut quota_samples = Vec::new();
    let drivers = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER;
    let mut t = start;
    while t <= now {
        for (di, &slug) in drivers.iter().enumerate() {
            let entry = if (t / sample_interval_s + di as i64) % 53 == 0 {
                DriverQuotaEntry {
                    driver: slug.to_owned(),
                    observed_at_epoch_s: t,
                    outcome: DriverQuotaOutcome::Unavailable {
                        kind: DriverQuotaFailureKind::Timeout,
                        reason: "timeout".to_owned(),
                    },
                }
            } else {
                let pct = (((t - start) / 300 + di as i64 * 17) % 100) as f64;
                let reset = t + 3_600;
                DriverQuotaEntry {
                    driver: slug.to_owned(),
                    observed_at_epoch_s: t,
                    outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                        vec![
                            DriverQuotaLimit::builder()
                                .id("weekly")
                                .label("weekly")
                                .applies_to_dispatch(true)
                                .used_percent(pct)
                                .window(DriverQuotaWindow::Weekly)
                                .resets_at_epoch_s(reset)
                                .source("bench")
                                .build(),
                            DriverQuotaLimit::builder()
                                .id("five-hour")
                                .label("five-hour")
                                .applies_to_dispatch(true)
                                .used_percent((pct * 1.3) % 100.0)
                                .window(DriverQuotaWindow::Other { minutes: 300 })
                                .resets_at_epoch_s(reset)
                                .source("bench")
                                .build(),
                        ],
                        0,
                    )),
                }
            };
            quota_samples.push(entry);
        }
        t += sample_interval_s;
    }

    let mut finished = Vec::with_capacity(finished_runs);
    let mut seed: u64 = 0x5EED_CAFE_BABE_1234;
    let mut next_u64 = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        seed
    };
    for _ in 0..finished_runs {
        let driver = drivers[(next_u64() as usize) % drivers.len()];
        let duration = 60 + (next_u64() % 2_400) as i64;
        let finished_at = start + duration + (next_u64() as i64).rem_euclid(span_s - duration);
        finished.push(RouterFleetFinished {
            driver: driver.to_owned(),
            started_at_epoch_s: finished_at - duration,
            finished_at_epoch_s: finished_at,
        });
    }

    let mut live = Vec::new();
    for i in 0..14 {
        let driver = drivers[i % drivers.len()];
        live.push(RouterFleetLive {
            execution_id: format!("exec_live_{i}"),
            driver: driver.to_owned(),
            started_at_epoch_s: Some(now - ((i as i64 + 1) * 180)),
        });
    }
    // Include an agy-3p live run overlapping recent Gemini intervals.
    live.push(RouterFleetLive {
        execution_id: "exec_live_agy3p".to_owned(),
        driver: DRIVER_SLUG_AGY_3P.to_owned(),
        started_at_epoch_s: Some(now - 900),
    });
    live.push(RouterFleetLive {
        execution_id: "exec_live_agy".to_owned(),
        driver: DRIVER_SLUG_AGY.to_owned(),
        started_at_epoch_s: Some(now - 600),
    });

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
        .bedrock_traffic_allocation(true)
        .openrouter_traffic_allocation(true)
        .openrouter_max_workers(4)
        .quota_samples(quota_samples)
        .funded_credit_coverage(BTreeMap::new())
        .exhaustion(BTreeMap::new())
        .credential_failures(BTreeMap::new())
        .cli_refusals(BTreeMap::new())
        .live(live)
        .queued(Vec::new())
        .finished(finished)
        .build()
}

fn sample_request(execution_id: &str) -> ShadowRouteRequest {
    ShadowRouteRequest::builder()
        .execution_id(execution_id)
        .work_item_id("task_bench")
        .execution_kind(ExecutionKind::TaskImplementation)
        .task_kind(TaskKind::Task)
        .family("task_bench")
        .build()
}

#[test]
fn realistic_history_shadow_decision_stays_under_budget() {
    let now = 1_767_139_200; // 2026-12-31T00:00:00Z
    // 30 days of 15-minute quota samples across all 8 drivers (~23k entries, ~46k windows)
    // and 30,000 finished runs + 16 live runs.
    let inputs = realistic_inputs(now, 30_000, 30, 900);
    eprintln!(
        "bench inputs: {} quota_samples, {} finished runs, {} live runs",
        inputs.quota_samples.len(),
        inputs.finished.len(),
        inputs.live.len(),
    );

    let router = PolicyShadowRouter::default();
    let req = sample_request("exec_live_0");
    let t_single = Instant::now();
    let single_route = router.route(&inputs, &req, now).unwrap();
    let single_ms = t_single.elapsed().as_secs_f64() * 1_000.0;

    let t_prepare = Instant::now();
    let prepared = router
        .prepare_fleet(&inputs)
        .expect("PolicyShadowRouter prepares fleet");
    let prepare_ms = t_prepare.elapsed().as_secs_f64() * 1_000.0;

    let iterations = 20_u32;
    let t_decisions = Instant::now();
    let mut last_route = None;
    for i in 0..iterations {
        let exec_id = format!("exec_live_{}", i % 14);
        let r = sample_request(&exec_id);
        last_route = Some(prepared.route(&r, now + i64::from(i / 5)).unwrap());
    }
    let avg_decision_ms = t_decisions.elapsed().as_secs_f64() * 1_000.0 / f64::from(iterations);
    let first_prepared = prepared.route(&req, now).unwrap();
    assert_eq!(first_prepared.chosen_driver, single_route.chosen_driver);
    assert_eq!(first_prepared.wait_reason, single_route.wait_reason);
    assert!(last_route.is_some());

    eprintln!(
        "indexed single route(): {single_ms:.2} ms | prepare_fleet(): {prepare_ms:.2} ms | avg prepared.route() ({iterations} calls): {avg_decision_ms:.2} ms"
    );
    assert!(
        avg_decision_ms < 20.0,
        "average prepared shadow decision took {avg_decision_ms:.2} ms, exceeding 20 ms budget"
    );
}
