//! Performance budget and equivalence tests for fleet snapshot mapping and
//! prepared shadow routing.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use boss_engine_router_fleet::PolicyShadowRouter;
use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_KIRO, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaLimit,
    DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow, DriverTrafficSplit, ExecutionKind, TaskKind,
};
use boss_work_db::{
    DispatchClaimOutcome, RouterFleetFinished, RouterFleetInputs, RouterFleetLive, ShadowRouteRequest, ShadowRouter,
    WorkDb,
};

fn realistic_inputs(now: i64, finished_runs: usize, sample_days: i64, sample_interval_s: i64) -> RouterFleetInputs {
    let span_s = sample_days * 86_400;
    let start = now - span_s;
    let weekly_period_s = 7 * 86_400_i64;
    let short_period_s = 5 * 3_600_i64;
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
            } else if slug == DRIVER_SLUG_KIRO {
                let period_offset = (t - start).rem_euclid(span_s.max(1));
                let used = ((period_offset as f64 / span_s.max(1) as f64) * 85.0).clamp(0.0, 100.0);
                DriverQuotaEntry {
                    driver: slug.to_owned(),
                    observed_at_epoch_s: t,
                    outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                        vec![
                            DriverQuotaLimit::builder()
                                .id("plan")
                                .label("plan")
                                .applies_to_dispatch(false)
                                .used_percent(used)
                                .window(DriverQuotaWindow::Other { minutes: 0 })
                                .resets_at_text("2026-01-01")
                                .used_amount(used * 5.0)
                                .limit_amount(500.0)
                                .source("bench")
                                .build(),
                        ],
                        0,
                    )),
                }
            } else {
                // Realistic weekly and 5-hour cycles with monotonic usage
                // within each period so burn estimation sees valid intervals.
                let phase = di as i64 * 3_600;
                let w_pos = (t + phase).rem_euclid(weekly_period_s);
                let w_reset = t + (weekly_period_s - w_pos);
                let w_pct = ((w_pos as f64 / weekly_period_s as f64) * 92.0).clamp(0.0, 100.0);

                let s_pos = (t + phase).rem_euclid(short_period_s);
                let s_reset = t + (short_period_s - s_pos);
                let s_pct = ((s_pos as f64 / short_period_s as f64) * 88.0).clamp(0.0, 100.0);

                DriverQuotaEntry {
                    driver: slug.to_owned(),
                    observed_at_epoch_s: t,
                    outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                        vec![
                            DriverQuotaLimit::builder()
                                .id("weekly")
                                .label("weekly")
                                .applies_to_dispatch(true)
                                .used_percent(w_pct)
                                .window(DriverQuotaWindow::Weekly)
                                .resets_at_epoch_s(w_reset)
                                .source("bench")
                                .build(),
                            DriverQuotaLimit::builder()
                                .id("five-hour")
                                .label("five-hour")
                                .applies_to_dispatch(true)
                                .used_percent(s_pct)
                                .window(DriverQuotaWindow::Other { minutes: 300 })
                                .resets_at_epoch_s(s_reset)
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

fn populate_db(db: &WorkDb, inputs: &RouterFleetInputs) {
    use std::fmt::Write as _;

    db.set_driver_traffic_split(inputs.traffic_split).unwrap();
    let mut sql = String::with_capacity(8 * 1024 * 1024);
    sql.push_str("BEGIN;\n");
    let _ = writeln!(
        sql,
        "INSERT OR REPLACE INTO metadata (key, value) VALUES ('bedrock_traffic_allocation', '{}');\n\
         INSERT OR REPLACE INTO metadata (key, value) VALUES ('openrouter_traffic_allocation', '{}');\n\
         INSERT OR REPLACE INTO metadata (key, value) VALUES ('openrouter_max_workers', '{}');",
        inputs.bedrock_traffic_allocation, inputs.openrouter_traffic_allocation, inputs.openrouter_max_workers,
    );
    for (idx, entry) in inputs.quota_samples.iter().enumerate() {
        let sample_id = (idx + 1) as i64;
        match &entry.outcome {
            DriverQuotaOutcome::Unavailable { kind, reason } => {
                let kind_str = format!("{kind:?}").to_lowercase();
                let _ = writeln!(
                    sql,
                    "INSERT INTO driver_quota_snapshots (id, driver, observed_at_epoch_s, state, failure_kind, failure_reason) \
                     VALUES ({sample_id}, '{}', {}, 'unavailable', '{kind_str}', '{}');",
                    entry.driver,
                    entry.observed_at_epoch_s,
                    reason.replace('\'', "''"),
                );
            }
            DriverQuotaOutcome::Reading(reading) => {
                let resets_epoch = reading
                    .resets_at_epoch_s
                    .map_or_else(|| "NULL".to_owned(), |v| v.to_string());
                let resets_text = reading
                    .resets_at_text
                    .as_deref()
                    .map_or_else(|| "NULL".to_owned(), |v| format!("'{}'", v.replace('\'', "''")));
                let _ = writeln!(
                    sql,
                    "INSERT INTO driver_quota_snapshots \
                     (id, driver, observed_at_epoch_s, state, used_percent, window_kind, window_minutes, resets_at_epoch_s, resets_at_text, source) \
                     VALUES ({sample_id}, '{}', {}, 'reading', {}, 'other', 300, {resets_epoch}, {resets_text}, '{}');",
                    entry.driver,
                    entry.observed_at_epoch_s,
                    reading.used_percent,
                    reading.source.replace('\'', "''"),
                );
                for (ordinal, limit) in reading.windows.iter().enumerate() {
                    let (wk, wm) = match limit.window {
                        DriverQuotaWindow::Weekly => ("weekly", 10_080_i64),
                        DriverQuotaWindow::Other { minutes } => ("other", i64::from(minutes)),
                    };
                    let l_reset_epoch = limit
                        .resets_at_epoch_s
                        .map_or_else(|| "NULL".to_owned(), |v| v.to_string());
                    let l_reset_text = limit
                        .resets_at_text
                        .as_deref()
                        .map_or_else(|| "NULL".to_owned(), |v| format!("'{}'", v.replace('\'', "''")));
                    let used_amt = limit.used_amount.map_or_else(|| "NULL".to_owned(), |v| format!("{v}"));
                    let limit_amt = limit.limit_amount.map_or_else(|| "NULL".to_owned(), |v| format!("{v}"));
                    let _ = writeln!(
                        sql,
                        "INSERT INTO driver_quota_snapshot_windows \
                         (sample_id, ordinal, limit_id, label, applies_to_dispatch, used_percent, window_kind, window_minutes, \
                          resets_at_epoch_s, resets_at_text, source, is_summary, covers_all_models, used_amount, limit_amount) \
                         VALUES ({sample_id}, {ordinal}, '{}', '{}', {}, {}, '{wk}', {wm}, {l_reset_epoch}, {l_reset_text}, '{}', 0, 0, {used_amt}, {limit_amt});",
                        limit.id.replace('\'', "''"),
                        limit.label.replace('\'', "''"),
                        i64::from(limit.applies_to_dispatch),
                        limit.used_percent,
                        limit.source.replace('\'', "''"),
                    );
                }
            }
        }
    }
    for (idx, run) in inputs.finished.iter().enumerate() {
        let _ = writeln!(
            sql,
            "INSERT INTO work_executions (id, work_item_id, kind, status, driver, repo_remote_url, created_at, started_at, finished_at) \
             VALUES ('exec_fin_{idx}', 'task_bench', 'task_implementation', 'succeeded', '{}', 'git@github.com:acme/w.git', \
                     '{}', '{}', '{}');",
            run.driver, run.started_at_epoch_s, run.started_at_epoch_s, run.finished_at_epoch_s,
        );
    }
    for run in &inputs.live {
        let started_sql = run
            .started_at_epoch_s
            .map_or_else(|| "NULL".to_owned(), |ts| format!("'{ts}'"));
        let _ = writeln!(
            sql,
            "INSERT INTO work_executions (id, work_item_id, kind, status, driver, repo_remote_url, created_at, started_at) \
             VALUES ('{}', 'task_bench', 'task_implementation', 'running', '{}', 'git@github.com:acme/w.git', \
                     {started_sql}, {started_sql});",
            run.execution_id, run.driver,
        );
    }
    sql.push_str("COMMIT;\n");
    db.connect().unwrap().execute_batch(&sql).unwrap();
}

#[test]
fn realistic_history_shadow_decision_stays_under_budget() {
    let now = 1_767_139_200; // 2025-12-31T00:00:00Z
    // 30 days of 15-minute quota samples across all 8 drivers (~23k entries, ~46k windows)
    // and 30,000 finished runs + 16 live runs, with realistic weekly and 5-hour reset cycles.
    let inputs = realistic_inputs(now, 30_000, 30, 900);
    eprintln!(
        "bench inputs: {} quota_samples, {} finished runs, {} live runs",
        inputs.quota_samples.len(),
        inputs.finished.len(),
        inputs.live.len(),
    );

    // Populate an in-memory WorkDb with the realistic history and verify the
    // fixture produces many valid within-period burn intervals.
    let db = WorkDb::open_in_memory().unwrap();
    populate_db(&db, &inputs);
    let snapshot = boss_engine_router_fleet::load_fleet_snapshot(&db, now).unwrap();
    let valid_burn_intervals = snapshot
        .burn_intervals
        .iter()
        .filter(|i| !i.crossed_reset && !i.crossed_billing_period && i.end_used_bps >= i.start_used_bps)
        .count();
    let total_burn_intervals = snapshot.burn_intervals.len();
    eprintln!("burn intervals: {valid_burn_intervals} valid / {total_burn_intervals} total");
    assert!(
        valid_burn_intervals > 1_000,
        "expected realistic cycles to produce many valid burn intervals, got {valid_burn_intervals}"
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

    // Measure a cold decision end-to-end: loading fleet inputs from the
    // populated WorkDb, preparing the fleet, and routing one execution.
    let t_cold_load = Instant::now();
    let cold_inputs = db.load_router_fleet_inputs(now).unwrap();
    let cold_load_ms = t_cold_load.elapsed().as_secs_f64() * 1_000.0;
    let t_cold_prepare = Instant::now();
    let cold_prepared = router
        .prepare_fleet(&cold_inputs)
        .expect("PolicyShadowRouter prepares cold fleet");
    let cold_prepare_ms = t_cold_prepare.elapsed().as_secs_f64() * 1_000.0;
    let t_cold_route = Instant::now();
    let cold_route = cold_prepared.route(&req, now).unwrap();
    let cold_route_ms = t_cold_route.elapsed().as_secs_f64() * 1_000.0;
    let cold_total_ms = cold_load_ms + cold_prepare_ms + cold_route_ms;
    let cold_compute_ms = cold_prepare_ms + cold_route_ms;
    let mut cold_excluding = cold_inputs.clone();
    cold_excluding.live.retain(|row| row.execution_id != req.execution_id);
    let cold_direct_route = router.route(&cold_excluding, &req, now).unwrap();
    eprintln!(
        "indexed single route(): {single_ms:.2} ms | prepare_fleet(): {prepare_ms:.2} ms | avg prepared.route() ({iterations} calls): {avg_decision_ms:.2} ms"
    );
    eprintln!(
        "cold DB decision: load={cold_load_ms:.2} ms + prepare={cold_prepare_ms:.2} ms + route={cold_route_ms:.2} ms = total {cold_total_ms:.2} ms (compute={cold_compute_ms:.2} ms; loaded {} quota_samples, {} finished runs, {} live runs)",
        cold_inputs.quota_samples.len(),
        cold_inputs.finished.len(),
        cold_inputs.live.len(),
    );
    assert_eq!(
        cold_inputs.quota_samples.len(),
        inputs.quota_samples.len(),
        "cold DB load must return all quota samples"
    );
    assert_eq!(
        cold_inputs.finished.len(),
        inputs.finished.len(),
        "cold DB load must return all finished runs"
    );
    assert_eq!(
        cold_inputs.live.len(),
        inputs.live.len(),
        "cold DB load must return all live runs"
    );
    assert_eq!(cold_route.chosen_driver, cold_direct_route.chosen_driver);
    assert_eq!(cold_route.wait_reason, cold_direct_route.wait_reason);

    // Fastbuild/CI bound: loose enough not to flake under debug assertions,
    // while still failing if a decision starts doing work proportional to the
    // retained quota history again. Opt builds keep the strict 20 ms budget.
    assert!(
        avg_decision_ms < 200.0,
        "average prepared shadow decision took {avg_decision_ms:.2} ms, exceeding the 200 ms fastbuild budget"
    );

    #[cfg(not(debug_assertions))]
    {
        assert!(
            avg_decision_ms < 20.0,
            "average prepared shadow decision took {avg_decision_ms:.2} ms, exceeding 20 ms budget"
        );
        assert!(
            cold_compute_ms < 20.0,
            "cold shadow prepare+route took {cold_compute_ms:.2} ms (prepare={cold_prepare_ms:.2}, route={cold_route_ms:.2}), exceeding 20 ms budget"
        );
    }

    measure_unchanged_claim_retry_budget(&db);
}

fn seed_claimable_execution(db: &WorkDb) {
    db.connect()
        .unwrap()
        .execute_batch(
            "INSERT OR IGNORE INTO hosts (id, ssh_target, pool_size, enabled, created_at)
             VALUES ('local', NULL, 1, 1, '1');
             INSERT OR REPLACE INTO host_capabilities (host_id, capability, source) VALUES
               ('local', 'driver=claude', 'auto'),
               ('local', 'driver=codex', 'auto'),
               ('local', 'driver=grok', 'auto'),
               ('local', 'driver=agy', 'auto'),
               ('local', 'driver=agy-3p', 'auto'),
               ('local', 'driver=kiro', 'auto'),
               ('local', 'driver=bedrock', 'auto'),
               ('local', 'driver=openrouter', 'auto');
             INSERT INTO products (id, name, slug, description, status, created_at, updated_at)
             VALUES ('prod_claim', 'claim', 'claim', '', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
             VALUES ('task_claim', 'prod_claim', 'chore', 'claim', 'todo', '1', '1');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
             VALUES ('exec_claim', 'task_claim', 'chore_implementation', 'ready', 'git@github.com:acme/w.git', '1');",
        )
        .unwrap();
}

fn measure_unchanged_claim_retry_budget(db: &WorkDb) {
    seed_claimable_execution(db);
    db.install_shadow_router(Arc::new(PolicyShadowRouter::default()))
        .unwrap();

    let cycle = || {
        assert_eq!(
            db.claim_execution_for_dispatch("exec_claim").unwrap(),
            DispatchClaimOutcome::Won
        );
        let _ = db.refresh_execution_driver_decision("exec_claim");
        assert!(db.release_dispatch_claim("exec_claim").unwrap());
    };
    cycle();
    db.flush_route_shadow();

    let iterations = 10_u32;
    let t_retries = Instant::now();
    for _ in 0..iterations {
        cycle();
    }
    let avg_retry_ms = t_retries.elapsed().as_secs_f64() * 1_000.0 / f64::from(iterations);
    eprintln!("unchanged claim/refresh/release ({iterations} retries): {avg_retry_ms:.2} ms/retry");

    assert!(
        avg_retry_ms < 200.0,
        "unchanged claim/refresh/release took {avg_retry_ms:.2} ms per retry, exceeding 200 ms fastbuild signature budget"
    );
    #[cfg(not(debug_assertions))]
    {
        assert!(
            avg_retry_ms < 20.0,
            "unchanged claim/refresh/release took {avg_retry_ms:.2} ms per retry, exceeding 20 ms signature budget"
        );
    }
}
