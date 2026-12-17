//! Work-database persistence, run-history rate measurement, and admission for
//! per-driver short-window quota pacing.

use std::collections::{BTreeMap, HashMap};

use boss_engine_driver_pacing::{
    IntervalWorkSample, PacingAdmission, RunHistoryIntensity, StoredShortWindow, WindowRuntimeObservation,
    build_driver_pacing_status, check_pacing_admission, evaluate_short_window, model_matches_group,
    projection_anchor_epoch_s, short_window_minutes, update_stored_short_window,
};
use boss_protocol::{
    DRIVER_QUOTA_ORDER, DriverModelGroupPacing, DriverPacingOverride, DriverPacingStatus, DriverQuotaLimit,
    DriverTrafficSplit,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::*;

const METADATA_KEY_DRIVER_PACING_WINDOWS: &str = "driver_pacing_windows";
const METADATA_KEY_DRIVER_PACING_HISTORY: &str = "driver_pacing_history";
const METADATA_KEY_DRIVER_PACING_OVERRIDES: &str = "driver_pacing_overrides";

/// Runtime kill switch for short-window concurrency pacing. Default on; stored
/// as work-db metadata so claim, launch, and availability see the same value.
pub const DRIVER_SHORT_WINDOW_PACING_FLAG: &str = "driver_short_window_pacing";

/// Look-back horizon (`7` days) and execution cap (`250`) for bounded run-history
/// token and request intensity queries via `work_executions_finished_at_idx`.
const RUN_HISTORY_LOOKBACK_SECS: i64 = 7 * 24 * 3600;
const RUN_HISTORY_MAX_EXECUTIONS: i64 = 250;

/// Slot-bound concurrency wait: every candidate driver for an execution is at
/// its non-zero concurrency cap (`active >= cap >= 1`), so the execution stays
/// `ready` (without a future `dispatch_not_before` deadline) to claim the first
/// slot freed when a running worker finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverPacingSlotWait {
    pub drivers: Vec<String>,
    pub reason: String,
    pub split: Option<DriverTrafficSplit>,
}

impl std::fmt::Display for DriverPacingSlotWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Waiting for {} concurrency cap ({})",
            self.drivers.join(", "),
            self.reason
        )
    }
}

impl std::error::Error for DriverPacingSlotWait {}

pub(crate) fn short_window_pacing_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [DRIVER_SHORT_WINDOW_PACING_FLAG],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

fn expected_pacing_drivers() -> String {
    DRIVER_QUOTA_ORDER.join(", ")
}

pub(crate) fn load_stored_windows(conn: &Connection) -> Result<BTreeMap<String, Vec<StoredShortWindow>>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [METADATA_KEY_DRIVER_PACING_WINDOWS],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|s| serde_json::from_str(&s).map_err(Into::into))
        .unwrap_or_else(|| Ok(BTreeMap::new()))
}

fn store_windows(conn: &Connection, windows: &BTreeMap<String, Vec<StoredShortWindow>>) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![METADATA_KEY_DRIVER_PACING_WINDOWS, serde_json::to_string(windows)?],
    )?;
    Ok(())
}

pub(crate) fn load_pacing_overrides(conn: &Connection) -> Result<BTreeMap<String, DriverPacingOverride>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [METADATA_KEY_DRIVER_PACING_OVERRIDES],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|s| serde_json::from_str(&s).map_err(Into::into))
        .unwrap_or_else(|| Ok(BTreeMap::new()))
}

fn store_pacing_overrides(conn: &Connection, overrides: &BTreeMap<String, DriverPacingOverride>) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![METADATA_KEY_DRIVER_PACING_OVERRIDES, serde_json::to_string(overrides)?],
    )?;
    Ok(())
}

fn load_cached_history(conn: &Connection) -> Result<Option<BTreeMap<String, RunHistoryIntensity>>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [METADATA_KEY_DRIVER_PACING_HISTORY],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|s| serde_json::from_str(&s).map_err(Into::into)).transpose()
}

fn store_cached_history(conn: &Connection, history: &BTreeMap<String, RunHistoryIntensity>) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![METADATA_KEY_DRIVER_PACING_HISTORY, serde_json::to_string(history)?],
    )?;
    Ok(())
}

struct LiveExecutionRow {
    id: String,
    driver: String,
    model: Option<String>,
    started_at: Option<i64>,
}

/// Seek only `claimed` and `running` rows through `work_executions_ready_idx`.
fn query_live_executions(conn: &Connection) -> Result<Vec<LiveExecutionRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT we.id,
                COALESCE(we.driver, edd.driver),
                COALESCE(we.model, edd.model, (SELECT t.model_override FROM tasks t WHERE t.id = +we.work_item_id)),
                CAST(we.started_at AS INTEGER)
           FROM work_executions we INDEXED BY work_executions_ready_idx
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          WHERE we.status IN ('claimed', 'running')",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, Some(driver), model, started_at) = row? else {
            continue;
        };
        if !driver.is_empty() {
            out.push(LiveExecutionRow {
                id,
                driver,
                model,
                started_at,
            });
        }
    }
    Ok(out)
}

struct FinishedSliceRow {
    driver: String,
    model: Option<String>,
    started_at: i64,
    finished_at: i64,
}

/// Seek finished executions in `(since_epoch_s, until_epoch_s]` via `work_executions_finished_at_idx`.
fn query_finished_since(conn: &Connection, since_epoch_s: i64, until_epoch_s: i64) -> Result<Vec<FinishedSliceRow>> {
    if since_epoch_s >= until_epoch_s {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(we.driver, edd.driver),
                COALESCE(we.model, edd.model),
                CAST(we.started_at AS INTEGER),
                CAST(we.finished_at AS INTEGER)
           FROM work_executions we INDEXED BY work_executions_finished_at_idx
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          WHERE CAST(we.finished_at AS INTEGER) > ?1
            AND CAST(we.finished_at AS INTEGER) <= ?2
            AND we.started_at IS NOT NULL",
    )?;
    let rows = stmt.query_map(params![since_epoch_s, until_epoch_s], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (Some(driver), model, Some(started_at), Some(finished_at)) = row? else {
            continue;
        };
        if !driver.is_empty() && finished_at > started_at {
            out.push(FinishedSliceRow {
                driver,
                model,
                started_at,
                finished_at,
            });
        }
    }
    Ok(out)
}

fn normalise_run_net_tokens(
    driver: &str,
    input: Option<i64>,
    output: Option<i64>,
    cache_creation: Option<i64>,
    cache_read: Option<i64>,
    usage_unavailable: Option<&str>,
) -> Option<u64> {
    if usage_unavailable.is_some() {
        return None;
    }
    let tokens = boss_usage_report::normalise_run_tokens(
        Some(driver),
        boss_usage_report::RunTokens {
            input,
            output,
            cache_creation,
            cache_read,
        },
    );
    Some(
        u64::try_from(tokens.input?)
            .ok()?
            .saturating_add(u64::try_from(tokens.output?).ok()?)
            .saturating_add(u64::try_from(tokens.cache_creation.unwrap_or(0)).ok()?)
            .saturating_add(u64::try_from(tokens.cache_read.unwrap_or(0)).ok()?),
    )
}

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct ExecutionUsageAccum {
    driver: String,
    model: Option<String>,
    #[builder(default)]
    started_at: i64,
    #[builder(default)]
    finished_at: i64,
    #[builder(default)]
    tokens: u64,
    #[builder(default)]
    has_measured_tokens: bool,
    #[builder(default)]
    all_runs_measured: bool,
    #[builder(default)]
    rounds: u64,
    #[builder(default)]
    has_rounds: bool,
}

fn load_recent_execution_usage(conn: &Connection, since_epoch_s: i64, now: i64) -> Result<Vec<ExecutionUsageAccum>> {
    let mut stmt = conn.prepare_cached(
        "WITH recent_executions AS MATERIALIZED (
            SELECT * FROM work_executions INDEXED BY work_executions_finished_at_idx
             WHERE CAST(finished_at AS INTEGER) >= ?1
               AND CAST(finished_at AS INTEGER) <= ?2
               AND started_at IS NOT NULL
               AND EXISTS (SELECT 1 FROM work_runs wr2 WHERE wr2.execution_id = work_executions.id)
             ORDER BY CAST(finished_at AS INTEGER) DESC, id
             LIMIT ?3
         )
         SELECT we.id,
                COALESCE(we.driver, edd.driver),
                COALESCE(we.model, wr.model, edd.model),
                CAST(we.started_at AS INTEGER),
                CAST(we.finished_at AS INTEGER),
                wr.input_tokens,
                wr.output_tokens,
                wr.cache_creation_tokens,
                wr.cache_read_tokens,
                wr.rounds,
                wr.usage_unavailable
           FROM recent_executions we
           CROSS JOIN work_runs wr INDEXED BY work_runs_execution_idx ON wr.execution_id = we.id
           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          ORDER BY CAST(we.finished_at AS INTEGER) DESC",
    )?;
    let rows = stmt.query_map(params![since_epoch_s, now, RUN_HISTORY_MAX_EXECUTIONS], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, Option<i64>>(6)?,
            row.get::<_, Option<i64>>(7)?,
            row.get::<_, Option<i64>>(8)?,
            row.get::<_, Option<i64>>(9)?,
            row.get::<_, Option<String>>(10)?,
        ))
    })?;

    let mut by_exec: HashMap<String, ExecutionUsageAccum> = HashMap::new();
    for row in rows {
        let (exec_id, Some(driver), model, Some(started_at), Some(finished_at), inp, out, cc, cr, rounds, unavail) =
            row?
        else {
            continue;
        };
        if driver.is_empty() || finished_at <= started_at {
            continue;
        }
        let entry = by_exec.entry(exec_id).or_insert_with(|| ExecutionUsageAccum {
            driver: driver.clone(),
            model: model.clone(),
            started_at,
            finished_at,
            all_runs_measured: true,
            ..Default::default()
        });
        if entry.model.is_none() {
            entry.model = model;
        }
        match normalise_run_net_tokens(&driver, inp, out, cc, cr, unavail.as_deref()) {
            Some(tok) => {
                entry.tokens = entry.tokens.saturating_add(tok);
                entry.has_measured_tokens = true;
            }
            None => {
                entry.all_runs_measured = false;
            }
        }
        if let Some(r) = rounds.and_then(|v| u64::try_from(v).ok()) {
            entry.rounds = entry.rounds.saturating_add(r);
            entry.has_rounds = true;
        }
    }
    Ok(by_exec.into_values().collect())
}

/// Compute per-driver [`RunHistoryIntensity`] over recent finished executions in `state.db`.
pub(crate) fn measure_driver_run_history(conn: &Connection, now: i64) -> Result<BTreeMap<String, RunHistoryIntensity>> {
    let since = now.saturating_sub(RUN_HISTORY_LOOKBACK_SECS);
    let execs = load_recent_execution_usage(conn, since, now)?;
    let mut result = BTreeMap::new();
    for driver in DRIVER_QUOTA_ORDER {
        let mut total_ws: u64 = 0;
        let mut tok_ws: u64 = 0;
        let mut tok_sum: u64 = 0;
        let mut measured_runs: usize = 0;
        let mut round_ws: u64 = 0;
        let mut round_sum: u64 = 0;

        for ex in execs.iter().filter(|e| e.driver == driver) {
            let ws = (ex.finished_at - ex.started_at).max(0) as u64;
            if ws == 0 {
                continue;
            }
            total_ws = total_ws.saturating_add(ws);
            if ex.has_measured_tokens && ex.all_runs_measured {
                tok_ws = tok_ws.saturating_add(ws);
                tok_sum = tok_sum.saturating_add(ex.tokens);
                measured_runs += 1;
            }
            if ex.has_rounds {
                round_ws = round_ws.saturating_add(ws);
                round_sum = round_sum.saturating_add(ex.rounds);
            }
        }
        let tokens_per_worker_hour = (tok_ws > 0).then(|| {
            u64::try_from((u128::from(tok_sum) * 3600 + u128::from(tok_ws) / 2) / u128::from(tok_ws))
                .unwrap_or(u64::MAX)
        });
        let requests_per_worker_hour_tenths = (round_ws > 0).then(|| {
            u64::try_from((u128::from(round_sum) * 36_000 + u128::from(round_ws) / 2) / u128::from(round_ws))
                .unwrap_or(u64::MAX)
        });
        result.insert(
            driver.to_owned(),
            RunHistoryIntensity {
                worker_seconds: total_ws,
                measured_runs,
                tokens_per_worker_hour,
                requests_per_worker_hour_tenths,
            },
        );
    }
    Ok(result)
}

fn measure_interval_sample(
    execs: &[ExecutionUsageAccum],
    live: &[LiveExecutionRow],
    driver: &str,
    model_group: Option<&str>,
    start_epoch_s: i64,
    end_epoch_s: i64,
) -> IntervalWorkSample {
    if start_epoch_s >= end_epoch_s {
        return IntervalWorkSample::default();
    }
    let mut worker_seconds: u64 = 0;
    let mut tokens: u64 = 0;
    let mut complete_tokens = true;
    let mut saw_any = false;

    for ex in execs
        .iter()
        .filter(|e| e.driver == driver && model_matches_group(driver, e.model.as_deref(), model_group))
    {
        let overlap = (ex.finished_at.min(end_epoch_s) - ex.started_at.max(start_epoch_s)).max(0) as u64;
        if overlap == 0 {
            continue;
        }
        saw_any = true;
        worker_seconds = worker_seconds.saturating_add(overlap);
        let full_dur = (ex.finished_at - ex.started_at).max(1) as u64;
        if ex.has_measured_tokens && ex.all_runs_measured {
            let pro_rata = (u128::from(ex.tokens) * u128::from(overlap) / u128::from(full_dur)) as u64;
            tokens = tokens.saturating_add(pro_rata);
        } else {
            complete_tokens = false;
        }
    }

    for lv in live
        .iter()
        .filter(|l| l.driver == driver && model_matches_group(driver, l.model.as_deref(), model_group))
    {
        if let Some(started_at) = lv.started_at {
            let overlap = (end_epoch_s - started_at.max(start_epoch_s)).max(0) as u64;
            if overlap > 0 {
                saw_any = true;
                worker_seconds = worker_seconds.saturating_add(overlap);
                // Live runs may not have flushed final token counts yet.
                complete_tokens = false;
            }
        }
    }

    IntervalWorkSample {
        worker_seconds,
        tokens: (saw_any && complete_tokens).then_some(tokens),
        complete_tokens: saw_any && complete_tokens,
    }
}

/// Update durable short-window observations and run-history calibration for `driver`
/// inside `record_quota_snapshot`'s write transaction. Returns whether stored
/// short-window state changed in a way that can move dispatch caps.
pub(crate) fn record_short_windows_in_tx(
    conn: &Connection,
    driver: &str,
    observed_at_epoch_s: i64,
    limits: &[DriverQuotaLimit],
    now: i64,
) -> Result<bool> {
    if !short_window_pacing_enabled(conn)? {
        return Ok(false);
    }
    let mut all_windows = load_stored_windows(conn)?;
    let previous_driver_windows = all_windows.get(driver).cloned().unwrap_or_default();

    let applicable_short: Vec<&DriverQuotaLimit> =
        limits.iter().filter(|w| short_window_minutes(w).is_some()).collect();

    if applicable_short.is_empty() {
        if previous_driver_windows.is_empty() {
            return Ok(false);
        }
        all_windows.remove(driver);
        store_windows(conn, &all_windows)?;
        return Ok(true);
    }

    let history = measure_driver_run_history(conn, now)?;
    store_cached_history(conn, &history)?;

    let since = now.saturating_sub(RUN_HISTORY_LOOKBACK_SECS);
    let execs = load_recent_execution_usage(conn, since, observed_at_epoch_s.max(now))?;
    let live = query_live_executions(conn)?;

    let mut updated_list = Vec::with_capacity(applicable_short.len());
    for limit in applicable_short {
        let prev = previous_driver_windows.iter().find(|w| w.id == limit.id);
        let delta_sample = prev
            .map(|p| {
                measure_interval_sample(
                    &execs,
                    &live,
                    driver,
                    limit.model_group.as_deref(),
                    p.observed_at_epoch_s,
                    observed_at_epoch_s,
                )
            })
            .unwrap_or_default();
        let window_secs = i64::from(short_window_minutes(limit).unwrap_or(300)) * 60;
        let win_start = limit.resets_at_epoch_s.map_or_else(
            || observed_at_epoch_s.saturating_sub(window_secs),
            |r| r.saturating_sub(window_secs),
        );
        let window_sample = measure_interval_sample(
            &execs,
            &live,
            driver,
            limit.model_group.as_deref(),
            win_start,
            observed_at_epoch_s,
        );
        if let Some(stored) = update_stored_short_window(prev, limit, observed_at_epoch_s, delta_sample, window_sample)
        {
            updated_list.push(stored);
        }
    }

    let changed = previous_driver_windows != updated_list;
    if changed {
        all_windows.insert(driver.to_owned(), updated_list);
        store_windows(conn, &all_windows)?;
    }
    Ok(changed)
}

struct EvaluatedDriverPacing {
    status: DriverPacingStatus,
    other_driver_active: usize,
    other_group_active: Vec<(String, usize)>,
}

fn evaluate_all_drivers(
    conn: &Connection,
    now: i64,
    exclude_execution_id: Option<&str>,
    measure_history_if_missing: bool,
) -> Result<BTreeMap<String, EvaluatedDriverPacing>> {
    let mut windows_by_driver = load_stored_windows(conn)?;
    for driver in crate::driver_exhaustion::credits::covered_drivers(conn, now)? {
        windows_by_driver.remove(driver);
    }
    let credits = crate::agy_credits::available(conn, now)?;
    let overrides = load_pacing_overrides(conn)?;
    let live = query_live_executions(conn)?;

    let history_map = match load_cached_history(conn)? {
        Some(cached) => cached,
        None if measure_history_if_missing => measure_driver_run_history(conn, now)?,
        None => BTreeMap::new(),
    };

    let min_anchor = windows_by_driver
        .values()
        .flatten()
        .map(|w| projection_anchor_epoch_s(w, now))
        .min()
        .map(|a| a.max(now.saturating_sub(24 * 3600)));
    let finished_recent = match min_anchor {
        Some(anchor) => query_finished_since(conn, anchor, now)?,
        None => Vec::new(),
    };

    let mut out = BTreeMap::new();
    for driver in DRIVER_QUOTA_ORDER {
        let total_active = live.iter().filter(|l| l.driver == driver).count();
        let other_driver_active = live
            .iter()
            .filter(|l| l.driver == driver && exclude_execution_id != Some(l.id.as_str()))
            .count();
        let override_mode = overrides.get(driver).copied().unwrap_or_default();
        let driver_history = history_map.get(driver).copied().unwrap_or_default();

        let mut group_evals: Vec<DriverModelGroupPacing> = Vec::new();
        let mut other_group_active: Vec<(String, usize)> = Vec::new();

        if let Some(windows) = windows_by_driver.get(driver)
            && !credits.get(driver).copied().unwrap_or(false)
        {
            for win in windows {
                let group_ref = win.model_group.as_deref();
                let group_active_all = live
                    .iter()
                    .filter(|l| l.driver == driver && model_matches_group(driver, l.model.as_deref(), group_ref))
                    .count();
                let group_active_other = live
                    .iter()
                    .filter(|l| {
                        l.driver == driver
                            && exclude_execution_id != Some(l.id.as_str())
                            && model_matches_group(driver, l.model.as_deref(), group_ref)
                    })
                    .count();
                let anchor = projection_anchor_epoch_s(win, now);
                let mut ws_since_anchor: u64 = 0;
                for fin in finished_recent
                    .iter()
                    .filter(|f| f.driver == driver && model_matches_group(driver, f.model.as_deref(), group_ref))
                {
                    let overlap = (fin.finished_at.min(now) - fin.started_at.max(anchor)).max(0) as u64;
                    ws_since_anchor = ws_since_anchor.saturating_add(overlap);
                }
                for lv in live
                    .iter()
                    .filter(|l| l.driver == driver && model_matches_group(driver, l.model.as_deref(), group_ref))
                {
                    if let Some(started_at) = lv.started_at {
                        let overlap = (now - started_at.max(anchor)).max(0) as u64;
                        ws_since_anchor = ws_since_anchor.saturating_add(overlap);
                    }
                }
                let eval = evaluate_short_window(
                    win,
                    WindowRuntimeObservation {
                        active_workers: group_active_all,
                        worker_seconds_since_anchor: ws_since_anchor,
                        history: driver_history,
                    },
                    now,
                );
                other_group_active.push((win.id.clone(), group_active_other));
                group_evals.push(eval);
            }
        }

        let status = build_driver_pacing_status(driver, total_active, override_mode, driver_history, group_evals);
        out.insert(
            driver.to_owned(),
            EvaluatedDriverPacing {
                status,
                other_driver_active,
                other_group_active,
            },
        );
    }
    Ok(out)
}

/// Build the ordered [`DriverPacingStatus`] list across [`DRIVER_QUOTA_ORDER`].
pub(crate) fn driver_pacing_statuses_conn(
    conn: &Connection,
    now: i64,
    measure_history_if_missing: bool,
) -> Result<Vec<DriverPacingStatus>> {
    let map = evaluate_all_drivers(conn, now, None, measure_history_if_missing)?;
    Ok(DRIVER_QUOTA_ORDER
        .into_iter()
        .filter_map(|slug| map.get(slug).map(|e| e.status.clone()))
        .collect())
}

pub(crate) struct PacingFilterContext<'a> {
    pub(crate) probe_execution_id: Option<&'a str>,
    pub(crate) candidate_model: Option<&'a str>,
    pub(crate) enforce_slot_pacing: bool,
    pub(crate) now: i64,
}

/// Filter `available_after_exhaustion` against short-window pacing caps.
///
/// When `enforce_slot_pacing` is false (`insert_execution` before any claim),
/// transient `SlotCapped` limits do not reject insertion; `TimeHeld` (`cap == 0`)
/// still parks via [`DriverAllocationWait`]. At claim and launch boundaries
/// (`enforce_slot_pacing == true`), over-cap allocated work spills to uncapped
/// funded drivers per the configured split, or returns [`DriverPacingSlotWait`] /
/// [`DriverAllocationWait`] when every candidate is capped.
pub(crate) fn filter_drivers_by_pacing<'a>(
    conn: &Connection,
    all_candidates: &[&'a str],
    available_after_exhaustion: Vec<&'a str>,
    exhaustion_untils: &BTreeMap<String, i64>,
    ctx: PacingFilterContext<'_>,
) -> Result<Vec<&'a str>> {
    if !short_window_pacing_enabled(conn)? {
        return Ok(available_after_exhaustion);
    }
    let windows = load_stored_windows(conn)?;
    let overrides = load_pacing_overrides(conn)?;
    if windows.is_empty() && overrides.is_empty() {
        return Ok(available_after_exhaustion);
    }

    let evaluated = evaluate_all_drivers(conn, ctx.now, ctx.probe_execution_id, false)?;
    let fallback_until = ctx.now.saturating_add(crate::driver_exhaustion::DRIVER_REPROBE_SECS);

    let mut allowed = Vec::with_capacity(available_after_exhaustion.len());
    let mut slot_capped: Vec<(String, String)> = Vec::new();
    let mut time_held: Vec<(String, i64)> = Vec::new();

    for driver in available_after_exhaustion {
        let Some(eval) = evaluated.get(driver) else {
            allowed.push(driver);
            continue;
        };
        match check_pacing_admission(
            &eval.status,
            ctx.candidate_model,
            eval.other_driver_active,
            &eval.other_group_active,
            fallback_until,
        ) {
            PacingAdmission::Allowed => allowed.push(driver),
            PacingAdmission::SlotCapped { reason, .. } => {
                if !ctx.enforce_slot_pacing {
                    allowed.push(driver);
                } else {
                    slot_capped.push((driver.to_owned(), reason));
                }
            }
            PacingAdmission::TimeHeld { until_epoch_s, .. } => {
                time_held.push((driver.to_owned(), until_epoch_s));
            }
        }
    }

    if !allowed.is_empty() {
        return Ok(allowed);
    }

    // Every candidate driver is unavailable. Prefer a slot wait when at least one
    // candidate has live workers running under a positive cap (`active >= cap >= 1`),
    // so the execution stays `ready` and claims the next freed slot immediately.
    if !slot_capped.is_empty() {
        let drivers = slot_capped.iter().map(|(d, _)| d.clone()).collect();
        let reason = slot_capped
            .into_iter()
            .map(|(d, r)| format!("{d}: {r}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(DriverPacingSlotWait {
            drivers,
            reason,
            split: None,
        }
        .into());
    }

    let earliest_until = all_candidates
        .iter()
        .filter_map(|d| {
            exhaustion_untils
                .get(*d)
                .copied()
                .or_else(|| time_held.iter().find(|(td, _)| td == *d).map(|(_, u)| *u))
        })
        .min()
        .unwrap_or(fallback_until);

    Err(crate::driver_exhaustion::DriverAllocationWait::builder()
        .drivers(all_candidates.iter().map(|d| (*d).to_owned()).collect())
        .until_epoch_s(earliest_until)
        .build()
        .into())
}

/// Keep a slot-capped execution in `ready` without setting a future `dispatch_not_before`
/// deadline, so `release_worker_and_kick` picks it up as soon as a slot frees.
pub(crate) fn park_slot_wait(conn: &Connection, id: &str, wait: &DriverPacingSlotWait) -> Result<()> {
    let now = now_string();
    conn.execute(
        "UPDATE work_executions
            SET status = CASE WHEN status = 'claimed' THEN 'ready' ELSE status END,
                dispatch_not_before = CASE WHEN dispatch_not_before_source = ?3 THEN NULL ELSE dispatch_not_before END,
                dispatch_not_before_source = CASE WHEN dispatch_not_before_source = ?3 THEN NULL ELSE dispatch_not_before_source END,
                dispatch_wait_reason = ?2,
                dispatch_wait_since = COALESCE(dispatch_wait_since, ?4)
          WHERE id = ?1",
        params![
            id,
            wait.to_string(),
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            now,
        ],
    )?;
    Ok(())
}

/// Re-evaluate ready executions waiting on quota or pacing (`dispatch_not_before_source = driver_quota`
/// or `dispatch_not_before_source IS NULL AND execution_driver_decisions.reason = 'allocation_wait'`).
/// Unrelated backoff sources (`provider_rate_limit`, `failure_backoff`) keep their deadlines.
pub(crate) fn refresh_quota_and_pacing_waiters(conn: &Connection, pending: &mut PendingEvents) -> Result<()> {
    let ids = {
        let mut stmt = conn.prepare(
            "SELECT we.id
               FROM work_executions we INDEXED BY work_executions_ready_idx
               LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
              WHERE we.status = 'ready'
                AND (we.dispatch_not_before_source IN (?1, ?3)
                     OR (we.dispatch_not_before_source IS NULL AND edd.reason = ?2))
                AND NOT EXISTS (
                    SELECT 1 FROM pr_review_batch_members m
                    JOIN pr_review_batches b ON b.id = m.batch_id
                    WHERE m.execution_id = we.id
                      AND b.quota_parked_reason IS NOT NULL
                )",
        )?;
        stmt.query_map(
            params![
                boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA,
                crate::driver_allocation::REASON_ALLOCATION_WAIT,
                boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
            ],
            |r| r.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        match crate::driver_allocation::dispatch::refresh_execution_driver_decision_conn(conn, &id) {
            Ok(_) => {}
            Err(err)
                if err.is::<crate::driver_exhaustion::DriverAllocationWait>()
                    || err.is::<DriverPacingSlotWait>()
                    || err.is::<crate::driver_allocation::DriverAllocationRefused>() => {}
            Err(err) => return Err(err),
        }
        if let Some(updated) = query_execution(conn, &id)? {
            stage_execution_status_changed(pending, &updated);
        }
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Current per-driver concurrency pacing status across [`DRIVER_QUOTA_ORDER`],
    /// including measured run-history token and request rates. Returns an empty
    /// list when the `driver_short_window_pacing` kill switch is off.
    pub fn driver_pacing_snapshot(&self, now: i64) -> Result<Vec<DriverPacingStatus>> {
        let conn = self.connect()?;
        if !short_window_pacing_enabled(&conn)? {
            return Ok(Vec::new());
        }
        if load_cached_history(&conn)?.is_none() {
            let history = measure_driver_run_history(&conn, now)?;
            let _ = store_cached_history(&conn, &history);
        }
        driver_pacing_statuses_conn(&conn, now, true)
    }

    /// Mirror the short-window pacing kill switch. Disabling skips window
    /// recording and admission filtering; waiters are re-evaluated immediately
    /// so parked work can proceed under the previous unpaced behaviour.
    pub fn set_driver_short_window_pacing(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![DRIVER_SHORT_WINDOW_PACING_FLAG, enabled.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        refresh_quota_and_pacing_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Persist or clear the manual concurrency-pacing override for `driver`,
    /// refreshing waiting executions when capacity opens.
    pub fn set_driver_pacing_override(
        &self,
        driver: &str,
        override_mode: DriverPacingOverride,
    ) -> Result<Vec<DriverPacingStatus>> {
        let driver = driver.trim();
        if !DRIVER_QUOTA_ORDER.contains(&driver) {
            anyhow::bail!(
                "unknown driver '{driver}'; expected one of {}",
                expected_pacing_drivers()
            );
        }
        if let DriverPacingOverride::Cap { max_workers } = override_mode
            && max_workers == 0
        {
            anyhow::bail!(
                "pacing override cap must be at least 1 worker (set `{driver}` share to 0% in traffic-split to stop routing to it)"
            );
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut overrides = load_pacing_overrides(&tx)?;
        match override_mode {
            DriverPacingOverride::Auto => {
                overrides.remove(driver);
            }
            DriverPacingOverride::Disabled | DriverPacingOverride::Cap { .. } => {
                overrides.insert(driver.to_owned(), override_mode);
            }
        }
        store_pacing_overrides(&tx, &overrides)?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut pending = PendingEvents::new();
        refresh_quota_and_pacing_waiters(&tx, &mut pending)?;
        let statuses = if short_window_pacing_enabled(&tx)? {
            if load_cached_history(&tx)?.is_none() {
                let history = measure_driver_run_history(&tx, now)?;
                store_cached_history(&tx, &history)?;
            }
            driver_pacing_statuses_conn(&tx, now, false)?
        } else {
            Vec::new()
        };
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(statuses)
    }

    pub fn park_driver_pacing_slot_wait(&self, execution_id: &str, wait: &DriverPacingSlotWait) -> Result<()> {
        let conn = self.connect()?;
        park_slot_wait(&conn, execution_id, wait)
    }
}

#[cfg(test)]
mod tests {
    use boss_protocol::{
        DRIVER_QUOTA_ORDER, DriverPacingOverride, DriverQuotaEntry, DriverQuotaLimit, DriverQuotaOutcome,
        DriverQuotaReading, DriverQuotaSnapshot, DriverQuotaWindow, DriverTrafficSplit,
    };

    use crate::driver_exhaustion_tests::now;
    use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
    use crate::*;

    fn short_window_limit(
        id: &str,
        label: &str,
        model_group: Option<&str>,
        used_percent: f64,
        resets_at_epoch_s: i64,
    ) -> DriverQuotaLimit {
        DriverQuotaLimit::builder()
            .id(id)
            .label(label)
            .maybe_model_group(model_group)
            .applies_to_dispatch(true)
            .used_percent(used_percent)
            .window(DriverQuotaWindow::from_minutes(300))
            .resets_at_epoch_s(resets_at_epoch_s)
            .source("test")
            .build()
    }

    fn snapshot_for(driver: &str, observed_at_epoch_s: i64, windows: Vec<DriverQuotaLimit>) -> DriverQuotaSnapshot {
        DriverQuotaSnapshot {
            generated_at_epoch_s: Some(observed_at_epoch_s),
            entries: vec![DriverQuotaEntry {
                driver: driver.to_owned(),
                observed_at_epoch_s,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(windows, 0)),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn history_limit_keeps_every_run_of_boundary_execution() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE work_executions (
            id TEXT PRIMARY KEY, driver TEXT, model TEXT, started_at TEXT, finished_at TEXT);
            CREATE INDEX work_executions_finished_at_idx ON work_executions(CAST(finished_at AS INTEGER));
            CREATE TABLE work_runs (execution_id TEXT, model TEXT, input_tokens INTEGER,
                output_tokens INTEGER, cache_creation_tokens INTEGER, cache_read_tokens INTEGER,
                rounds INTEGER, usage_unavailable TEXT);
            CREATE INDEX work_runs_execution_idx ON work_runs(execution_id);
            CREATE TABLE execution_driver_decisions (execution_id TEXT, driver TEXT, model TEXT);",
        )
        .unwrap();
        for i in 0..=super::RUN_HISTORY_MAX_EXECUTIONS {
            conn.execute(
                "INSERT INTO work_executions VALUES (?1, 'codex', 'gpt-sol', '0', ?2)",
                rusqlite::params![format!("exec-{i}"), (i + 3600).to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO work_runs VALUES (?1, NULL, 100, 10, 0, 80, 2, NULL)",
                [format!("exec-{i}")],
            )
            .unwrap();
        }
        // Newer spawn failures must not displace executions with measured runs.
        for i in 0..super::RUN_HISTORY_MAX_EXECUTIONS {
            conn.execute(
                "INSERT INTO work_executions VALUES (?1, 'codex', 'gpt-sol', '0', '9000')",
                [format!("runless-{i}")],
            )
            .unwrap();
        }
        // The oldest included execution has two runs; the older execution is excluded.
        conn.execute(
            "INSERT INTO work_runs VALUES ('exec-1', NULL, 200, 20, 0, 160, 3, 'missing')",
            [],
        )
        .unwrap();
        let history = super::load_recent_execution_usage(&conn, 0, 10000).unwrap();
        assert_eq!(history.len(), super::RUN_HISTORY_MAX_EXECUTIONS as usize);
        assert!(!history.iter().any(|execution| execution.finished_at == 3600));
        let boundary = history.iter().find(|execution| execution.finished_at == 3601).unwrap();
        assert_eq!(boundary.tokens, 110);
        assert_eq!(boundary.rounds, 5);
        assert!(boundary.has_measured_tokens);
        assert!(
            !boundary.all_runs_measured,
            "unavailable usage on any run excludes calibration"
        );
    }

    #[test]
    fn measures_tokens_and_requests_per_worker_hour_from_run_history_seed() {
        let (_dir, db) = open_db();
        db.connect()
            .unwrap()
            .execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL")))
            .unwrap();
        let statuses = db
            .driver_pacing_snapshot(boss_engine_utils::epoch_time::now_epoch_secs())
            .unwrap();
        let by_driver: std::collections::BTreeMap<_, _> = statuses.into_iter().map(|s| (s.driver.clone(), s)).collect();

        // Claude: 15 measured executions in the 7-day lookback window totaling 20 worker-hours
        // (6,504,020 net tokens / 20h = 325,201 tok/h; 265 rounds / 20h = 13.3 req/h = 133 tenths).
        let claude = &by_driver["claude"];
        assert_eq!(claude.measured_runs, 15);
        assert_eq!(claude.tokens_per_worker_hour, Some(325_201));
        assert_eq!(claude.requests_per_worker_hour_tenths, Some(133));

        // Codex: gross `input_tokens` (95k + 150k) deduplicates `cache_read_tokens` (80k + 120k)
        // across 2 non-zero-duration executions (2 worker-hours): (98,100 + 159,000) / 2 = 128,550 tok/h,
        // and (14 + 22) / 2 = 18.0 req/h (180 tenths).
        let codex = &by_driver["codex"];
        assert_eq!(codex.measured_runs, 2);
        assert_eq!(codex.tokens_per_worker_hour, Some(128_550));
        assert_eq!(codex.requests_per_worker_hour_tenths, Some(180));

        // Grok: `exec_seed_e1` (1h, 27,177 net tokens, 2 rounds) is counted while
        // `exec_seed_g1` (`usage_unavailable` set) is excluded from token rate.
        let grok = &by_driver["grok"];
        assert_eq!(grok.measured_runs, 1);
        assert_eq!(grok.tokens_per_worker_hour, Some(27_177));
        assert_eq!(grok.requests_per_worker_hour_tenths, Some(20));

        // Antigravity: `exec_seed_f1` (1h, 28,780 net tokens, 3 rounds).
        let agy = &by_driver["agy"];
        assert_eq!(agy.measured_runs, 1);
        assert_eq!(agy.tokens_per_worker_hour, Some(28_780));
        assert_eq!(agy.requests_per_worker_hour_tenths, Some(30));
    }

    #[test]
    fn over_cap_work_reroutes_to_funded_sibling_or_waits_without_failing() {
        let (_dir, db) = open_db();
        let t0 = now();
        let configured = DriverTrafficSplit::new(0, 80, 20, 0);
        db.set_driver_traffic_split(configured).unwrap();

        // 87% used with 30m left -> 8% budget (to 95% ceiling) over 0.5h at 8.15%/worker-h -> cap = 1.
        db.record_quota_snapshot(
            &snapshot_for(
                "claude",
                t0,
                vec![short_window_limit(
                    "five_hour",
                    "Current session",
                    None,
                    87.0,
                    t0 + 1800,
                )],
            ),
            t0,
        )
        .unwrap();

        let status = db
            .driver_pacing_snapshot(t0)
            .unwrap()
            .into_iter()
            .find(|s| s.driver == "claude")
            .unwrap();
        assert_eq!(status.cap, Some(1));

        let product = create_test_product(&db);
        // Find two tasks that both prefer Claude when Claude has headroom, so the second
        // proves over-cap traffic spills to funded Codex rather than failing.
        let mut claude_bound_execs = Vec::new();
        for idx in 0..30 {
            let task = create_test_chore(&db, &product.id, format!("paced-{idx}"));
            let exec = create_ready_chore_execution(&db, &task.id);
            let initial = db.get_execution_driver_decision(&exec.id).unwrap().unwrap();
            if initial.driver.as_deref() == Some("claude") {
                claude_bound_execs.push(exec);
                if claude_bound_execs.len() == 3 {
                    break;
                }
            }
        }
        assert_eq!(claude_bound_execs.len(), 3);

        // First claim wins on Claude (1/1 active).
        assert_eq!(
            db.claim_execution_for_dispatch(&claude_bound_execs[0].id).unwrap(),
            DispatchClaimOutcome::Won
        );
        assert_eq!(
            db.get_execution_driver_decision(&claude_bound_execs[0].id)
                .unwrap()
                .unwrap()
                .driver
                .as_deref(),
            Some("claude")
        );

        // Second claim sees Claude at 1/1 cap and reroutes to funded Codex; configured split is unchanged.
        assert_eq!(
            db.claim_execution_for_dispatch(&claude_bound_execs[1].id).unwrap(),
            DispatchClaimOutcome::Won
        );
        assert_eq!(
            db.get_execution_driver_decision(&claude_bound_execs[1].id)
                .unwrap()
                .unwrap()
                .driver
                .as_deref(),
            Some("codex")
        );
        assert_eq!(db.get_driver_traffic_split().unwrap(), configured);

        // Restrict global split to Claude (100%) so no sibling is funded: third claim waits in `ready`
        // without a future backoff deadline and never fails.
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&claude_bound_execs[2].id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
        let waiting = db.get_execution(&claude_bound_execs[2].id).unwrap();
        assert_eq!(waiting.status, ExecutionStatus::Ready);
        assert!(waiting.dispatch_not_before.is_none());
        assert!(
            waiting
                .dispatch_wait_reason
                .as_deref()
                .unwrap_or_default()
                .contains("Waiting for claude concurrency cap"),
            "unexpected wait reason: {:?}",
            waiting.dispatch_wait_reason
        );

        // Completing the first Claude execution frees the slot; the waiting execution immediately claims it.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed', started_at = ?2, finished_at = ?3 WHERE id = ?1",
                rusqlite::params![claude_bound_execs[0].id, (t0 - 60).to_string(), t0.to_string()],
            )
            .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&claude_bound_execs[2].id).unwrap(),
            DispatchClaimOutcome::Won
        );
        let promoted = db.get_execution(&claude_bound_execs[2].id).unwrap();
        assert_eq!(promoted.status, ExecutionStatus::Claimed);
        assert!(promoted.dispatch_wait_reason.is_none());
    }

    #[test]
    fn model_group_pacing_caps_only_the_tight_group() {
        let (_dir, db) = open_db();
        let t0 = now();
        db.record_quota_snapshot(
            &snapshot_for(
                "agy",
                t0,
                vec![
                    short_window_limit("claude-5h", "Claude / GPT-OSS (5h)", Some("claude"), 87.0, t0 + 1800),
                    short_window_limit("gemini-5h", "Gemini Pro (5h)", Some("gemini-pro"), 10.0, t0 + 4 * 3600),
                ],
            ),
            t0,
        )
        .unwrap();

        let product = create_test_product(&db);
        let make_pinned = |name: &str, model: &str| {
            let task = create_test_chore(&db, &product.id, name);
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET driver = 'agy', model_override = ?2 WHERE id = ?1",
                    rusqlite::params![task.id, model],
                )
                .unwrap();
            create_ready_chore_execution(&db, &task.id)
        };

        let claude_first = make_pinned("agy-claude-1", "claude-sonnet-4-6");
        let claude_second = make_pinned("agy-claude-2", "claude-sonnet-4-6");
        let gemini_first = make_pinned("agy-gemini-1", "gemini-3.1-pro-high");

        assert_eq!(
            db.claim_execution_for_dispatch(&claude_first.id).unwrap(),
            DispatchClaimOutcome::Won
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET model = 'claude-sonnet-4-6' WHERE id = ?1",
                [&claude_first.id],
            )
            .unwrap();

        // Claude group on `agy` is at 1/1 cap, so a second Claude task waits...
        assert_eq!(
            db.claim_execution_for_dispatch(&claude_second.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
        // ...while the Gemini Pro group still has headroom (`cap >= 2`) and claims cleanly.
        assert_eq!(
            db.claim_execution_for_dispatch(&gemini_first.id).unwrap(),
            DispatchClaimOutcome::Won
        );
    }

    #[test]
    fn manual_override_raises_or_disables_cap_and_wakes_waiters() {
        let (_dir, db) = open_db();
        let t0 = now();
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        db.record_quota_snapshot(
            &snapshot_for(
                "claude",
                t0,
                vec![short_window_limit(
                    "five_hour",
                    "Current session",
                    None,
                    96.0,
                    t0 + 3600,
                )],
            ),
            t0,
        )
        .unwrap();

        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "override-wake");
        let exec = create_ready_chore_execution(&db, &task.id);
        // At 96% (>= 95% ceiling), automatic cap is 0 so execution parks on a time deadline.
        let parked = db.get_execution(&exec.id).unwrap();
        assert_eq!(
            parked.dispatch_not_before.as_deref(),
            Some((t0 + 3600).to_string().as_str())
        );
        assert_eq!(
            db.claim_execution_for_dispatch(&exec.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );

        // Raising the cap via manual override clears the quota deadline and allows immediate claim.
        let statuses = db
            .set_driver_pacing_override("claude", DriverPacingOverride::Cap { max_workers: 3 })
            .unwrap();
        let claude = statuses.into_iter().find(|s| s.driver == "claude").unwrap();
        assert_eq!(claude.cap, Some(3));
        assert_eq!(db.get_execution(&exec.id).unwrap().dispatch_not_before, None);
        assert_eq!(
            db.claim_execution_for_dispatch(&exec.id).unwrap(),
            DispatchClaimOutcome::Won
        );

        // Disabling pacing removes the cap altogether; Auto restores adaptive cap.
        let disabled = db
            .set_driver_pacing_override("claude", DriverPacingOverride::Disabled)
            .unwrap()
            .into_iter()
            .find(|s| s.driver == "claude")
            .unwrap();
        assert_eq!(disabled.cap, None);

        let auto = db
            .set_driver_pacing_override("claude", DriverPacingOverride::Auto)
            .unwrap()
            .into_iter()
            .find(|s| s.driver == "claude")
            .unwrap();
        assert_eq!(auto.cap, Some(0));
    }

    #[test]
    fn agy_3p_claude_and_gpt_windows_pace_real_model_slugs() {
        let (_dir, db) = open_db();
        let t0 = now();
        db.set_driver_traffic_split(DriverTrafficSplit::with_agy_3p(0, 0, 0, 0, 100))
            .unwrap();
        db.record_quota_snapshot(
            &snapshot_for(
                boss_protocol::DRIVER_SLUG_AGY_3P,
                t0,
                vec![short_window_limit(
                    "3p-5h",
                    "Five Hour Limit Remaining",
                    Some("Claude and GPT models"),
                    87.0,
                    t0 + 1800,
                )],
            ),
            t0,
        )
        .unwrap();

        let status = db
            .driver_pacing_snapshot(t0)
            .unwrap()
            .into_iter()
            .find(|s| s.driver == boss_protocol::DRIVER_SLUG_AGY_3P)
            .unwrap();
        assert_eq!(status.cap, Some(1));
        assert!(
            !status.reason.contains("unrecognized model group label"),
            "{}",
            status.reason
        );

        let product = create_test_product(&db);
        let make_pinned = |name: &str| {
            let task = create_test_chore(&db, &product.id, name);
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET driver = 'agy-3p', model_override = 'claude-sonnet-5-5-medium' WHERE id = ?1",
                    rusqlite::params![task.id],
                )
                .unwrap();
            create_ready_chore_execution(&db, &task.id)
        };
        let first = make_pinned("agy-3p-sonnet-1");
        let second = make_pinned("agy-3p-sonnet-2");
        assert_eq!(
            db.claim_execution_for_dispatch(&first.id).unwrap(),
            DispatchClaimOutcome::Won
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET model = 'claude-sonnet-5-5-medium' WHERE id = ?1",
                [&first.id],
            )
            .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&second.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
        let waiting = db.get_execution(&second.id).unwrap();
        assert_eq!(waiting.status, ExecutionStatus::Ready);
        assert!(
            waiting
                .dispatch_wait_reason
                .as_deref()
                .unwrap_or_default()
                .contains("agy-3p"),
            "{:?}",
            waiting.dispatch_wait_reason
        );
    }

    #[test]
    fn launch_gate_slot_cap_wait_keeps_execution_ready() {
        let (_dir, db) = open_db();
        let t0 = now();
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        // 0% used over a full 5h window yields the prior sustainable cap of 2.
        db.record_quota_snapshot(
            &snapshot_for(
                "claude",
                t0,
                vec![short_window_limit(
                    "five_hour",
                    "Current session",
                    None,
                    0.0,
                    t0 + 5 * 3600,
                )],
            ),
            t0,
        )
        .unwrap();
        let cap = db
            .driver_pacing_snapshot(t0)
            .unwrap()
            .into_iter()
            .find(|s| s.driver == "claude")
            .unwrap()
            .cap;
        assert_eq!(cap, Some(2));

        let product = create_test_product(&db);
        let mut claimed = Vec::new();
        for idx in 0..8 {
            let task = create_test_chore(&db, &product.id, format!("launch-slot-{idx}"));
            let exec = create_ready_chore_execution(&db, &task.id);
            if db.claim_execution_for_dispatch(&exec.id).unwrap() == DispatchClaimOutcome::Won {
                claimed.push(exec);
                if claimed.len() == 2 {
                    break;
                }
            }
        }
        assert_eq!(claimed.len(), 2);

        // Cap shrinks to 1 between claim and launch.
        db.record_quota_snapshot(
            &snapshot_for(
                "claude",
                t0 + 1,
                vec![short_window_limit(
                    "five_hour",
                    "Current session",
                    None,
                    87.0,
                    t0 + 1800,
                )],
            ),
            t0 + 1,
        )
        .unwrap();
        let err = db.check_provider_before_launch(&claimed[0].id, "claude").unwrap_err();
        let wait = err
            .downcast_ref::<DriverAllocationWait>()
            .expect("slot wait at launch must be DriverAllocationWait");
        assert_eq!(wait.until_epoch_s, 0);
        let parked = db.get_execution(&claimed[0].id).unwrap();
        assert_eq!(parked.status, ExecutionStatus::Ready);
        assert!(parked.dispatch_not_before.is_none());
    }

    #[test]
    fn short_window_pacing_kill_switch_skips_recording_and_filtering() {
        let (_dir, db) = open_db();
        let t0 = now();
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        db.set_driver_short_window_pacing(false).unwrap();
        db.record_quota_snapshot(
            &snapshot_for(
                "claude",
                t0,
                vec![short_window_limit(
                    "five_hour",
                    "Current session",
                    None,
                    96.0,
                    t0 + 3600,
                )],
            ),
            t0,
        )
        .unwrap();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "kill-switch");
        let exec = create_ready_chore_execution(&db, &task.id);
        assert!(db.get_execution(&exec.id).unwrap().dispatch_not_before.is_none());
        assert_eq!(
            db.claim_execution_for_dispatch(&exec.id).unwrap(),
            DispatchClaimOutcome::Won
        );
        db.check_provider_before_launch(&exec.id, "claude").unwrap();

        db.set_driver_short_window_pacing(true).unwrap();
        db.record_quota_snapshot(
            &snapshot_for(
                "claude",
                t0 + 1,
                vec![short_window_limit(
                    "five_hour",
                    "Current session",
                    None,
                    96.0,
                    t0 + 3600,
                )],
            ),
            t0 + 1,
        )
        .unwrap();
        let parked_id = create_ready_chore_execution(&db, &create_test_chore(&db, &product.id, "kill-switch-on").id).id;
        let parked = db.get_execution(&parked_id).unwrap();
        assert_eq!(
            parked.dispatch_not_before.as_deref(),
            Some((t0 + 3600).to_string().as_str())
        );
        assert!(!db.driver_availability().unwrap().pacing.is_empty());
        assert!(!db.driver_pacing_snapshot(t0 + 1).unwrap().is_empty());

        // Turning the kill switch off skips pacing evaluation altogether, even
        // when stored windows exist or pacing metadata is corrupt.
        db.set_driver_short_window_pacing(false).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO metadata(key, value) VALUES (?1, 'not-json') ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![super::METADATA_KEY_DRIVER_PACING_WINDOWS],
            )
            .unwrap();
        let avail = db.driver_availability().unwrap();
        assert!(!avail.all_unavailable);
        assert!(avail.pacing.is_empty());
        assert!(db.driver_pacing_snapshot(t0 + 1).unwrap().is_empty());
    }

    #[test]
    fn slot_full_drivers_do_not_make_the_pool_unavailable() {
        let (_dir, db) = open_db();
        let t0 = now();
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 50, 0, 50))
            .unwrap();
        db.record_quota_snapshot(
            &snapshot_for(
                "agy",
                t0,
                vec![
                    DriverQuotaLimit::builder()
                        .id("gemini-weekly")
                        .label("Weekly")
                        .model_group("Gemini Models")
                        .applies_to_dispatch(true)
                        .used_percent(100.0)
                        .window(DriverQuotaWindow::Weekly)
                        .resets_at_epoch_s(t0 + 3600)
                        .source("test")
                        .build(),
                ],
            ),
            t0,
        )
        .unwrap();
        db.set_driver_pacing_override("claude", DriverPacingOverride::Cap { max_workers: 1 })
            .unwrap();
        let product = create_test_product(&db);
        let mut claimed = None;
        for idx in 0..20 {
            let task = create_test_chore(&db, &product.id, format!("slot-full-{idx}"));
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET driver = 'claude' WHERE id = ?1",
                    rusqlite::params![task.id],
                )
                .unwrap();
            let exec = create_ready_chore_execution(&db, &task.id);
            if db.claim_execution_for_dispatch(&exec.id).unwrap() == DispatchClaimOutcome::Won {
                claimed = Some(exec);
                break;
            }
        }
        assert!(claimed.is_some());
        let availability = db.driver_availability().unwrap();
        assert!(
            !availability.all_unavailable,
            "slot-full Claude plus exhausted Antigravity must not report the pool as unavailable: {:?}",
            availability.exclusions
        );
        assert_eq!(availability.effective.unwrap().claude, 100);
        assert!(
            availability
                .exclusions
                .iter()
                .any(|line| line.starts_with("claude paced:")),
            "{:?}",
            availability.exclusions
        );
    }

    #[test]
    fn pacing_override_accepts_every_quota_driver_and_lists_them_on_error() {
        let (_dir, db) = open_db();
        db.set_driver_pacing_override(boss_protocol::DRIVER_SLUG_AGY_3P, DriverPacingOverride::Disabled)
            .unwrap();
        db.set_driver_pacing_override(
            boss_protocol::DRIVER_SLUG_KIRO,
            DriverPacingOverride::Cap { max_workers: 2 },
        )
        .unwrap();
        let err = db
            .set_driver_pacing_override("not-a-driver", DriverPacingOverride::Auto)
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("agy-3p"), "{message}");
        assert!(message.contains("kiro"), "{message}");
        for slug in DRIVER_QUOTA_ORDER {
            assert!(message.contains(slug), "{message}");
        }
    }
}
