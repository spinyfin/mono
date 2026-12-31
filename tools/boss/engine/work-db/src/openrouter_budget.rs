use boss_engine_driver::opencode::openrouter_models::{self, OpenRouterModel, TokenRatesMicroUsd};
use boss_engine_storage_values::provider_requests::OPENROUTER_GATEWAY;
use boss_engine_utils::iso8601::{format_epoch_iso8601, parse_stored_timestamp};
use boss_protocol::{
    DEFAULT_OPENROUTER_WEEKLY_BUDGET_USD, DRIVER_SLUG_OPENROUTER, MICROUSD_PER_USD,
    OPENROUTER_BUDGET_NEAR_LIMIT_PERCENT, OpenRouterBudgetState, OpenRouterHostThrottleStats, OpenRouterModelSpend,
    OpenRouterWeeklyBudgetStatus,
};
#[cfg(test)]
use chrono::{Datelike, FixedOffset, NaiveDate, TimeZone};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::{BTreeMap, HashMap};

use super::*;

pub const OPENROUTER_STATS_WINDOW_DAYS: u32 = 7;

pub const METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD: &str = "openrouter_weekly_budget_usd";
pub const OPENROUTER_WEEKLY_BUDGET_UNAVAILABLE_RECHECK_SECS: i64 = 60;
pub const OPENROUTER_UNMEASURED_RUN_RESERVATION_MICROUSD: i64 = 500_000;
const MICROS_PER_MILLION: i128 = 1_000_000;
const NANOS_PER_MICROUSD: i128 = 1_000;

fn div_ceil_positive(value: i128, divisor: i128) -> i128 {
    debug_assert!(value >= 0 && divisor > 0);
    value
        .saturating_add(divisor.saturating_sub(1))
        .checked_div(divisor)
        .unwrap_or(i128::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WeekWindow {
    pub(crate) week_key: String,
    pub(crate) start_epoch_s: i64,
    pub(crate) resets_at_epoch_s: i64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WeekZone {
    Local,
    #[cfg(test)]
    Fixed(FixedOffset),
}

#[cfg(test)]
fn local_date_start_epoch<Tz: TimeZone>(date: NaiveDate, tz: &Tz) -> Result<i64> {
    for hour in 0..6 {
        let naive = date
            .and_hms_opt(hour, 0, 0)
            .context("invalid midnight naive datetime")?;
        if let Some(dt) = tz.from_local_datetime(&naive).earliest() {
            return Ok(dt.timestamp());
        }
        if let Some(dt) = tz.from_local_datetime(&naive).latest() {
            return Ok(dt.timestamp());
        }
    }
    anyhow::bail!("could not resolve local midnight for {date}")
}

pub(crate) fn week_window_in_tz(now_epoch_s: i64, tz: WeekZone) -> Result<WeekWindow> {
    match tz {
        WeekZone::Local => {
            let (week_key, start_epoch_s, resets_at_epoch_s) =
                boss_engine_utils::format_local::local_week_window(now_epoch_s)
                    .with_context(|| format!("timestamp out of range for local time zone: {now_epoch_s}"))?;
            Ok(WeekWindow {
                week_key,
                start_epoch_s,
                resets_at_epoch_s,
            })
        }
        #[cfg(test)]
        WeekZone::Fixed(offset) => {
            let dt = offset
                .timestamp_opt(now_epoch_s, 0)
                .single()
                .with_context(|| format!("timestamp out of range for fixed offset: {now_epoch_s}"))?;
            let monday = dt.date_naive() - chrono::Duration::days(i64::from(dt.weekday().num_days_from_monday()));
            let next_monday = monday + chrono::Duration::days(7);
            Ok(WeekWindow {
                week_key: monday.format("%Y-%m-%d").to_string(),
                start_epoch_s: local_date_start_epoch(monday, &offset)?,
                resets_at_epoch_s: local_date_start_epoch(next_monday, &offset)?,
            })
        }
    }
}

fn load_limit_usd(conn: &Connection) -> std::result::Result<u32, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD],
            |r| r.get(0),
        )
        .optional()
        .map_err(|err| format!("could not read {METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD}: {err}"))?;
    let Some(raw) = raw else {
        return Ok(DEFAULT_OPENROUTER_WEEKLY_BUDGET_USD);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "unreadable {METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD} setting '{raw}'; expected a non-negative whole dollar amount"
        ));
    }
    trimmed.parse::<u32>().map_err(|_| {
        format!("unreadable {METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD} setting '{raw}'; value is out of range")
    })
}

fn enforcement_enabled(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT value FROM metadata WHERE key = ?1",
        [boss_feature_flags::OPENROUTER_WEEKLY_BUDGET_FLAG],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_none_or(|value| value != "false")
}

fn unavailable_status(window: WeekWindow, limit_usd: Option<u32>, reason: String) -> OpenRouterWeeklyBudgetStatus {
    OpenRouterWeeklyBudgetStatus::builder()
        .week_key(window.week_key)
        .maybe_limit_usd(limit_usd)
        .spend_incomplete(true)
        .state(OpenRouterBudgetState::Unavailable)
        .held(true)
        .reason(reason)
        .resets_at_epoch_s(window.resets_at_epoch_s)
        .build()
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
struct RunRow {
    id: String,
    run_model: Option<String>,
    execution_model: Option<String>,
    status: String,
    provider_never_reached: bool,
    created_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
struct ProviderRow {
    serving_provider: String,
    requests: i64,
    failed: i64,
    uncosted: i64,
    prompt_tokens: i64,
    cached_tokens: i64,
    cache_write_tokens: i64,
    completion_tokens: i64,
    reported_cost_nanos: i64,
}

#[derive(Debug, Clone, Copy, Default)]
struct PricedTokens {
    net_input: i64,
    cache_read: i64,
    output: i64,
}

impl PricedTokens {
    fn is_zero(self) -> bool {
        self.net_input == 0 && self.cache_read == 0 && self.output == 0
    }

    fn scaled(self, numerator: i64, denominator: i64) -> Self {
        if denominator <= 0 || numerator >= denominator {
            return self;
        }
        let scale = |value: i64| {
            let product = i128::from(value.max(0)).saturating_mul(i128::from(numerator.max(0)));
            i64::try_from(div_ceil_positive(product, i128::from(denominator))).unwrap_or(i64::MAX)
        };
        Self {
            net_input: scale(self.net_input),
            cache_read: scale(self.cache_read),
            output: scale(self.output),
        }
    }

    fn estimate_microusd(self, rates: TokenRatesMicroUsd) -> i64 {
        let micros = i128::from(self.net_input.max(0))
            .saturating_mul(rates.input)
            .saturating_add(i128::from(self.cache_read.max(0)).saturating_mul(rates.cache_read))
            .saturating_add(i128::from(self.output.max(0)).saturating_mul(rates.output));
        i64::try_from(div_ceil_positive(micros, MICROS_PER_MILLION)).unwrap_or(i64::MAX)
    }
}

fn run_tokens(run: &RunRow) -> PricedTokens {
    let input = run.input_tokens.unwrap_or(0);
    let cache_read = run.cache_read_tokens.unwrap_or(0);
    PricedTokens {
        net_input: input.saturating_sub(cache_read),
        cache_read,
        output: run.output_tokens.unwrap_or(0),
    }
}

fn provider_row_tokens(row: &ProviderRow) -> PricedTokens {
    PricedTokens {
        net_input: row
            .prompt_tokens
            .saturating_sub(row.cached_tokens)
            .saturating_sub(row.cache_write_tokens),
        cache_read: row.cached_tokens,
        output: row.completion_tokens,
    }
}

/// The model a run is priced at: the first recorded name the table knows. A run
/// that records no model is priced as DeepSeek. One that records only unknown
/// names is priced at the dearest model, so it cannot understate spend.
fn resolve_run_model(run: &RunRow) -> &'static OpenRouterModel {
    let mut recorded = [run.run_model.as_deref(), run.execution_model.as_deref()]
        .into_iter()
        .flatten()
        .filter(|model| !model.is_empty() && *model != "<synthetic>")
        .peekable();
    if recorded.peek().is_none() {
        return &openrouter_models::DEEPSEEK_FLASH;
    }
    recorded.find_map(openrouter_models::find).unwrap_or_else(dearest_model)
}

fn dearest_model() -> &'static OpenRouterModel {
    openrouter_models::OpenRouterModelId::ALL
        .iter()
        .map(|&model| openrouter_models::definition(model))
        .max_by_key(|model| {
            let rates = model.fallback_estimate_rates;
            (rates.output, rates.input)
        })
        .unwrap_or(&openrouter_models::DEEPSEEK_FLASH)
}

fn has_run_tokens(run: &RunRow) -> bool {
    [
        run.input_tokens,
        run.output_tokens,
        run.cache_creation_tokens,
        run.cache_read_tokens,
    ]
    .into_iter()
    .flatten()
    .any(|tokens| tokens > 0)
}

fn parse_required_timestamp(field: &str, run_id: &str, raw: &str) -> std::result::Result<i64, String> {
    parse_stored_timestamp(raw).ok_or_else(|| format!("unreadable {field} on run {run_id}: '{raw}'"))
}

fn parse_optional_run_timestamp(
    field: &str,
    run_id: &str,
    raw: Option<&str>,
) -> std::result::Result<Option<i64>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    parse_stored_timestamp(raw)
        .map(Some)
        .ok_or_else(|| format!("unreadable {field} on run {run_id}: '{raw}'"))
}

fn touches_week(run: &RunRow, window: &WeekWindow) -> std::result::Result<bool, String> {
    let created = parse_required_timestamp("created_at", &run.id, &run.created_at)?;
    let started = parse_optional_run_timestamp("started_at", &run.id, run.started_at.as_deref())?;
    let finished = parse_optional_run_timestamp("finished_at", &run.id, run.finished_at.as_deref())?;
    let start = started.unwrap_or(created);
    let ended_in_or_after_week = finished.is_none_or(|finished| finished >= window.start_epoch_s);
    Ok(start < window.resets_at_epoch_s && ended_in_or_after_week)
}

/// The read used while the week-scoped one is switched off: every run ever
/// made, filtered to the OpenRouter ones.
const ALL_RUNS_SQL: &str = "SELECT wr.id, wr.model, we.model, wr.status, wr.provider_never_reached,
                wr.created_at, wr.started_at, wr.finished_at,
                wr.input_tokens, wr.output_tokens, wr.cache_creation_tokens, wr.cache_read_tokens
           FROM work_runs wr
           JOIN work_executions we ON we.id = wr.execution_id
          WHERE we.driver = ?2
             OR (we.driver IS NULL AND EXISTS (
                 SELECT 1 FROM execution_driver_decisions d
                  WHERE d.execution_id = we.id AND d.driver = ?2
             ))
             OR EXISTS (
                 SELECT 1 FROM run_provider_requests gateway_rows
                  WHERE gateway_rows.run_id = wr.id AND gateway_rows.gateway = ?1
             )
          ORDER BY wr.id";

fn week_scoped_read_enabled(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT value FROM metadata WHERE key = ?1",
        [boss_feature_flags::OPENROUTER_WEEK_SCOPED_SPEND_READ_FLAG],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_none_or(|value| value != "false")
}

/// The OpenRouter runs that may touch `window`. The caller still applies
/// [`touches_week`].
fn query_runs(conn: &Connection, window: &WeekWindow, week_scoped: bool) -> Result<Vec<RunRow>> {
    let mut stmt = conn.prepare_cached(if week_scoped {
        crate::openrouter_run_index::WEEK_RUNS_SQL
    } else {
        ALL_RUNS_SQL
    })?;
    let bindings: [&dyn rusqlite::ToSql; 2] = if week_scoped {
        [&OPENROUTER_GATEWAY, &window.start_epoch_s]
    } else {
        [&OPENROUTER_GATEWAY, &DRIVER_SLUG_OPENROUTER]
    };
    let rows = stmt.query_map(bindings, |row| {
        Ok(RunRow {
            id: row.get(0)?,
            run_model: row.get(1)?,
            execution_model: row.get(2)?,
            status: row.get(3)?,
            provider_never_reached: row.get::<_, i64>(4)? != 0,
            created_at: row.get(5)?,
            started_at: row.get(6)?,
            finished_at: row.get(7)?,
            input_tokens: row.get(8)?,
            output_tokens: row.get(9)?,
            cache_creation_tokens: row.get(10)?,
            cache_read_tokens: row.get(11)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

/// Every OpenRouter request row, for the read used while the week-scoped one is
/// switched off.
const ALL_PROVIDER_ROWS_SQL: &str = "SELECT run_id, serving_provider, requests, failed, uncosted,
                prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens,
                reported_cost_nanos
           FROM run_provider_requests
          WHERE gateway = ?1";

/// The OpenRouter request rows, by run. The week-scoped read takes only those of
/// the runs [`query_runs`] selects for `window`.
fn query_provider_rows(
    conn: &Connection,
    window: &WeekWindow,
    week_scoped: bool,
) -> Result<HashMap<String, Vec<ProviderRow>>> {
    let mut stmt = conn.prepare_cached(if week_scoped {
        crate::openrouter_run_index::WEEK_PROVIDER_ROWS_SQL
    } else {
        ALL_PROVIDER_ROWS_SQL
    })?;
    let bindings: &[&dyn rusqlite::ToSql] = if week_scoped {
        &[&OPENROUTER_GATEWAY, &window.start_epoch_s]
    } else {
        &[&OPENROUTER_GATEWAY]
    };
    let mut by_run: HashMap<String, Vec<ProviderRow>> = HashMap::new();
    let rows = stmt.query_map(bindings, |row| {
        Ok((
            row.get::<_, String>(0)?,
            ProviderRow {
                serving_provider: row.get(1)?,
                requests: row.get(2)?,
                failed: row.get(3)?,
                uncosted: row.get(4)?,
                prompt_tokens: row.get(5)?,
                cached_tokens: row.get(6)?,
                cache_write_tokens: row.get(7)?,
                completion_tokens: row.get(8)?,
                reported_cost_nanos: row.get(9)?,
            },
        ))
    })?;
    for row in rows {
        let (run_id, provider) = row?;
        by_run.entry(run_id).or_default().push(provider);
    }
    Ok(by_run)
}

#[derive(Debug, Default)]
struct ModelSpendAccum {
    reported_nanos: i128,
    estimated_microusd: i128,
    reserved_microusd: i128,
    uncosted_runs: u32,
    unmeasured_runs: u32,
}

impl ModelSpendAccum {
    fn into_status(self, model: &'static OpenRouterModel) -> OpenRouterModelSpend {
        let reported_microusd = div_ceil_positive(self.reported_nanos, NANOS_PER_MICROUSD);
        let spent_microusd = reported_microusd
            .saturating_add(self.estimated_microusd)
            .saturating_add(self.reserved_microusd);
        OpenRouterModelSpend::builder()
            .model(model.spec.id)
            .display_name(model.spec.display_name)
            .spent_microusd(i64::try_from(spent_microusd).unwrap_or(i64::MAX))
            .reported_microusd(i64::try_from(reported_microusd).unwrap_or(i64::MAX))
            .estimated_microusd(i64::try_from(self.estimated_microusd).unwrap_or(i64::MAX))
            .reserved_microusd(i64::try_from(self.reserved_microusd).unwrap_or(i64::MAX))
            .uncosted_runs(self.uncosted_runs)
            .unmeasured_runs(self.unmeasured_runs)
            .build()
    }
}

fn evaluate_inner(conn: &Connection, now_epoch_s: i64, tz: WeekZone) -> Result<OpenRouterWeeklyBudgetStatus> {
    let window = week_window_in_tz(now_epoch_s, tz)?;
    let limit_usd = match load_limit_usd(conn) {
        Ok(limit) => limit,
        Err(reason) => return Ok(unavailable_status(window, None, reason)),
    };

    let mut reported_nanos: i128 = 0;
    let mut estimated_microusd: i128 = 0;
    let mut reserved_microusd: i128 = 0;
    let mut uncosted_runs: u32 = 0;
    let mut unmeasured_runs: u32 = 0;
    let week_scoped = week_scoped_read_enabled(conn);
    let mut by_model: BTreeMap<&'static str, ModelSpendAccum> = openrouter_models::OpenRouterModelId::ALL
        .iter()
        .map(|&id| (id.id(), ModelSpendAccum::default()))
        .collect();
    let runs = query_runs(conn, &window, week_scoped)?;
    let provider_rows_by_run = query_provider_rows(conn, &window, week_scoped)?;

    for run in runs {
        if !touches_week(&run, &window).map_err(anyhow::Error::msg)? {
            continue;
        }
        if run.provider_never_reached {
            continue;
        }
        let model = resolve_run_model(&run);
        let model_accum = by_model.entry(model.spec.id).or_default();
        let run_has_tokens = has_run_tokens(&run);
        let provider_rows = provider_rows_by_run.get(&run.id).map(Vec::as_slice).unwrap_or(&[]);
        if !provider_rows.is_empty() {
            let mut total_requests: i64 = 0;
            let mut total_failed: i64 = 0;
            let mut run_uncosted = false;
            let mut fallback_uncosted: i64 = 0;
            for row in provider_rows {
                let row_nanos = i128::from(row.reported_cost_nanos.max(0));
                reported_nanos = reported_nanos.saturating_add(row_nanos);
                model_accum.reported_nanos = model_accum.reported_nanos.saturating_add(row_nanos);
                total_requests = total_requests.saturating_add(row.requests);
                total_failed = total_failed.saturating_add(row.failed);
                if row.uncosted <= 0 {
                    continue;
                }
                run_uncosted = true;
                let row_tokens = provider_row_tokens(row);
                let row_successful = row.requests.saturating_sub(row.failed).max(1);
                // The row's own tokens are used where they change the price (the
                // host lists its own rates) or are the only ones there are.
                let host_priced = model.host_rates(&row.serving_provider).is_some();
                if !row_tokens.is_zero() && (host_priced || !run_has_tokens) {
                    let rates = model.estimate_rates(Some(&row.serving_provider));
                    let est = i128::from(
                        row_tokens
                            .scaled(row.uncosted.min(row_successful), row_successful)
                            .estimate_microusd(rates),
                    );
                    estimated_microusd = estimated_microusd.saturating_add(est);
                    model_accum.estimated_microusd = model_accum.estimated_microusd.saturating_add(est);
                } else {
                    fallback_uncosted = fallback_uncosted.saturating_add(row.uncosted);
                }
            }
            if run_uncosted {
                uncosted_runs = uncosted_runs.saturating_add(1);
                model_accum.uncosted_runs = model_accum.uncosted_runs.saturating_add(1);
            }
            if fallback_uncosted > 0 && run_has_tokens {
                let successful = total_requests.saturating_sub(total_failed).max(1);
                let rates = model.estimate_rates(None);
                let est = i128::from(
                    run_tokens(&run)
                        .scaled(fallback_uncosted.min(successful), successful)
                        .estimate_microusd(rates),
                );
                estimated_microusd = estimated_microusd.saturating_add(est);
                model_accum.estimated_microusd = model_accum.estimated_microusd.saturating_add(est);
            }
        } else if run_has_tokens {
            let rates = model.estimate_rates(None);
            let est = i128::from(run_tokens(&run).estimate_microusd(rates));
            estimated_microusd = estimated_microusd.saturating_add(est);
            model_accum.estimated_microusd = model_accum.estimated_microusd.saturating_add(est);
        } else {
            let run_is_finished = run.finished_at.is_some()
                || !matches!(
                    run.status.as_str(),
                    "starting" | "active" | "running" | "claimed" | "queued"
                );
            if run_is_finished {
                unmeasured_runs = unmeasured_runs.saturating_add(1);
                model_accum.unmeasured_runs = model_accum.unmeasured_runs.saturating_add(1);
                let res = i128::from(OPENROUTER_UNMEASURED_RUN_RESERVATION_MICROUSD);
                reserved_microusd = reserved_microusd.saturating_add(res);
                model_accum.reserved_microusd = model_accum.reserved_microusd.saturating_add(res);
            }
        }
    }

    let reported_microusd = div_ceil_positive(reported_nanos, NANOS_PER_MICROUSD);
    let spent_microusd = reported_microusd
        .saturating_add(estimated_microusd)
        .saturating_add(reserved_microusd);
    let reserved_microusd = i64::try_from(reserved_microusd).unwrap_or(i64::MAX);
    let estimated_microusd = i64::try_from(estimated_microusd).unwrap_or(i64::MAX);
    let reported_microusd = i64::try_from(reported_microusd).unwrap_or(i64::MAX);
    let spent_microusd = i64::try_from(spent_microusd).unwrap_or(i64::MAX);
    let limit_microusd = i128::from(limit_usd).saturating_mul(i128::from(MICROUSD_PER_USD));
    let spent_wide = i128::from(spent_microusd);
    let spent_text = OpenRouterWeeklyBudgetStatus::format_microusd(spent_microusd);
    let reset_text = format_epoch_iso8601(window.resets_at_epoch_s);
    let estimated_text = if estimated_microusd > 0 {
        format!(
            " includes {} estimated for missing cost;",
            OpenRouterWeeklyBudgetStatus::format_microusd(estimated_microusd)
        )
    } else {
        String::new()
    };
    let reservation_text = if unmeasured_runs > 0 {
        format!(
            " includes {} reserved for {} finished run(s) with no reported data;",
            OpenRouterWeeklyBudgetStatus::format_microusd(reserved_microusd),
            unmeasured_runs
        )
    } else {
        String::new()
    };

    let (state, held, reason) = if spent_wide >= limit_microusd {
        let reason = if limit_usd == 0 {
            format!(
                "OpenRouter weekly dollar limit is $0.00 (no new OpenRouter launches allowed; {spent_text} in OpenRouter-reported usage this week;{estimated_text}{reservation_text} resets {reset_text})."
            )
        } else {
            format!(
                "OpenRouter weekly dollar limit reached ({spent_text} / ${limit_usd}.00 in OpenRouter-reported usage;{estimated_text}{reservation_text} resets {reset_text})."
            )
        };
        (OpenRouterBudgetState::LimitReached, true, Some(reason))
    } else if limit_usd > 0
        && spent_wide.saturating_mul(100)
            >= limit_microusd.saturating_mul(i128::from(OPENROUTER_BUDGET_NEAR_LIMIT_PERCENT))
    {
        let pct = spent_wide.saturating_mul(100) / limit_microusd;
        (
            OpenRouterBudgetState::NearLimit,
            false,
            Some(format!(
                "OpenRouter spend is at {pct}% of the weekly dollar limit ({spent_text} / ${limit_usd}.00 in OpenRouter-reported usage;{estimated_text}{reservation_text} resets {reset_text})."
            )),
        )
    } else {
        (OpenRouterBudgetState::Ok, false, None)
    };

    let by_model_statuses: Vec<OpenRouterModelSpend> = openrouter_models::OpenRouterModelId::ALL
        .iter()
        .map(|&id| {
            let model = openrouter_models::definition(id);
            by_model.remove(id.id()).unwrap_or_default().into_status(model)
        })
        .collect();

    Ok(OpenRouterWeeklyBudgetStatus::builder()
        .week_key(window.week_key)
        .limit_usd(limit_usd)
        .spent_microusd(spent_microusd)
        .reported_microusd(reported_microusd)
        .estimated_microusd(estimated_microusd)
        .reserved_microusd(reserved_microusd)
        .state(state)
        .held(held)
        .maybe_reason(reason)
        .resets_at_epoch_s(window.resets_at_epoch_s)
        .uncosted_runs(uncosted_runs)
        .unmeasured_runs(unmeasured_runs)
        .by_model(by_model_statuses)
        .build())
}

/// Recent OpenRouter request and throttling totals grouped by `(model, serving_provider)`.
pub(crate) fn recent_host_throttling(conn: &Connection, now_epoch_s: i64) -> Result<Vec<OpenRouterHostThrottleStats>> {
    let cutoff = now_epoch_s.saturating_sub(i64::from(OPENROUTER_STATS_WINDOW_DAYS) * 86_400);
    let mut stmt = conn.prepare_cached(
        "SELECT wr.id, wr.model, we.model, wr.created_at, wr.started_at, wr.finished_at,
                p.serving_provider, p.requests, p.throttled, p.failed
           FROM run_provider_requests p
           JOIN work_runs wr ON wr.id = p.run_id
           JOIN work_executions we ON we.id = wr.execution_id
          WHERE p.gateway = ?1",
    )?;
    let mut totals: BTreeMap<(String, String), (u64, u64, u64)> = BTreeMap::new();
    let rows = stmt.query_map(params![OPENROUTER_GATEWAY], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, i64>(8)?,
            row.get::<_, i64>(9)?,
        ))
    })?;
    for row in rows {
        let (
            run_id,
            run_model,
            exec_model,
            created_at,
            started_at,
            finished_at,
            serving_provider,
            requests,
            throttled,
            failed,
        ) = row?;
        let created = parse_stored_timestamp(&created_at);
        let started = started_at.as_deref().and_then(parse_stored_timestamp);
        let finished = finished_at.as_deref().and_then(parse_stored_timestamp);
        let activity_epoch = finished.or(started).or(created);
        let Some(epoch) = activity_epoch else {
            tracing::debug!(run_id, "skipping run with unreadable timestamp in throttling stats");
            continue;
        };
        if epoch < cutoff {
            continue;
        }
        let model = [run_model.as_deref(), exec_model.as_deref()]
            .into_iter()
            .flatten()
            .filter(|name| !name.is_empty() && *name != "<synthetic>")
            .find_map(openrouter_models::find)
            .map_or("", |def| def.spec.id)
            .to_owned();
        let entry = totals.entry((model, serving_provider)).or_default();
        entry.0 = entry.0.saturating_add(u64::try_from(requests.max(0)).unwrap_or(0));
        entry.1 = entry.1.saturating_add(u64::try_from(throttled.max(0)).unwrap_or(0));
        entry.2 = entry.2.saturating_add(u64::try_from(failed.max(0)).unwrap_or(0));
    }
    let mut stats: Vec<OpenRouterHostThrottleStats> = totals
        .into_iter()
        .map(|((model, serving_provider), (requests, throttled, failed))| {
            OpenRouterHostThrottleStats::builder()
                .model(model)
                .serving_provider(serving_provider)
                .requests(requests)
                .throttled(throttled)
                .failed(failed)
                .window_days(OPENROUTER_STATS_WINDOW_DAYS)
                .build()
        })
        .collect();
    stats.sort_by(|a, b| {
        b.throttled
            .cmp(&a.throttled)
            .then_with(|| b.requests.cmp(&a.requests))
            .then_with(|| a.model.cmp(&b.model))
            .then_with(|| a.serving_provider.cmp(&b.serving_provider))
    });
    Ok(stats)
}

pub(crate) fn evaluate(conn: &Connection, now_epoch_s: i64, tz: WeekZone) -> OpenRouterWeeklyBudgetStatus {
    let status = match evaluate_inner(conn, now_epoch_s, tz) {
        Ok(status) => status,
        Err(err) => {
            let window = week_window_in_tz(now_epoch_s, tz).unwrap_or_else(|_| WeekWindow {
                week_key: "unknown".to_owned(),
                start_epoch_s: now_epoch_s,
                resets_at_epoch_s: now_epoch_s.saturating_add(OPENROUTER_WEEKLY_BUDGET_UNAVAILABLE_RECHECK_SECS),
            });
            let limit_usd = load_limit_usd(conn).ok();
            unavailable_status(
                window,
                limit_usd,
                format!("Cannot establish OpenRouter weekly spend: {err:#}. Failing closed."),
            )
        }
    };
    if enforcement_enabled(conn) {
        return status;
    }
    OpenRouterWeeklyBudgetStatus {
        state: OpenRouterBudgetState::Ok,
        held: false,
        reason: None,
        ..status
    }
}

pub(crate) fn active_wait(
    conn: &Connection,
    now_epoch_s: i64,
    split: Option<boss_protocol::DriverTrafficSplit>,
) -> Option<DriverAllocationWait> {
    let status = evaluate(conn, now_epoch_s, WeekZone::Local);
    if !status.held {
        return None;
    }
    let until_epoch_s = match status.state {
        OpenRouterBudgetState::LimitReached if status.limit_usd != Some(0) => status.resets_at_epoch_s,
        _ => now_epoch_s.saturating_add(OPENROUTER_WEEKLY_BUDGET_UNAVAILABLE_RECHECK_SECS),
    };
    let message = status
        .reason
        .unwrap_or_else(|| "OpenRouter weekly dollar limit is holding new launches.".to_owned());
    Some(
        DriverAllocationWait::builder()
            .drivers(vec![DRIVER_SLUG_OPENROUTER.to_owned()])
            .until_epoch_s(until_epoch_s)
            .maybe_split(split)
            .openrouter_budget(message)
            .build(),
    )
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn openrouter_weekly_budget_status(&self) -> Result<OpenRouterWeeklyBudgetStatus> {
        let conn = self.connect()?;
        Ok(evaluate(
            &conn,
            boss_engine_utils::epoch_time::now_epoch_secs(),
            WeekZone::Local,
        ))
    }

    pub fn set_openrouter_weekly_budget_usd(&self, limit_usd: u32) -> Result<OpenRouterWeeklyBudgetStatus> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD, limit_usd.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(evaluate(
            &conn,
            boss_engine_utils::epoch_time::now_epoch_secs(),
            WeekZone::Local,
        ))
    }

    pub fn set_openrouter_weekly_budget_enforcement(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![boss_feature_flags::OPENROUTER_WEEKLY_BUDGET_FLAG, enabled.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::open_db;
    use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_OPENROUTER_BUDGET;
    use boss_protocol::DRIVER_SLUG_BEDROCK;
    use chrono::{FixedOffset, TimeZone};

    fn utc() -> FixedOffset {
        FixedOffset::east_opt(0).unwrap()
    }

    fn at(year: i32, month: u32, day: u32, hour: u32) -> i64 {
        utc()
            .with_ymd_and_hms(year, month, day, hour, 0, 0)
            .single()
            .unwrap()
            .timestamp()
    }

    fn now() -> i64 {
        at(2026, 12, 30, 12)
    }

    fn insert_exec(conn: &Connection, id: &str, driver: Option<&str>) {
        conn.execute(
            "INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, driver)
             VALUES (?1, ?2, 'chore_implementation', 'completed', 'repo', '100', ?3)",
            params![id, format!("item-{id}"), driver],
        )
        .unwrap();
    }

    fn insert_run(
        conn: &Connection,
        id: &str,
        exec_id: &str,
        status: &str,
        times: (i64, Option<i64>, Option<i64>),
        tokens: Option<(i64, i64, i64, i64)>,
        provider_never_reached: bool,
    ) {
        let (created, started, finished) = times;
        conn.execute(
            "INSERT INTO work_runs(
                 id, execution_id, agent_id, status, created_at, started_at, finished_at,
                 input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                 provider_never_reached
             ) VALUES (?1, ?2, 'agent', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                exec_id,
                status,
                created.to_string(),
                started.map(|at| at.to_string()),
                finished.map(|at| at.to_string()),
                tokens.map(|t| t.0),
                tokens.map(|t| t.1),
                tokens.map(|t| t.2),
                tokens.map(|t| t.3),
                i64::from(provider_never_reached),
            ],
        )
        .unwrap();
    }

    fn insert_provider(
        conn: &Connection,
        run_id: &str,
        requests: i64,
        failed: i64,
        uncosted: i64,
        tokens: (i64, i64, i64, i64),
        reported_cost_nanos: i64,
    ) {
        let (prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens) = tokens;
        conn.execute(
            "INSERT INTO run_provider_requests(
                 run_id, gateway, serving_provider, requests, throttled, failed, uncosted,
                 prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens,
                 reported_cost_nanos
             ) VALUES (?1, 'openrouter', 'test/fp8', ?2, 0, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                run_id,
                requests,
                failed,
                uncosted,
                prompt_tokens,
                cached_tokens,
                cache_write_tokens,
                completion_tokens,
                reported_cost_nanos,
            ],
        )
        .unwrap();
    }

    fn status_at(db: &WorkDb, now: i64) -> OpenRouterWeeklyBudgetStatus {
        let conn = db.connect().unwrap();
        evaluate(&conn, now, WeekZone::Fixed(utc()))
    }

    fn set_limit(db: &WorkDb, limit: u32) {
        db.set_metadata(METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD, &limit.to_string())
            .unwrap();
    }

    fn cost_nanos(usd: i64) -> i64 {
        usd.saturating_mul(1_000_000_000)
    }

    #[test]
    fn default_limit_is_ten_and_below_near_at_and_over_states_are_exact() {
        let (_dir, db) = open_db();
        insert_exec(&db.connect().unwrap(), "exec", Some(DRIVER_SLUG_OPENROUTER));
        let window = week_window_in_tz(now(), WeekZone::Fixed(utc())).unwrap();
        assert_eq!(window.week_key, "2026-12-28");
        assert_eq!(window.start_epoch_s, at(2026, 12, 28, 0));
        assert_eq!(window.resets_at_epoch_s, at(2027, 1, 4, 0));

        let initial = status_at(&db, now());
        assert_eq!(initial.limit_usd, Some(10));
        assert_eq!(initial.state, OpenRouterBudgetState::Ok);
        assert_eq!(initial.spent_microusd, Some(0));

        for (cost_usd, limit, expected) in [
            (8, 10, OpenRouterBudgetState::Ok),
            (9, 10, OpenRouterBudgetState::NearLimit),
            (10, 10, OpenRouterBudgetState::LimitReached),
            (11, 10, OpenRouterBudgetState::LimitReached),
            (0, 0, OpenRouterBudgetState::LimitReached),
        ] {
            let (_dir, db) = open_db();
            let conn = db.connect().unwrap();
            insert_exec(&conn, "exec", Some(DRIVER_SLUG_OPENROUTER));
            insert_run(
                &conn,
                "run",
                "exec",
                "completed",
                (now() - 100, Some(now() - 100), Some(now())),
                None,
                false,
            );
            insert_provider(&conn, "run", 1, 0, 0, (0, 0, 0, 0), cost_nanos(cost_usd));
            drop(conn);
            set_limit(&db, limit);
            let status = status_at(&db, now());
            assert_eq!(status.state, expected, "cost={cost_usd} limit={limit}: {status:?}");
            assert_eq!(status.held, expected == OpenRouterBudgetState::LimitReached);
            assert_eq!(status.spent_microusd, Some(cost_usd * 1_000_000));
        }
    }

    #[test]
    fn unreadable_limit_and_database_errors_fail_closed() {
        let (_dir, db) = open_db();
        db.set_metadata(METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD, "ten")
            .unwrap();
        let status = status_at(&db, now());
        assert_eq!(status.state, OpenRouterBudgetState::Unavailable);
        assert!(status.held);
        assert!(status.reason.as_deref().unwrap().contains("unreadable"));

        let (_dir, db) = open_db();
        db.connect()
            .unwrap()
            .execute("DROP TABLE run_provider_requests", [])
            .unwrap();
        let status = status_at(&db, now());
        assert_eq!(status.state, OpenRouterBudgetState::Unavailable);
        assert!(status.held);
        assert!(status.reason.as_deref().unwrap().contains("Cannot establish"));
    }

    #[test]
    fn two_failed_starts_do_not_hold_and_unmarked_finished_runs_reserve_fifty_cents() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_exec(&conn, "exec", Some(DRIVER_SLUG_OPENROUTER));
        for run in ["failed-a", "failed-b"] {
            insert_run(
                &conn,
                run,
                "exec",
                "failed",
                (now() - 100, Some(now() - 100), Some(now())),
                None,
                true,
            );
        }
        drop(conn);
        let status = status_at(&db, now());
        assert_eq!(status.spent_microusd, Some(0));
        assert_eq!(status.unmeasured_runs, 0);
        assert_eq!(status.state, OpenRouterBudgetState::Ok);

        let conn = db.connect().unwrap();
        for run in ["unknown-a", "unknown-b"] {
            insert_run(
                &conn,
                run,
                "exec",
                "failed",
                (now() - 100, Some(now() - 100), Some(now())),
                None,
                false,
            );
        }
        drop(conn);
        let status = status_at(&db, now());
        assert_eq!(
            status.spent_microusd,
            Some(2 * OPENROUTER_UNMEASURED_RUN_RESERVATION_MICROUSD)
        );
        assert_eq!(status.unmeasured_runs, 2);
        assert_eq!(
            status.reserved_microusd,
            Some(2 * OPENROUTER_UNMEASURED_RUN_RESERVATION_MICROUSD)
        );
        assert_eq!(status.state, OpenRouterBudgetState::Ok);
    }

    #[test]
    fn uncosted_responses_are_priced_at_the_dearest_approved_endpoint() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_exec(&conn, "exec", Some(DRIVER_SLUG_OPENROUTER));
        insert_run(
            &conn,
            "run",
            "exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            Some((2_000_000, 2_000_000, 0, 0)),
            false,
        );
        insert_provider(&conn, "run", 2, 0, 1, (0, 0, 0, 0), 0);
        drop(conn);
        let status = status_at(&db, now());
        assert_eq!(status.reported_microusd, Some(0));
        assert_eq!(status.estimated_microusd, Some(475_000));
        assert_eq!(status.spent_microusd, Some(475_000));
        assert_eq!(status.uncosted_runs, 1);
        assert_eq!(status.state, OpenRouterBudgetState::Ok);
    }

    #[test]
    fn row_tokens_are_used_when_a_costed_run_has_no_work_run_tokens() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_exec(&conn, "exec", Some(DRIVER_SLUG_OPENROUTER));
        insert_run(
            &conn,
            "run",
            "exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            None,
            false,
        );
        insert_provider(&conn, "run", 1, 0, 1, (1_000_000, 900_000, 0, 100_000), 0);
        drop(conn);
        let status = status_at(&db, now());
        assert_eq!(status.estimated_microusd, Some(49_750));
        assert_eq!(status.spent_microusd, Some(49_750));
    }

    #[test]
    fn tokens_without_request_rows_are_estimated_and_inflight_rows_count() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_exec(&conn, "exec", Some(DRIVER_SLUG_OPENROUTER));
        insert_run(
            &conn,
            "run",
            "exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            Some((1_000_000, 1_000_000, 0, 0)),
            false,
        );
        drop(conn);
        let status = status_at(&db, now());
        assert_eq!(status.estimated_microusd, Some(475_000));
        assert_eq!(status.spent_microusd, Some(475_000));

        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_exec(&conn, "exec", Some(DRIVER_SLUG_OPENROUTER));
        insert_run(
            &conn,
            "run",
            "exec",
            "active",
            (now() - 100, Some(now() - 100), None),
            None,
            false,
        );
        insert_provider(&conn, "run", 1, 0, 0, (0, 0, 0, 0), cost_nanos(2));
        drop(conn);
        assert_eq!(status_at(&db, now()).spent_microusd, Some(2_000_000));
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE run_provider_requests SET reported_cost_nanos = ?2 WHERE run_id = ?1",
            params!["run", cost_nanos(3)],
        )
        .unwrap();
        drop(conn);
        assert_eq!(status_at(&db, now()).spent_microusd, Some(3_000_000));
    }

    #[test]
    fn a_run_crossing_the_week_boundary_counts_in_both_weeks() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_exec(&conn, "exec", Some(DRIVER_SLUG_OPENROUTER));
        let monday = at(2027, 1, 4, 0);
        insert_run(
            &conn,
            "cross",
            "exec",
            "completed",
            (monday - 1, Some(monday - 1), Some(monday + 1)),
            None,
            false,
        );
        insert_provider(&conn, "cross", 1, 0, 0, (0, 0, 0, 0), cost_nanos(3));
        insert_run(
            &conn,
            "old",
            "exec",
            "completed",
            (
                at(2026, 12, 20, 0),
                Some(at(2026, 12, 20, 0)),
                Some(at(2026, 12, 21, 0)),
            ),
            None,
            false,
        );
        insert_provider(&conn, "old", 1, 0, 0, (0, 0, 0, 0), cost_nanos(7));
        drop(conn);

        let current = status_at(&db, at(2027, 1, 6, 12));
        assert_eq!(current.week_key, "2027-01-04");
        assert_eq!(current.spent_microusd, Some(3_000_000));
        let previous = status_at(&db, at(2027, 1, 3, 12));
        assert_eq!(previous.week_key, "2026-12-28");
        assert_eq!(previous.spent_microusd, Some(3_000_000));

        set_limit(&db, 3);
        let held = status_at(&db, at(2027, 1, 6, 12));
        assert_eq!(held.state, OpenRouterBudgetState::LimitReached);
        assert_eq!(held.resets_at_epoch_s, at(2027, 1, 11, 0));
        let next_week = status_at(&db, at(2027, 1, 13, 12));
        assert_eq!(next_week.week_key, "2027-01-11");
        assert_eq!(next_week.spent_microusd, Some(0));
        assert_eq!(next_week.state, OpenRouterBudgetState::Ok);
        assert!(!next_week.held);
    }

    #[test]
    fn limit_zero_unreadable_limit_and_kill_switch_drive_the_wait() {
        let (_dir, db) = open_db();
        set_limit(&db, 0);
        {
            let conn = db.connect().unwrap();
            let wait = crate::openrouter_budget::active_wait(&conn, now(), None).unwrap();
            assert_eq!(wait.wait_source(), DISPATCH_WAIT_REASON_OPENROUTER_BUDGET);
            let err = crate::driver_exhaustion::available_drivers(&conn, &[DRIVER_SLUG_OPENROUTER], None).unwrap_err();
            let wait = err.downcast_ref::<DriverAllocationWait>().unwrap();
            assert_eq!(wait.wait_source(), DISPATCH_WAIT_REASON_OPENROUTER_BUDGET);
            assert!(wait.to_string().contains("$0.00"));
        }

        set_limit(&db, 10);
        {
            let conn = db.connect().unwrap();
            assert!(crate::openrouter_budget::active_wait(&conn, now(), None).is_none());
        }
        set_limit(&db, 0);
        db.set_metadata(boss_feature_flags::OPENROUTER_WEEKLY_BUDGET_FLAG, "false")
            .unwrap();
        let status = status_at(&db, now());
        assert_eq!(status.state, OpenRouterBudgetState::Ok);
        assert!(!status.held);
        {
            let conn = db.connect().unwrap();
            assert!(crate::openrouter_budget::active_wait(&conn, now(), None).is_none());
            assert!(crate::driver_exhaustion::available_drivers(&conn, &[DRIVER_SLUG_OPENROUTER], None).is_ok());
        }

        db.set_metadata(boss_feature_flags::OPENROUTER_WEEKLY_BUDGET_FLAG, "true")
            .unwrap();
        let conn = db.connect().unwrap();
        assert!(crate::openrouter_budget::active_wait(&conn, now(), None).is_some());
    }

    #[test]
    fn openrouter_spend_is_independent_of_bedrock() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_exec(&conn, "openrouter-exec", Some(DRIVER_SLUG_OPENROUTER));
        insert_run(
            &conn,
            "openrouter-run",
            "openrouter-exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            None,
            false,
        );
        insert_provider(&conn, "openrouter-run", 1, 0, 0, (0, 0, 0, 0), cost_nanos(20));
        insert_exec(&conn, "bedrock-exec", Some(DRIVER_SLUG_BEDROCK));
        insert_run(
            &conn,
            "bedrock-run",
            "bedrock-exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            None,
            true,
        );
        drop(conn);
        let status = status_at(&db, now());
        assert_eq!(status.spent_microusd, Some(20_000_000));
        assert_eq!(status.state, OpenRouterBudgetState::LimitReached);
        assert_eq!(db.bedrock_monthly_budget_status().unwrap().spent_microusd, Some(0));
    }

    #[test]
    fn ergo_and_deepseek_share_the_weekly_limit_with_model_and_host_rates() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        let insert_model_exec = |id: &str, model: &str| {
            conn.execute(
                "INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, driver, model)
                 VALUES (?1, ?2, 'chore_implementation', 'completed', 'repo', '100', ?3, ?4)",
                params![id, format!("item-{id}"), DRIVER_SLUG_OPENROUTER, model],
            )
            .unwrap();
        };
        let insert_host_provider =
            |run_id: &str, host: &str, uncosted: i64, tokens: (i64, i64, i64, i64), cost: i64| {
                conn.execute(
                    "INSERT INTO run_provider_requests(
                     run_id, gateway, serving_provider, requests, throttled, failed, uncosted,
                     prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens,
                     reported_cost_nanos
                 ) VALUES (?1, 'openrouter', ?2, 1, 0, 0, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![run_id, host, uncosted, tokens.0, tokens.1, tokens.2, tokens.3, cost],
                )
                .unwrap();
            };

        // 1. DeepSeek reported cost: $3.00
        insert_model_exec("ds-exec", openrouter_models::DEEPSEEK_FLASH_MODEL);
        insert_run(
            &conn,
            "ds-run",
            "ds-exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            None,
            false,
        );
        insert_host_provider("ds-run", "Morph", 0, (0, 0, 0, 0), cost_nanos(3));

        // 2. Ergo reported cost: $4.00
        insert_model_exec("ergo-reported-exec", openrouter_models::ERGO_MODEL);
        insert_run(
            &conn,
            "ergo-reported-run",
            "ergo-reported-exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            None,
            false,
        );
        insert_host_provider("ergo-reported-run", "Reka", 0, (0, 0, 0, 0), cost_nanos(4));

        // 3. Ergo uncosted response from InferenceNet ($0.90/$0.03/$2.10 per M):
        //    100k net input ($0.09) + 900k cached ($0.027) + 100k output ($0.21) = $0.327
        insert_model_exec("ergo-host-exec", openrouter_models::ERGO_MODEL);
        insert_run(
            &conn,
            "ergo-host-run",
            "ergo-host-exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            None,
            false,
        );
        insert_host_provider("ergo-host-run", "InferenceNet", 1, (1_000_000, 900_000, 0, 100_000), 0);

        // 4. Ergo run without request rows (dearest approved host: $1.00/$0.03/$3.00 per M):
        //    1M net input ($1.00) + 1M output ($3.00) = $4.00
        insert_model_exec("ergo-tokens-exec", openrouter_models::ERGO_MODEL);
        insert_run(
            &conn,
            "ergo-tokens-run",
            "ergo-tokens-exec",
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            Some((1_000_000, 1_000_000, 0, 0)),
            false,
        );
        drop(conn);

        let status = status_at(&db, now());
        assert_eq!(status.reported_microusd, Some(7_000_000));
        assert_eq!(status.estimated_microusd, Some(4_327_000));
        assert_eq!(status.spent_microusd, Some(11_327_000));
        assert_eq!(status.uncosted_runs, 1);
        assert_eq!(status.state, OpenRouterBudgetState::LimitReached);
        assert!(status.held);
    }

    fn insert_model_run(
        conn: &Connection,
        id: &str,
        run_model: &str,
        execution_model: &str,
        tokens: Option<(i64, i64, i64, i64)>,
    ) {
        let exec_id = format!("{id}-exec");
        conn.execute(
            "INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, driver, model)
             VALUES (?1, ?2, 'chore_implementation', 'completed', 'repo', '100', ?3, ?4)",
            params![exec_id, format!("item-{id}"), DRIVER_SLUG_OPENROUTER, execution_model],
        )
        .unwrap();
        insert_run(
            conn,
            id,
            &exec_id,
            "completed",
            (now() - 100, Some(now() - 100), Some(now())),
            tokens,
            false,
        );
        conn.execute("UPDATE work_runs SET model = ?2 WHERE id = ?1", params![id, run_model])
            .unwrap();
    }

    fn insert_host_row(
        conn: &Connection,
        run_id: &str,
        host: &str,
        uncosted: i64,
        tokens: (i64, i64, i64),
        cost_nanos: i64,
    ) {
        conn.execute(
            "INSERT INTO run_provider_requests(
                 run_id, gateway, serving_provider, requests, throttled, failed, uncosted,
                 prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens,
                 reported_cost_nanos
             ) VALUES (?1, 'openrouter', ?2, 1, 0, 0, ?3, ?4, ?5, 0, ?6, ?7)",
            params![run_id, host, uncosted, tokens.0, tokens.1, tokens.2, cost_nanos],
        )
        .unwrap();
    }

    #[test]
    fn an_uncosted_response_uses_its_host_rates_even_when_the_run_has_token_totals() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        // InferenceNet: 100k net input at $0.90, 900k cached at $0.03,
        // 100k output at $2.10 per million = $0.327.
        insert_model_run(
            &conn,
            "matching",
            openrouter_models::ERGO_MODEL,
            openrouter_models::ERGO_MODEL,
            Some((1_000_000, 100_000, 0, 900_000)),
        );
        insert_host_row(&conn, "matching", "InferenceNet", 1, (1_000_000, 900_000, 100_000), 0);
        drop(conn);
        let status = status_at(&db, now());
        assert_eq!(status.estimated_microusd, Some(327_000));
        assert_eq!(status.spent_microusd, Some(327_000));
    }

    #[test]
    fn costed_and_uncosted_hosts_in_one_run_are_each_counted_once() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_model_run(
            &conn,
            "mixed",
            openrouter_models::ERGO_MODEL,
            openrouter_models::ERGO_MODEL,
            Some((2_000_000, 200_000, 0, 1_800_000)),
        );
        insert_host_row(&conn, "mixed", "Reka", 0, (1_000_000, 900_000, 100_000), cost_nanos(2));
        insert_host_row(&conn, "mixed", "InferenceNet", 1, (1_000_000, 900_000, 100_000), 0);
        drop(conn);
        let status = status_at(&db, now());
        assert_eq!(status.reported_microusd, Some(2_000_000));
        assert_eq!(status.estimated_microusd, Some(327_000));
        assert_eq!(status.spent_microusd, Some(2_327_000));
    }

    #[test]
    fn unrecorded_and_unrecognized_models_are_priced_without_understating() {
        // (run model, execution model, model it must be priced as)
        for (run_model, execution_model, priced_as) in [
            (
                "vendor/unknown",
                openrouter_models::DEEPSEEK_FLASH_MODEL,
                &openrouter_models::DEEPSEEK_FLASH,
            ),
            ("vendor/unknown", "vendor/other", &openrouter_models::ERGO),
            ("", "vendor/other", &openrouter_models::ERGO),
            ("<synthetic>", "", &openrouter_models::DEEPSEEK_FLASH),
        ] {
            let (_dir, db) = open_db();
            let conn = db.connect().unwrap();
            insert_model_run(
                &conn,
                "run",
                run_model,
                execution_model,
                Some((1_000_000, 1_000_000, 0, 0)),
            );
            drop(conn);
            let rates = priced_as.fallback_estimate_rates;
            assert_eq!(
                status_at(&db, now()).estimated_microusd.map(i128::from),
                Some(rates.input + rates.output),
                "{run_model:?} / {execution_model:?}",
            );
        }
    }
}
