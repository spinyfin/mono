//! Shared realistic-history fixture builders for `perf_test` and
//! `perf_opt_test`.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_KIRO, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaLimit,
    DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow, DriverTrafficSplit, ExecutionKind, TaskKind,
};
use boss_work_db::{RouterFleetFinished, RouterFleetInputs, RouterFleetLive, ShadowRouteRequest, WorkDb};

/// Oldest fixture rows sit this far inside the 30-day retention window so a
/// later wall-clock load still returns every seeded row.
const RETENTION_WINDOW_SLACK_SECS: i64 = 3_600;

pub fn current_epoch_secs() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_secs(),
    )
    .expect("current epoch seconds fit in i64")
}

pub fn realistic_inputs(now: i64, finished_runs: usize, sample_days: i64, sample_interval_s: i64) -> RouterFleetInputs {
    let span_s = sample_days * 86_400;
    let start = now.saturating_sub(span_s).saturating_add(RETENTION_WINDOW_SLACK_SECS);
    let window_s = now.saturating_sub(start).max(1);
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
                                .resets_at_text("2099-01-01")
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
        let duration = (60 + (next_u64() % 2_400) as i64).min(window_s.saturating_sub(1).max(1));
        let finished_at = start + duration + (next_u64() as i64).rem_euclid((window_s - duration).max(1));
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

pub fn sample_request(execution_id: &str) -> ShadowRouteRequest {
    ShadowRouteRequest::builder()
        .execution_id(execution_id)
        .work_item_id("task_bench")
        .execution_kind(ExecutionKind::TaskImplementation)
        .task_kind(TaskKind::Task)
        .family("task_bench")
        .build()
}

pub fn populate_db(db: &WorkDb, inputs: &RouterFleetInputs) {
    use std::fmt::Write as _;

    db.set_driver_traffic_split(inputs.traffic_split).unwrap();
    let mut sql = String::with_capacity(inputs.quota_samples.len() * 512 + inputs.finished.len() * 192 + 4096);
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

pub fn seed_claimable_execution(db: &WorkDb) {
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
