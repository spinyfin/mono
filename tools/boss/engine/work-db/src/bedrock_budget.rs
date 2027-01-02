//! Monthly US-dollar spending cap for the pay-per-token Amazon Bedrock driver.
//!
//! Spend is an **estimate at API list price** (via `boss-cost-pricing`), never
//! the AWS bill. The limit is whole US dollars stored in
//! `metadata['bedrock_monthly_budget_usd']` (default `200`; `0` stops all new
//! Bedrock launches; there is no unlimited value).
//!
//! Enforcement is switched by the default-on `bedrock_monthly_budget` flag (an
//! emergency off switch), is fail-closed, and is completely independent of
//! `bedrock_concurrency_cap`:
//! - Unreadable budget metadata, database or timestamp errors, unpriced
//!   Bedrock models, partial token records, `usage_unavailable`, or an
//!   in-progress run with no tokens past `BEDROCK_PENDING_RUN_GRACE_SECS` all
//!   hold new Bedrock launches with an explicit reason.
//! - A launched run with no recorded tokens that is either still inside the
//!   grace window or already finished is charged
//!   `BEDROCK_UNMEASURED_RUN_RESERVATION_MICROUSD` toward the month, so it
//!   neither counts as free nor holds Bedrock indefinitely.
//! - Runs recorded as never having reached their provider
//!   (`work_runs.provider_never_reached`), with no transcript and no tokens,
//!   count as zero. Nothing else does: an execution's `started_at` is set before
//!   the worker launches and cleared by retries, so it is not evidence.
//!
//! Month-boundary attribution uses `bedrock_monthly_usage(run_id, month_key)`
//! recorded on each `set_run_cost_snapshot` update in the host's local time
//! zone. Pre-existing runs with no `bedrock_monthly_usage` rows fall back to
//! `work_runs`, dated by `usage_updated_at`, then `started_at`, then
//! `created_at`.

use std::collections::BTreeSet;

use boss_cost_pricing::RateTableUsdEstimator;
use boss_engine_utils::iso8601::{format_epoch_iso8601, parse_stored_timestamp};
use boss_protocol::{
    BEDROCK_BUDGET_NEAR_LIMIT_PERCENT, BedrockBudgetState, BedrockMonthlyBudgetStatus,
    DEFAULT_BEDROCK_MONTHLY_BUDGET_USD, DRIVER_SLUG_BEDROCK, DriverTokenUsage, MICROUSD_PER_USD, MIXED_MODEL_SENTINEL,
};
use boss_usage_report::{PricedTokens, RunTokens, UsdEstimator, normalise_run_tokens};
#[cfg(test)]
use chrono::{Datelike, FixedOffset, NaiveDate, TimeZone};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::*;

pub const METADATA_KEY_BEDROCK_MONTHLY_BUDGET_USD: &str = "bedrock_monthly_budget_usd";
pub const BEDROCK_MONTHLY_USAGE_MIGRATION_ID: &str = "20261223_1655_bedrock_monthly_usage";
pub const BEDROCK_DRIVER_INDEXES_MIGRATION_ID: &str = "20261228_1200_bedrock_budget_driver_indexes";
/// Recheck interval for fail-closed holds that are not resolved solely by
/// waiting for the calendar month rollover (e.g. usage capture off).
pub const BEDROCK_BUDGET_UNAVAILABLE_RECHECK_SECS: i64 = 60;
const MAX_NAMED_RUNS: usize = 5;
/// A live run with no recorded tokens yet is treated as pending for this long
/// after it started: its first usage record only lands after its first
/// completed model step. Past the window it fails closed.
pub const BEDROCK_PENDING_RUN_GRACE_SECS: i64 = 15 * 60;
/// Worst-case list-price estimate charged to the month for each launched run
/// that has no recorded tokens: a pending run inside the grace window, or a
/// finished run that ended before reporting any usage. The reservation keeps
/// the dollar limit enforced without holding Bedrock for the rest of the month;
/// raising the limit or a month rollover releases it.
pub const BEDROCK_UNMEASURED_RUN_RESERVATION_MICROUSD: i64 = 5 * MICROUSD_PER_USD;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS bedrock_monthly_usage (
             run_id TEXT NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,
             month_key TEXT NOT NULL,
             model TEXT,
             input_tokens INTEGER NOT NULL DEFAULT 0,
             output_tokens INTEGER NOT NULL DEFAULT 0,
             cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
             cache_read_tokens INTEGER NOT NULL DEFAULT 0,
             recorded_at INTEGER NOT NULL,
             PRIMARY KEY (run_id, month_key)
         );
         CREATE INDEX IF NOT EXISTS bedrock_monthly_usage_month_idx
             ON bedrock_monthly_usage(month_key);",
    )?;
    Ok(())
}

/// Indexes that let the monthly spend read start from Bedrock executions
/// instead of walking every run. One serves executions whose own driver is
/// Bedrock; the other serves executions whose driver is unset and whose
/// allocation decision chose Bedrock.
pub(super) fn migrate_driver_indexes(conn: &Connection) -> Result<()> {
    crate::recurring_read_indexes::apply_with_stat1_guard(
        conn,
        "CREATE INDEX IF NOT EXISTS work_executions_driver_idx
             ON work_executions(driver);
         CREATE INDEX IF NOT EXISTS execution_driver_decisions_driver_idx
             ON execution_driver_decisions(driver);",
        "ANALYZE work_executions_driver_idx;
         ANALYZE execution_driver_decisions_driver_idx;",
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MonthWindow {
    pub(crate) month_key: String,
    pub(crate) start_epoch_s: i64,
    pub(crate) resets_at_epoch_s: i64,
}

#[cfg(test)]
fn local_midnight_epoch_s<Tz: TimeZone>(year: i32, month: u32, tz: &Tz) -> Result<i64> {
    let date = NaiveDate::from_ymd_opt(year, month, 1)
        .with_context(|| format!("invalid calendar month start: {year:04}-{month:02}"))?;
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
    anyhow::bail!("could not resolve local midnight for {year:04}-{month:02}")
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum MonthZone {
    Local,
    #[cfg(test)]
    Fixed(FixedOffset),
}

pub(crate) fn month_window_in_tz(now_epoch_s: i64, tz: MonthZone) -> Result<MonthWindow> {
    match tz {
        MonthZone::Local => {
            let (month_key, start_epoch_s, resets_at_epoch_s) =
                boss_engine_utils::format_local::local_month_window(now_epoch_s)
                    .with_context(|| format!("timestamp out of range for local time zone: {now_epoch_s}"))?;
            Ok(MonthWindow {
                month_key,
                start_epoch_s,
                resets_at_epoch_s,
            })
        }
        #[cfg(test)]
        MonthZone::Fixed(offset) => {
            let dt = offset
                .timestamp_opt(now_epoch_s, 0)
                .single()
                .with_context(|| format!("timestamp out of range for fixed offset: {now_epoch_s}"))?;
            let year = dt.year();
            let month = dt.month();
            let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
            Ok(MonthWindow {
                month_key: format!("{year:04}-{month:02}"),
                start_epoch_s: local_midnight_epoch_s(year, month, &offset)?,
                resets_at_epoch_s: local_midnight_epoch_s(next_year, next_month, &offset)?,
            })
        }
    }
}

pub(crate) fn month_key_for_epoch_in_tz(epoch_s: i64, tz: MonthZone) -> Result<String> {
    match tz {
        MonthZone::Local => boss_engine_utils::format_local::local_month_key(epoch_s)
            .with_context(|| format!("timestamp out of range for local time zone: {epoch_s}")),
        #[cfg(test)]
        MonthZone::Fixed(offset) => {
            let dt = offset
                .timestamp_opt(epoch_s, 0)
                .single()
                .with_context(|| format!("timestamp out of range for fixed offset: {epoch_s}"))?;
            Ok(format!("{:04}-{:02}", dt.year(), dt.month()))
        }
    }
}

fn parse_optional_timestamp(field: &str, run_id: &str, raw: Option<&str>) -> std::result::Result<Option<i64>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    parse_stored_timestamp(raw)
        .map(Some)
        .ok_or_else(|| format!("unreadable {field} timestamp '{raw}' on run {run_id}"))
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TokenCounts {
    input: i64,
    output: i64,
    cache_creation: i64,
    cache_read: i64,
}

impl TokenCounts {
    fn from_options(
        input: Option<i64>,
        output: Option<i64>,
        cache_creation: Option<i64>,
        cache_read: Option<i64>,
    ) -> Option<Self> {
        Some(Self {
            input: input?,
            output: output?,
            cache_creation: cache_creation?,
            cache_read: cache_read?,
        })
    }

    fn is_zero(self) -> bool {
        self.input == 0 && self.output == 0 && self.cache_creation == 0 && self.cache_read == 0
    }
}

/// Add one Bedrock token row to the month's display totals. The stored input
/// figure includes cache reads for this driver, so normalise before summing;
/// the four classes then count every token once.
fn add_token_usage(usage: &mut DriverTokenUsage, tokens: TokenCounts) {
    let normalised = normalise_run_tokens(
        Some(DRIVER_SLUG_BEDROCK),
        RunTokens {
            input: Some(tokens.input),
            output: Some(tokens.output),
            cache_creation: Some(tokens.cache_creation),
            cache_read: Some(tokens.cache_read),
        },
    );
    let as_u64 = |value: Option<i64>| u64::try_from(value.unwrap_or(0).max(0)).unwrap_or(u64::MAX);
    let total = as_u64(normalised.input)
        .saturating_add(as_u64(normalised.output))
        .saturating_add(as_u64(normalised.cache_creation))
        .saturating_add(as_u64(normalised.cache_read));
    usage.total_tokens = usage.total_tokens.saturating_add(total);
    usage.cached_tokens = usage.cached_tokens.saturating_add(as_u64(normalised.cache_read));
}

#[derive(Debug)]
enum PriceError {
    UnpricedModel(String),
    Unreadable(String),
}

/// Price one Bedrock token row via `boss-cost-pricing`, returning exact integer
/// microdollars. Uses `round()` only for sub-millionth IEEE-754 noise and
/// `ceil()` otherwise so spend is never undercounted across runs.
fn price_tokens_microusd(model: &str, tokens: TokenCounts) -> std::result::Result<i64, PriceError> {
    if tokens.input < 0 || tokens.output < 0 || tokens.cache_creation < 0 || tokens.cache_read < 0 {
        return Err(PriceError::Unreadable("negative token count".to_owned()));
    }
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed == MIXED_MODEL_SENTINEL || trimmed == "<synthetic>" {
        return Err(PriceError::UnpricedModel(if trimmed.is_empty() {
            "<unknown>".to_owned()
        } else {
            trimmed.to_owned()
        }));
    }
    let normalised = normalise_run_tokens(
        Some(DRIVER_SLUG_BEDROCK),
        RunTokens {
            input: Some(tokens.input),
            output: Some(tokens.output),
            cache_creation: Some(tokens.cache_creation),
            cache_read: Some(tokens.cache_read),
        },
    );
    let est = RateTableUsdEstimator
        .estimate_usd_detailed(
            trimmed,
            PricedTokens {
                input: normalised.input.unwrap_or(0),
                output: normalised.output.unwrap_or(0),
                cache_creation: normalised.cache_creation.unwrap_or(0),
                cache_creation_5m: None,
                cache_creation_1h: None,
                cache_read: normalised.cache_read.unwrap_or(0),
                prompt_tokens: None,
                cache_creation_unreported: false,
            },
        )
        .ok_or_else(|| PriceError::UnpricedModel(trimmed.to_owned()))?;
    if !est.usd.is_finite() || est.usd < 0.0 {
        return Err(PriceError::Unreadable(format!("invalid USD estimate {}", est.usd)));
    }
    let scaled = est.usd * MICROUSD_PER_USD as f64;
    if scaled > i64::MAX as f64 {
        return Err(PriceError::Unreadable(
            "USD estimate overflows integer range".to_owned(),
        ));
    }
    let rounded = scaled.round();
    let microusd = if (scaled - rounded).abs() < 1e-6 {
        rounded as i64
    } else {
        scaled.ceil() as i64
    };
    Ok(microusd)
}

#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct BedrockRunSnapshot {
    run_id: String,
    model: Option<String>,
    exec_model: Option<String>,
    tokens: Option<TokenCounts>,
    has_any_tokens: bool,
    usage_updated_at: Option<i64>,
    started_at: Option<String>,
    created_at: String,
}

pub(crate) fn is_bedrock_run(conn: &Connection, run_id: &str) -> Result<bool> {
    let driver: Option<String> = conn
        .query_row(
            "SELECT COALESCE(we.driver, edd.driver)
               FROM work_runs wr
               JOIN work_executions we ON we.id = wr.execution_id
               LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
              WHERE wr.id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(driver.as_deref() == Some(DRIVER_SLUG_BEDROCK))
}

pub(crate) fn read_run_snapshot(conn: &Connection, run_id: &str) -> Result<Option<BedrockRunSnapshot>> {
    conn.query_row(
        "SELECT wr.id, wr.model, we.model,
                wr.input_tokens, wr.output_tokens, wr.cache_creation_tokens, wr.cache_read_tokens,
                wr.usage_updated_at, wr.started_at, wr.created_at
           FROM work_runs wr
           JOIN work_executions we ON we.id = wr.execution_id
          WHERE wr.id = ?1",
        [run_id],
        |row| {
            let input: Option<i64> = row.get(3)?;
            let output: Option<i64> = row.get(4)?;
            let cache_creation: Option<i64> = row.get(5)?;
            let cache_read: Option<i64> = row.get(6)?;
            Ok(BedrockRunSnapshot {
                run_id: row.get(0)?,
                model: row.get(1)?,
                exec_model: row.get(2)?,
                tokens: TokenCounts::from_options(input, output, cache_creation, cache_read),
                has_any_tokens: input.is_some() || output.is_some() || cache_creation.is_some() || cache_read.is_some(),
                usage_updated_at: row.get(7)?,
                started_at: row.get(8)?,
                created_at: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn merge_month_model(existing: Option<&str>, incoming: Option<&str>) -> Option<String> {
    match (non_empty(existing), non_empty(incoming)) {
        (None, Some(m)) => Some(m.to_owned()),
        (Some(m), None) => Some(m.to_owned()),
        (Some(a), Some(b)) if a == b => Some(a.to_owned()),
        (Some(_), Some(_)) => Some(MIXED_MODEL_SENTINEL.to_owned()),
        (None, None) => None,
    }
}

fn upsert_month_row(
    conn: &Connection,
    run_id: &str,
    month_key: &str,
    model: Option<&str>,
    delta: TokenCounts,
    recorded_at: i64,
) -> Result<()> {
    let existing: Option<(Option<String>, i64, i64, i64, i64)> = conn
        .query_row(
            "SELECT model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens
               FROM bedrock_monthly_usage
              WHERE run_id = ?1 AND month_key = ?2",
            params![run_id, month_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    match existing {
        Some((prev_model, pi, po, pc, pr)) => {
            let merged_model = merge_month_model(prev_model.as_deref(), model);
            conn.execute(
                "UPDATE bedrock_monthly_usage
                    SET model = ?3,
                        input_tokens = ?4,
                        output_tokens = ?5,
                        cache_creation_tokens = ?6,
                        cache_read_tokens = ?7,
                        recorded_at = ?8
                  WHERE run_id = ?1 AND month_key = ?2",
                params![
                    run_id,
                    month_key,
                    merged_model,
                    pi.saturating_add(delta.input),
                    po.saturating_add(delta.output),
                    pc.saturating_add(delta.cache_creation),
                    pr.saturating_add(delta.cache_read),
                    recorded_at,
                ],
            )?;
        }
        None => {
            conn.execute(
                "INSERT INTO bedrock_monthly_usage (
                     run_id, month_key, model, input_tokens, output_tokens,
                     cache_creation_tokens, cache_read_tokens, recorded_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    run_id,
                    month_key,
                    non_empty(model),
                    delta.input,
                    delta.output,
                    delta.cache_creation,
                    delta.cache_read,
                    recorded_at,
                ],
            )?;
        }
    }
    Ok(())
}

/// Apply a negative adjustment (from a non-monotonic `full_replacement`) to
/// `curr_month` first, then borrow any remaining reduction from prior months in
/// reverse chronological order so the ledger total stays aligned with `work_runs`.
fn apply_negative_delta(
    conn: &Connection,
    run_id: &str,
    curr_month: &str,
    model: Option<&str>,
    target_total: TokenCounts,
    recorded_at: i64,
) -> Result<()> {
    let mut rows: Vec<(String, Option<String>, i64, i64, i64, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT month_key, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens
               FROM bedrock_monthly_usage
              WHERE run_id = ?1
              ORDER BY month_key DESC",
        )?;
        stmt.query_map([run_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !rows.iter().any(|r| r.0 == curr_month) {
        rows.insert(
            0,
            (curr_month.to_owned(), non_empty(model).map(str::to_owned), 0, 0, 0, 0),
        );
    }
    // Single-month runs are replaced verbatim so model corrections take effect cleanly.
    if rows.len() == 1 {
        conn.execute("DELETE FROM bedrock_monthly_usage WHERE run_id = ?1", [run_id])?;
        upsert_month_row(conn, run_id, curr_month, model, target_total, recorded_at)?;
        return Ok(());
    }
    let cur_i: i64 = rows.iter().map(|r| r.2).sum();
    let cur_o: i64 = rows.iter().map(|r| r.3).sum();
    let cur_c: i64 = rows.iter().map(|r| r.4).sum();
    let cur_r: i64 = rows.iter().map(|r| r.5).sum();
    let mut rem_i = target_total.input - cur_i;
    let mut rem_o = target_total.output - cur_o;
    let mut rem_c = target_total.cache_creation - cur_c;
    let mut rem_r = target_total.cache_read - cur_r;
    let apply_rem = |cell: &mut i64, rem: &mut i64| {
        if *rem < 0 {
            let take = (*cell).min(-*rem);
            *cell -= take;
            *rem += take;
        }
    };
    for row in &mut rows {
        apply_rem(&mut row.2, &mut rem_i);
        apply_rem(&mut row.3, &mut rem_o);
        apply_rem(&mut row.4, &mut rem_c);
        apply_rem(&mut row.5, &mut rem_r);
    }
    if let Some(curr) = rows.iter_mut().find(|r| r.0 == curr_month) {
        if rem_i > 0 {
            curr.2 = curr.2.saturating_add(rem_i);
        }
        if rem_o > 0 {
            curr.3 = curr.3.saturating_add(rem_o);
        }
        if rem_c > 0 {
            curr.4 = curr.4.saturating_add(rem_c);
        }
        if rem_r > 0 {
            curr.5 = curr.5.saturating_add(rem_r);
        }
        curr.1 = non_empty(model).map(str::to_owned).or_else(|| curr.1.clone());
    }
    for (month_key, row_model, i, o, c, r) in rows {
        conn.execute(
            "INSERT INTO bedrock_monthly_usage (
                 run_id, month_key, model, input_tokens, output_tokens,
                 cache_creation_tokens, cache_read_tokens, recorded_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(run_id, month_key) DO UPDATE SET
                 model = excluded.model,
                 input_tokens = excluded.input_tokens,
                 output_tokens = excluded.output_tokens,
                 cache_creation_tokens = excluded.cache_creation_tokens,
                 cache_read_tokens = excluded.cache_read_tokens,
                 recorded_at = excluded.recorded_at",
            params![run_id, month_key, row_model, i, o, c, r, recorded_at],
        )?;
    }
    Ok(())
}

/// Record the per-month token delta for a Bedrock run update in `tz`.
///
/// Called from `WorkDb::set_run_cost_snapshot` after updating `work_runs`.
/// Pre-existing runs that already had complete tokens before this table existed
/// are seeded into their previous month before applying the new delta so a run
/// spanning the upgrade boundary attributes prior tokens to the prior month.
pub(crate) fn record_snapshot_delta_in_tz(
    conn: &Connection,
    prev: Option<&BedrockRunSnapshot>,
    next: &BedrockRunSnapshot,
    recorded_at: i64,
    tz: MonthZone,
) -> Result<()> {
    let Some(next_tokens) = next.tokens else {
        // Clear any prior rows only when a full replacement cleared all token columns.
        if !next.has_any_tokens {
            conn.execute("DELETE FROM bedrock_monthly_usage WHERE run_id = ?1", [&next.run_id])?;
        }
        return Ok(());
    };
    let next_model = non_empty(next.model.as_deref()).or_else(|| non_empty(next.exec_model.as_deref()));
    let existing_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM bedrock_monthly_usage WHERE run_id = ?1",
        [&next.run_id],
        |r| r.get(0),
    )?;
    let mut seeded = false;
    if existing_count == 0
        && let Some(prev) = prev
        && let Some(prev_tokens) = prev.tokens
        && !prev_tokens.is_zero()
    {
        let prev_epoch = prev
            .usage_updated_at
            .or_else(|| prev.started_at.as_deref().and_then(parse_stored_timestamp))
            .or_else(|| parse_stored_timestamp(&prev.created_at))
            .unwrap_or(recorded_at);
        let prev_month = month_key_for_epoch_in_tz(prev_epoch, tz)?;
        let prev_model = non_empty(prev.model.as_deref()).or_else(|| non_empty(prev.exec_model.as_deref()));
        upsert_month_row(conn, &next.run_id, &prev_month, prev_model, prev_tokens, prev_epoch)?;
        seeded = true;
    }
    let curr_month = month_key_for_epoch_in_tz(recorded_at, tz)?;
    // The run row's model is authoritative for the current month, whether or
    // not the token totals moved: it replaces both a launch-model fallback and
    // an earlier observation (the producer reports mixed usage as `<mixed>`),
    // so an unknown or dearer correction is priced, or fails closed.
    if let Some(observed) = non_empty(next.model.as_deref()) {
        conn.execute(
            "UPDATE bedrock_monthly_usage SET model = ?3 WHERE run_id = ?1 AND month_key = ?2",
            params![next.run_id, curr_month, observed],
        )?;
    }
    let (sum_i, sum_o, sum_c, sum_r): (i64, i64, i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(cache_creation_tokens), 0),
                COALESCE(SUM(cache_read_tokens), 0)
           FROM bedrock_monthly_usage
          WHERE run_id = ?1",
        [&next.run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let delta = TokenCounts {
        input: next_tokens.input.saturating_sub(sum_i),
        output: next_tokens.output.saturating_sub(sum_o),
        cache_creation: next_tokens.cache_creation.saturating_sub(sum_c),
        cache_read: next_tokens.cache_read.saturating_sub(sum_r),
    };
    if delta.input < 0 || delta.output < 0 || delta.cache_creation < 0 || delta.cache_read < 0 {
        return apply_negative_delta(conn, &next.run_id, &curr_month, next_model, next_tokens, recorded_at);
    }
    if delta.is_zero() {
        let has_curr: i64 = conn.query_row(
            "SELECT COUNT(*) FROM bedrock_monthly_usage WHERE run_id = ?1 AND month_key = ?2",
            params![next.run_id, curr_month],
            |r| r.get(0),
        )?;
        if has_curr > 0 || existing_count > 0 || seeded {
            return Ok(());
        }
    }
    upsert_month_row(conn, &next.run_id, &curr_month, next_model, delta, recorded_at)
}

pub(crate) fn record_snapshot_delta(
    conn: &Connection,
    prev: Option<&BedrockRunSnapshot>,
    next: &BedrockRunSnapshot,
    recorded_at: i64,
) -> Result<()> {
    record_snapshot_delta_in_tz(conn, prev, next, recorded_at, MonthZone::Local)
}

fn load_limit_usd(conn: &Connection) -> std::result::Result<u32, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [METADATA_KEY_BEDROCK_MONTHLY_BUDGET_USD],
            |r| r.get(0),
        )
        .optional()
        .map_err(|err| format!("could not read {METADATA_KEY_BEDROCK_MONTHLY_BUDGET_USD}: {err}"))?;
    let Some(raw) = raw else {
        return Ok(DEFAULT_BEDROCK_MONTHLY_BUDGET_USD);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "unreadable {METADATA_KEY_BEDROCK_MONTHLY_BUDGET_USD} setting '{raw}'; expected a non-negative whole dollar amount"
        ));
    }
    trimmed.parse::<u32>().map_err(|_| {
        format!("unreadable {METADATA_KEY_BEDROCK_MONTHLY_BUDGET_USD} setting '{raw}'; value is out of range")
    })
}

fn unavailable_status(
    month_key: String,
    resets_at_epoch_s: i64,
    limit_usd: Option<u32>,
    spent_microusd: Option<i64>,
    reason: String,
) -> BedrockMonthlyBudgetStatus {
    BedrockMonthlyBudgetStatus::builder()
        .month_key(month_key)
        .maybe_limit_usd(limit_usd)
        .maybe_spent_microusd(spent_microusd)
        .spend_incomplete(true)
        .state(BedrockBudgetState::Unavailable)
        .held(true)
        .reason(reason)
        .resets_at_epoch_s(resets_at_epoch_s)
        .build()
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
struct RunAuditRow {
    id: String,
    execution_id: String,
    status: String,
    transcript_path: Option<String>,
    model: Option<String>,
    exec_model: Option<String>,
    provider_never_reached: bool,
    created_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    usage_updated_at: Option<i64>,
    usage_unavailable: Option<String>,
    input: Option<i64>,
    output: Option<i64>,
    cache_creation: Option<i64>,
    cache_read: Option<i64>,
    has_monthly_rows: bool,
    has_curr_month_row: bool,
}

/// `run_rowid` keeps the union branches in the old `SCAN work_runs` order, so
/// error and sample-run ordering (and therefore the status text) is unchanged.
macro_rules! run_audit_columns {
    () => {
        "wr.id, wr.execution_id, wr.status, wr.transcript_path, wr.model, we.model, \
         wr.provider_never_reached, wr.created_at, wr.started_at, wr.finished_at, wr.usage_updated_at, \
         wr.usage_unavailable, wr.input_tokens, wr.output_tokens, wr.cache_creation_tokens, \
         wr.cache_read_tokens, \
         EXISTS(SELECT 1 FROM bedrock_monthly_usage m WHERE m.run_id = wr.id), \
         EXISTS(SELECT 1 FROM bedrock_monthly_usage m WHERE m.run_id = wr.id AND m.month_key = ?1), \
         wr.rowid AS run_rowid"
    };
}

/// The two disjoint ways an execution resolves to Bedrock: its own driver is
/// Bedrock, or its driver is unset and the allocation decision is Bedrock.
/// `COALESCE(we.driver, edd.driver)` cannot use an index; these branches can.
const BEDROCK_RUN_AUDIT_SQL: &str = concat!(
    "SELECT ",
    run_audit_columns!(),
    " FROM work_executions we
       CROSS JOIN work_runs wr ON wr.execution_id = we.id
      WHERE we.driver = ?2
      UNION ALL
      SELECT ",
    run_audit_columns!(),
    " FROM execution_driver_decisions edd
       CROSS JOIN work_executions we ON we.id = edd.execution_id
       CROSS JOIN work_runs wr ON wr.execution_id = we.id
      WHERE edd.driver = ?2 AND we.driver IS NULL
      ORDER BY run_rowid"
);

macro_rules! monthly_usage_columns {
    () => {
        "m.run_id, m.model, we.model, m.input_tokens, m.output_tokens, \
         m.cache_creation_tokens, m.cache_read_tokens, m.rowid AS month_rowid"
    };
}

const BEDROCK_MONTHLY_USAGE_SQL: &str = concat!(
    "SELECT ",
    monthly_usage_columns!(),
    " FROM bedrock_monthly_usage m
       CROSS JOIN work_runs wr ON wr.id = m.run_id
       CROSS JOIN work_executions we ON we.id = wr.execution_id
      WHERE m.month_key = ?1 AND we.driver = ?2
      UNION ALL
      SELECT ",
    monthly_usage_columns!(),
    " FROM bedrock_monthly_usage m
       CROSS JOIN work_runs wr ON wr.id = m.run_id
       CROSS JOIN work_executions we ON we.id = wr.execution_id
       CROSS JOIN execution_driver_decisions edd ON edd.execution_id = we.id
      WHERE m.month_key = ?1 AND we.driver IS NULL AND edd.driver = ?2
      ORDER BY month_rowid"
);

#[cfg(test)]
const LEGACY_BEDROCK_RUN_AUDIT_SQL: &str = concat!(
    "SELECT ",
    run_audit_columns!(),
    " FROM work_runs wr
       JOIN work_executions we ON we.id = wr.execution_id
       LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
      WHERE COALESCE(we.driver, edd.driver) = ?2"
);

#[cfg(test)]
const LEGACY_BEDROCK_MONTHLY_USAGE_SQL: &str = concat!(
    "SELECT ",
    monthly_usage_columns!(),
    " FROM bedrock_monthly_usage m
       JOIN work_runs wr ON wr.id = m.run_id
       JOIN work_executions we ON we.id = wr.execution_id
       LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
      WHERE m.month_key = ?1
        AND COALESCE(we.driver, edd.driver) = ?2"
);

struct SpendQueries {
    monthly: &'static str,
    audit: &'static str,
}

const SPEND_QUERIES: SpendQueries = SpendQueries {
    monthly: BEDROCK_MONTHLY_USAGE_SQL,
    audit: BEDROCK_RUN_AUDIT_SQL,
};

#[cfg(test)]
const LEGACY_SPEND_QUERIES: SpendQueries = SpendQueries {
    monthly: LEGACY_BEDROCK_MONTHLY_USAGE_SQL,
    audit: LEGACY_BEDROCK_RUN_AUDIT_SQL,
};

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
struct MonthlyUsageRow {
    run_id: String,
    model: Option<String>,
    exec_model: Option<String>,
    tokens: TokenCounts,
}

fn map_monthly_usage_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MonthlyUsageRow> {
    Ok(MonthlyUsageRow {
        run_id: r.get(0)?,
        model: r.get(1)?,
        exec_model: r.get(2)?,
        tokens: TokenCounts {
            input: r.get(3)?,
            output: r.get(4)?,
            cache_creation: r.get(5)?,
            cache_read: r.get(6)?,
        },
    })
}

fn query_monthly_usage_rows(conn: &Connection, sql: &str, month_key: &str) -> Result<Vec<MonthlyUsageRow>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params![month_key, DRIVER_SLUG_BEDROCK], map_monthly_usage_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn map_run_audit_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunAuditRow> {
    Ok(RunAuditRow {
        id: r.get(0)?,
        execution_id: r.get(1)?,
        status: r.get(2)?,
        transcript_path: r.get(3)?,
        model: r.get(4)?,
        exec_model: r.get(5)?,
        provider_never_reached: r.get(6)?,
        created_at: r.get(7)?,
        started_at: r.get(8)?,
        finished_at: r.get(9)?,
        usage_updated_at: r.get(10)?,
        usage_unavailable: r.get(11)?,
        input: r.get(12)?,
        output: r.get(13)?,
        cache_creation: r.get(14)?,
        cache_read: r.get(15)?,
        has_monthly_rows: r.get(16)?,
        has_curr_month_row: r.get(17)?,
    })
}

fn query_run_audit_rows(conn: &Connection, sql: &str, month_key: &str) -> Result<Vec<RunAuditRow>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params![month_key, DRIVER_SLUG_BEDROCK], map_run_audit_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Spend charged as per-run reservations (tokenless runs) rather than measured.
#[derive(Clone, Copy, Debug, Default)]
struct Reserved {
    runs: u32,
    microusd: i64,
}

fn evaluate_inner(
    conn: &Connection,
    now_epoch_s: i64,
    tz: MonthZone,
    exclude_unstarted_execution_id: Option<&str>,
    reserved: &mut Reserved,
) -> Result<BedrockMonthlyBudgetStatus> {
    evaluate_inner_with_queries(
        conn,
        now_epoch_s,
        tz,
        exclude_unstarted_execution_id,
        reserved,
        &SPEND_QUERIES,
    )
}

fn evaluate_inner_with_queries(
    conn: &Connection,
    now_epoch_s: i64,
    tz: MonthZone,
    exclude_unstarted_execution_id: Option<&str>,
    reserved: &mut Reserved,
    queries: &SpendQueries,
) -> Result<BedrockMonthlyBudgetStatus> {
    let window = month_window_in_tz(now_epoch_s, tz)?;
    let limit_usd = match load_limit_usd(conn) {
        Ok(limit) => limit,
        Err(reason) => {
            return Ok(unavailable_status(
                window.month_key,
                window.resets_at_epoch_s,
                None,
                None,
                reason,
            ));
        }
    };

    let mut spent_microusd: i64 = 0;
    let mut unpriced_models: BTreeSet<String> = BTreeSet::new();
    let mut errors: Vec<String> = Vec::new();
    let mut unmeasured_run_ids: Vec<String> = Vec::new();
    let mut partial_run_ids: Vec<String> = Vec::new();
    let mut unavailable_run_ids: Vec<String> = Vec::new();
    let mut legacy_attributed_runs: u32 = 0;
    let mut token_usage = DriverTokenUsage::default();

    let monthly_rows = query_monthly_usage_rows(conn, queries.monthly, &window.month_key)?;

    for row in monthly_rows {
        add_token_usage(&mut token_usage, row.tokens);
        let resolved_model = non_empty(row.model.as_deref())
            .or_else(|| non_empty(row.exec_model.as_deref()))
            .unwrap_or("");
        match price_tokens_microusd(resolved_model, row.tokens) {
            Ok(cost) => {
                spent_microusd = spent_microusd.saturating_add(cost);
            }
            Err(PriceError::UnpricedModel(name)) => {
                unpriced_models.insert(name);
            }
            Err(PriceError::Unreadable(detail)) => {
                errors.push(format!("unreadable usage on run {}: {detail}", row.run_id));
            }
        }
    }

    let audit_rows = query_run_audit_rows(conn, queries.audit, &window.month_key)?;

    let in_window = |ts: Option<i64>| ts.is_some_and(|t| t >= window.start_epoch_s && t < window.resets_at_epoch_s);
    for row in audit_rows {
        let has_any_tokens =
            row.input.is_some() || row.output.is_some() || row.cache_creation.is_some() || row.cache_read.is_some();
        let all_tokens = TokenCounts::from_options(row.input, row.output, row.cache_creation, row.cache_read);
        let never_launched = row.provider_never_reached
            && non_empty(row.transcript_path.as_deref()).is_none()
            && !has_any_tokens
            && !row.has_monthly_rows;
        if never_launched {
            continue;
        }
        let created_ts = match parse_optional_timestamp("created_at", &row.id, Some(&row.created_at)) {
            Ok(ts) => ts,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };
        let started_ts = match parse_optional_timestamp("started_at", &row.id, row.started_at.as_deref()) {
            Ok(ts) => ts,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };
        let finished_ts = match parse_optional_timestamp("finished_at", &row.id, row.finished_at.as_deref()) {
            Ok(ts) => ts,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };
        let in_progress = finished_ts.is_none() && matches!(row.status.as_str(), "starting" | "active");
        let usage_unavailable = non_empty(row.usage_unavailable.as_deref());
        let explicit_unavailable =
            usage_unavailable.is_some_and(|reason| reason != boss_protocol::DEFAULT_NO_TOKEN_USAGE_REASON);
        // Right after `start_execution_run` inserts a fresh `active` run row,
        // `worker_spawn` revalidates the execution's own driver decision before
        // spawning the pane (before any transcript or token hook can exist).
        // Skip only that unstarted self row, so it is not even charged a
        // reservation; stale unmeasured runs, transcript-bearing runs, and
        // explicit unavailable reasons still fail closed, while other tokenless
        // runs are charged a reservation rather than held.
        let is_self_unstarted = exclude_unstarted_execution_id.is_some_and(|exec_id| exec_id == row.execution_id)
            && in_progress
            && non_empty(row.transcript_path.as_deref()).is_none()
            && !has_any_tokens
            && !row.has_monthly_rows
            && !explicit_unavailable;
        if is_self_unstarted {
            continue;
        }
        let touches_current_month = row.has_curr_month_row
            || in_progress
            || in_window(row.usage_updated_at)
            || in_window(started_ts)
            || in_window(created_ts)
            || in_window(finished_ts);
        if !touches_current_month {
            continue;
        }
        if !has_any_tokens && !row.has_curr_month_row {
            token_usage.runs_without_tokens = token_usage.runs_without_tokens.saturating_add(1);
        }
        if explicit_unavailable {
            unavailable_run_ids.push(row.id.clone());
        } else if all_tokens.is_none() {
            if has_any_tokens {
                partial_run_ids.push(row.id.clone());
            } else {
                let launched_ts = started_ts.or(created_ts);
                let stale_in_progress = in_progress
                    && launched_ts.is_none_or(|ts| now_epoch_s.saturating_sub(ts) >= BEDROCK_PENDING_RUN_GRACE_SECS);
                if stale_in_progress {
                    unmeasured_run_ids.push(row.id.clone());
                } else {
                    // Pending (inside the grace window) or finished without
                    // usage: charge the conservative reservation.
                    spent_microusd = spent_microusd.saturating_add(BEDROCK_UNMEASURED_RUN_RESERVATION_MICROUSD);
                    reserved.runs = reserved.runs.saturating_add(1);
                    reserved.microusd = reserved
                        .microusd
                        .saturating_add(BEDROCK_UNMEASURED_RUN_RESERVATION_MICROUSD);
                }
            }
        } else if usage_unavailable.is_some() {
            unavailable_run_ids.push(row.id.clone());
        }
        if !row.has_monthly_rows
            && let Some(tokens) = all_tokens
        {
            let Some(activity_ts) = row.usage_updated_at.or(started_ts).or(created_ts) else {
                errors.push(format!("missing activity timestamp on run {}", row.id));
                continue;
            };
            if in_window(Some(activity_ts)) {
                legacy_attributed_runs = legacy_attributed_runs.saturating_add(1);
                add_token_usage(&mut token_usage, tokens);
                let resolved_model = non_empty(row.model.as_deref())
                    .or_else(|| non_empty(row.exec_model.as_deref()))
                    .unwrap_or("");
                match price_tokens_microusd(resolved_model, tokens) {
                    Ok(cost) => {
                        spent_microusd = spent_microusd.saturating_add(cost);
                    }
                    Err(PriceError::UnpricedModel(name)) => {
                        unpriced_models.insert(name);
                    }
                    Err(PriceError::Unreadable(detail)) => {
                        errors.push(format!("unreadable usage on run {}: {detail}", row.id));
                    }
                }
            }
        }
    }

    let unmeasured_runs = u32::try_from(
        unmeasured_run_ids
            .len()
            .saturating_add(partial_run_ids.len())
            .saturating_add(unavailable_run_ids.len()),
    )
    .unwrap_or(u32::MAX);
    let unpriced_list: Vec<String> = unpriced_models.into_iter().collect();

    if !errors.is_empty() || !unpriced_list.is_empty() || unmeasured_runs > 0 {
        let mut parts = Vec::new();
        if !errors.is_empty() {
            parts.push(errors.join("; "));
        }
        if !unpriced_list.is_empty() {
            parts.push(format!("unpriced Bedrock model(s): {}", unpriced_list.join(", ")));
        }
        if !unmeasured_run_ids.is_empty() {
            parts.push(format!(
                "{} in-progress run(s) have recorded no tokens past the grace window ({})",
                unmeasured_run_ids.len(),
                format_run_sample(&unmeasured_run_ids)
            ));
        }
        if !partial_run_ids.is_empty() {
            parts.push(format!(
                "{} run(s) have incomplete token classes ({})",
                partial_run_ids.len(),
                format_run_sample(&partial_run_ids)
            ));
        }
        if !unavailable_run_ids.is_empty() {
            parts.push(format!(
                "{} run(s) reported usage unavailable ({})",
                unavailable_run_ids.len(),
                format_run_sample(&unavailable_run_ids)
            ));
        }
        return Ok(BedrockMonthlyBudgetStatus::builder()
            .month_key(window.month_key)
            .limit_usd(limit_usd)
            .maybe_spent_microusd(errors.is_empty().then_some(spent_microusd))
            .spend_incomplete(true)
            .state(BedrockBudgetState::Unavailable)
            .held(true)
            .reason(format!(
                "Cannot establish Bedrock monthly spend: {}. Failing closed until usage can be measured.",
                parts.join("; ")
            ))
            .resets_at_epoch_s(window.resets_at_epoch_s)
            .unmeasured_runs(unmeasured_runs)
            .unpriced_models(unpriced_list)
            .legacy_attributed_runs(legacy_attributed_runs)
            .token_usage(token_usage)
            .build());
    }

    let limit_microusd = i128::from(limit_usd) * i128::from(MICROUSD_PER_USD);
    let spent_wide = i128::from(spent_microusd);
    let spent_text = BedrockMonthlyBudgetStatus::format_microusd(spent_microusd);
    let reset_text = format_epoch_iso8601(window.resets_at_epoch_s);
    let reserved_text = if reserved.runs > 0 {
        format!(
            " includes {} reserved for {} run(s) with no reported usage;",
            BedrockMonthlyBudgetStatus::format_microusd(reserved.microusd),
            reserved.runs
        )
    } else {
        String::new()
    };
    if spent_wide >= limit_microusd {
        let reason = if limit_usd == 0 {
            format!(
                "Bedrock monthly dollar limit is $0.00 (no new Bedrock launches allowed; {spent_text} estimated at list price, not the AWS bill, this month;{reserved_text} resets {reset_text})."
            )
        } else {
            format!(
                "Bedrock monthly dollar limit reached ({spent_text} / ${limit_usd}.00 estimate at list price, not the AWS bill;{reserved_text} resets {reset_text})."
            )
        };
        return Ok(BedrockMonthlyBudgetStatus::builder()
            .month_key(window.month_key)
            .limit_usd(limit_usd)
            .spent_microusd(spent_microusd)
            .state(BedrockBudgetState::LimitReached)
            .held(true)
            .reason(reason)
            .resets_at_epoch_s(window.resets_at_epoch_s)
            .legacy_attributed_runs(legacy_attributed_runs)
            .token_usage(token_usage)
            .build());
    }
    if limit_usd > 0
        && spent_wide.saturating_mul(100)
            >= limit_microusd.saturating_mul(i128::from(BEDROCK_BUDGET_NEAR_LIMIT_PERCENT))
    {
        let pct = spent_wide.saturating_mul(100) / limit_microusd;
        return Ok(BedrockMonthlyBudgetStatus::builder()
            .month_key(window.month_key)
            .limit_usd(limit_usd)
            .spent_microusd(spent_microusd)
            .state(BedrockBudgetState::NearLimit)
            .held(false)
            .reason(format!(
                "Bedrock spend is at {pct}% of the monthly dollar limit ({spent_text} / ${limit_usd}.00 estimate at list price, not the AWS bill;{reserved_text} resets {reset_text})."
            ))
            .resets_at_epoch_s(window.resets_at_epoch_s)
            .legacy_attributed_runs(legacy_attributed_runs)
            .token_usage(token_usage)
            .build());
    }
    Ok(BedrockMonthlyBudgetStatus::builder()
        .month_key(window.month_key)
        .limit_usd(limit_usd)
        .spent_microusd(spent_microusd)
        .state(BedrockBudgetState::Ok)
        .held(false)
        .resets_at_epoch_s(window.resets_at_epoch_s)
        .legacy_attributed_runs(legacy_attributed_runs)
        .token_usage(token_usage)
        .build())
}

fn format_run_sample(ids: &[String]) -> String {
    let out: Vec<&str> = ids.iter().take(MAX_NAMED_RUNS).map(String::as_str).collect();
    let more = ids.len().saturating_sub(out.len());
    if more > 0 {
        let joined = out.join(", ");
        return format!("{joined}, +{more} more");
    }
    out.join(", ")
}

/// Evaluate the current Bedrock monthly budget status in `tz`, failing closed
/// on any unexpected database or timestamp resolution error.
fn evaluate_in_tz_with_exclusion(
    conn: &Connection,
    now_epoch_s: i64,
    tz: MonthZone,
    exclude_unstarted_execution_id: Option<&str>,
) -> BedrockMonthlyBudgetStatus {
    evaluate_with_reserved(conn, now_epoch_s, tz, exclude_unstarted_execution_id).0
}

fn evaluate_with_reserved(
    conn: &Connection,
    now_epoch_s: i64,
    tz: MonthZone,
    exclude_unstarted_execution_id: Option<&str>,
) -> (BedrockMonthlyBudgetStatus, Reserved) {
    let mut reserved = Reserved::default();
    let status = match evaluate_inner(conn, now_epoch_s, tz, exclude_unstarted_execution_id, &mut reserved) {
        Ok(status) => status,
        Err(err) => {
            let (month_key, resets_at_epoch_s) = month_window_in_tz(now_epoch_s, tz)
                .map(|w| (w.month_key, w.resets_at_epoch_s))
                .unwrap_or_else(|_| {
                    (
                        "unknown".to_owned(),
                        now_epoch_s.saturating_add(BEDROCK_BUDGET_UNAVAILABLE_RECHECK_SECS),
                    )
                });
            unavailable_status(
                month_key,
                resets_at_epoch_s,
                None,
                None,
                format!("Cannot establish Bedrock monthly spend: unreadable data ({err}). Failing closed."),
            )
        }
    };
    if enforcement_enabled(conn) {
        return (status, reserved);
    }
    // Switched off: keep the spend figures, report and enforce no hold.
    (
        BedrockMonthlyBudgetStatus {
            state: BedrockBudgetState::Ok,
            held: false,
            reason: None,
            ..status
        },
        reserved,
    )
}

/// The `bedrock_monthly_budget` kill switch as mirrored into metadata. An
/// unset or unreadable value keeps enforcement on.
fn enforcement_enabled(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT value FROM metadata WHERE key = ?1",
        [boss_feature_flags::BEDROCK_MONTHLY_BUDGET_FLAG],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_none_or(|value| value != "false")
}

#[cfg(test)]
fn evaluate_in_tz(conn: &Connection, now_epoch_s: i64, tz: MonthZone) -> BedrockMonthlyBudgetStatus {
    evaluate_in_tz_with_exclusion(conn, now_epoch_s, tz, None)
}

pub(crate) fn evaluate(conn: &Connection, now_epoch_s: i64) -> BedrockMonthlyBudgetStatus {
    evaluate_in_tz_with_exclusion(conn, now_epoch_s, MonthZone::Local, None)
}

/// Return a held [`DriverAllocationWait`] for Bedrock when the monthly dollar
/// limit is reached or spend cannot be established.
pub(crate) fn active_wait(
    conn: &Connection,
    now_epoch_s: i64,
    split: Option<boss_protocol::DriverTrafficSplit>,
    exclude_unstarted_execution_id: Option<&str>,
) -> Option<DriverAllocationWait> {
    let (status, reserved) =
        evaluate_with_reserved(conn, now_epoch_s, MonthZone::Local, exclude_unstarted_execution_id);
    if !status.held {
        return None;
    }
    let limit_microusd = status
        .limit_usd
        .map(|limit| i128::from(limit) * i128::from(MICROUSD_PER_USD));
    // Measured spend alone is below the limit: the hold exists only because of
    // pending-run reservations, which disappear once usage lands or the run
    // finishes, so recheck soon instead of parking until the month resets.
    let reservation_only = status.spent_microusd.is_some_and(|spent| {
        reserved.microusd > 0
            && limit_microusd.is_some_and(|limit| i128::from(spent.saturating_sub(reserved.microusd)) < limit)
    });
    let until_epoch_s = match status.state {
        BedrockBudgetState::LimitReached if status.limit_usd != Some(0) && !reservation_only => {
            status.resets_at_epoch_s
        }
        // Zero limit or fail-closed unavailability: recheck periodically, while
        // config/flag updates still wake waiters immediately.
        _ => now_epoch_s.saturating_add(BEDROCK_BUDGET_UNAVAILABLE_RECHECK_SECS),
    };
    let message = status
        .reason
        .unwrap_or_else(|| "Bedrock monthly dollar limit is holding new launches.".to_owned());
    Some(
        DriverAllocationWait::builder()
            .drivers(vec![DRIVER_SLUG_BEDROCK.to_owned()])
            .until_epoch_s(until_epoch_s)
            .maybe_split(split)
            .bedrock_budget(message)
            .build(),
    )
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Current monthly Bedrock dollar limit and list-price spend snapshot.
    pub fn bedrock_monthly_budget_status(&self) -> Result<BedrockMonthlyBudgetStatus> {
        let conn = self.connect()?;
        Ok(evaluate(&conn, boss_engine_utils::epoch_time::now_epoch_secs()))
    }

    /// Persist a new monthly Bedrock dollar limit (`0` blocks all new launches;
    /// there is no unlimited value) and immediately re-evaluate waiting work.
    pub fn set_bedrock_monthly_budget_usd(&self, limit_usd: u32) -> Result<BedrockMonthlyBudgetStatus> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![METADATA_KEY_BEDROCK_MONTHLY_BUDGET_USD, limit_usd.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(evaluate(&conn, boss_engine_utils::epoch_time::now_epoch_secs()))
    }

    /// Mirror the `bedrock_monthly_budget` kill switch into metadata and
    /// re-evaluate waiting work (turning it off releases budget-owned waits).
    pub fn set_bedrock_monthly_budget_enforcement(&self, enabled: bool) -> Result<()> {
        self.mirror_bedrock_budget_flag(boss_feature_flags::BEDROCK_MONTHLY_BUDGET_FLAG, enabled)
    }

    fn mirror_bedrock_budget_flag(&self, flag: &str, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![flag, enabled.to_string()],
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
    use crate::driver_allocation::{
        BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, REASON_ALLOCATION, REASON_EXPLICIT, REASON_TRIAL, decide_execution_driver,
        experiment_bucket,
    };
    use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_BEDROCK_BUDGET;
    use boss_engine_utils::epoch_time::NowGuard;
    use boss_protocol::{
        BedrockBudgetState, CreateRunInput, DEFAULT_BEDROCK_MONTHLY_BUDGET_USD, DRIVER_SLUG_BEDROCK,
        DriverDispatchState, DriverTrafficSplit, ExecutionKind, MIXED_MODEL_SENTINEL,
    };
    use chrono::{FixedOffset, TimeZone};
    use rusqlite::params;

    const ERGO_GLOBAL: &str = "global.amazon.ergo-1.0";

    fn enable_bedrock_trial(db: &WorkDb) {
        db.set_metadata(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, "true").unwrap();
    }

    fn enroll_trial_chore(db: &WorkDb, product_id: &str, prefix: &str) -> boss_protocol::Task {
        let buckets = boss_feature_flags::route_trial_spec(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
            .expect("production trial is collected")
            .treatment_buckets;
        for i in 0..400 {
            let chore = test_support::create_test_chore_manual(db, product_id, format!("{prefix} {i}"));
            if experiment_bucket(&chore.id, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG) < buckets {
                return chore;
            }
        }
        panic!("could not enroll a treatment family in 400 draws");
    }

    /// Insert a launched Bedrock run whose gross input equals `net_input + cache_read`.
    /// At `global.amazon.ergo-1.0` list rates ($1/M input, $3/M output, $1.25/M cache write, $0.03/M cache read),
    /// passing `net_input = usd * 1_000_000` with 0 output/cache produces exactly `$usd`.
    fn record_bedrock_spend_usd(db: &WorkDb, product_id: &str, usd_whole: i64, at_epoch_s: i64) -> String {
        record_bedrock_spend_usd_inner(db, product_id, usd_whole, at_epoch_s, false)
    }

    fn record_bedrock_spend_usd_inner(
        db: &WorkDb,
        product_id: &str,
        usd_whole: i64,
        at_epoch_s: i64,
        leave_active: bool,
    ) -> String {
        let _guard = NowGuard::set(at_epoch_s);
        let chore = test_support::create_test_chore_manual(db, product_id, format!("spend {usd_whole}"));
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
            .unwrap();
        let exec = test_support::create_ready_chore_execution(db, &chore.id);
        assert_eq!(exec.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
        let (_, run) = db
            .start_execution_run(&exec.id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .expect("start bedrock run");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs SET created_at = ?2, started_at = ?2 WHERE id = ?1",
                params![run.id, at_epoch_s.to_string()],
            )
            .unwrap();
        let input_tokens = usd_whole * 1_000_000;
        db.set_run_cost_snapshot(
            &exec.id,
            boss_engine_storage_values::RunCostSnapshot::builder()
                .model(ERGO_GLOBAL)
                .input_tokens(input_tokens)
                .output_tokens(0)
                .cache_creation_tokens(0)
                .cache_read_tokens(0)
                .build(),
        )
        .unwrap();
        if !leave_active {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_runs SET status = 'completed', finished_at = ?2 WHERE id = ?1",
                params![run.id, at_epoch_s.to_string()],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed', finished_at = ?2 WHERE id = ?1",
                params![exec.id, at_epoch_s.to_string()],
            )
            .unwrap();
        }
        run.id
    }

    #[test]
    fn default_limit_is_200_and_below_near_at_above_zero_states_behave_accurately() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        let initial = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(initial.limit_usd, Some(DEFAULT_BEDROCK_MONTHLY_BUDGET_USD));
        assert_eq!(initial.spent_microusd, Some(0));
        assert_eq!(initial.state, BedrockBudgetState::Ok);
        assert!(!initial.held);
        assert!(initial.summary().contains("estimate at list price, not the AWS bill"));
        assert_eq!(initial.token_usage.unwrap().total_tokens, 0);

        // Below 90% ($179 / $200) -> ok, not held.
        record_bedrock_spend_usd(&db, &product.id, 179, now);
        let ok = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(ok.state, BedrockBudgetState::Ok);
        assert!(!ok.held);
        assert_eq!(ok.spent_microusd, Some(179_000_000));
        assert_eq!(ok.token_usage.unwrap().total_tokens, 179_000_000);

        // At 90% ($180 / $200) -> near_limit, still allowed.
        record_bedrock_spend_usd(&db, &product.id, 1, now);
        let near = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(near.spent_microusd, Some(180_000_000), "{near:?}");
        assert_eq!(near.state, BedrockBudgetState::NearLimit, "{near:?}");
        assert!(!near.held);
        assert!(
            near.reason
                .as_deref()
                .unwrap()
                .contains("estimate at list price, not the AWS bill")
        );

        // At 100% ($200 / $200) -> limit_reached, held.
        record_bedrock_spend_usd(&db, &product.id, 20, now);
        let at_limit = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(at_limit.state, BedrockBudgetState::LimitReached);
        assert!(at_limit.held);
        assert!(at_limit.reason.as_deref().unwrap().contains("$200.00"));

        // Above 100% ($205 / $200) via an already-in-flight run finishing past the limit -> limit_reached, held.
        let overshoot_chore = test_support::create_test_chore_manual(&db, &product.id, "in-flight overshoot");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&overshoot_chore.id])
            .unwrap();
        let overshoot_exec = test_support::create_ready_chore_execution(&db, &overshoot_chore.id);
        // Simulate a run that was already launched before the limit was reached.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET driver='bedrock' WHERE id=?1",
                [&overshoot_exec.id],
            )
            .unwrap();
        db.start_execution_run(
            &overshoot_exec.id,
            "agent-bedrock",
            "repo-1",
            "lease-1",
            "ws-1",
            "/tmp/ws",
        )
        .unwrap();
        db.set_run_cost_snapshot(
            &overshoot_exec.id,
            boss_engine_storage_values::RunCostSnapshot::builder()
                .model(ERGO_GLOBAL)
                .input_tokens(5_000_000)
                .output_tokens(0)
                .cache_creation_tokens(0)
                .cache_read_tokens(0)
                .build(),
        )
        .unwrap();
        let above = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(above.state, BedrockBudgetState::LimitReached);
        assert!(above.held);
        assert_eq!(above.spent_microusd, Some(205_000_000));

        // Zero limit holds even with zero spend.
        let (_dir2, db_zero) = test_support::open_db();
        let zero = db_zero.set_bedrock_monthly_budget_usd(0).unwrap();
        assert_eq!(zero.limit_usd, Some(0));
        assert_eq!(zero.state, BedrockBudgetState::LimitReached);
        assert!(zero.held);
        assert!(zero.reason.as_deref().unwrap().contains("$0.00"));
    }

    #[test]
    fn token_totals_normalise_gross_input_and_count_cached_reads() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let chore = test_support::create_test_chore_manual(&db, &product.id, "token classes");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
            .unwrap();
        let exec = test_support::create_ready_chore_execution(&db, &chore.id);
        let (_, run) = db
            .start_execution_run(&exec.id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs SET created_at = ?2, started_at = ?2 WHERE id = ?1",
                params![run.id, now.to_string()],
            )
            .unwrap();
        db.set_run_cost_snapshot(
            &exec.id,
            boss_engine_storage_values::RunCostSnapshot::builder()
                .model(ERGO_GLOBAL)
                .input_tokens(10_000_000)
                .output_tokens(500_000)
                .cache_creation_tokens(100_000)
                .cache_read_tokens(9_000_000)
                .build(),
        )
        .unwrap();

        let usage = db.bedrock_monthly_budget_status().unwrap().token_usage.unwrap();
        // Stored input includes the 9M cache reads; the four net classes sum
        // to 1M fresh input + 0.5M output + 0.1M cache writes + 9M cache reads.
        assert_eq!(usage.total_tokens, 10_600_000);
        assert_eq!(usage.cached_tokens, 9_000_000);
        assert_eq!(usage.runs_without_tokens, 0);
    }

    #[test]
    fn in_progress_run_with_complete_tokens_counts_toward_spend() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.set_bedrock_monthly_budget_usd(50).unwrap();

        // Start a Bedrock run and leave it active (in progress) with $50 of recorded tokens.
        let run_id = record_bedrock_spend_usd_inner(&db, &product.id, 50, now, true);
        let status: String = db
            .connect()
            .unwrap()
            .query_row("SELECT status FROM work_runs WHERE id=?1", [&run_id], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "active");

        let budget = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(budget.spent_microusd, Some(50_000_000));
        assert_eq!(budget.state, BedrockBudgetState::LimitReached);
        assert!(budget.held);
    }

    #[test]
    fn limit_blocks_split_redistribution_trial_pin_product_default_retry_and_resume_even_without_concurrency_cap() {
        let (_dir, db) = test_support::open_db();
        // Requirement 6: limit applies even when bedrock_concurrency_cap is off.
        db.set_bedrock_concurrency_cap(false).unwrap();
        assert!(!db.bedrock_concurrency_cap_enabled().unwrap());

        let product = test_support::create_test_product(&db);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        // Prepare a chore pinned to Bedrock BEFORE hitting the limit, and launch it to hit $10.
        db.set_bedrock_monthly_budget_usd(10).unwrap();
        db.set_driver_traffic_split(DriverTrafficSplit {
            bedrock: 50,
            ..DriverTrafficSplit::new(0, 50, 0, 0)
        })
        .unwrap();
        record_bedrock_spend_usd(&db, &product.id, 10, now);

        // 1. Traffic split routes unpinned work to Claude instead of Bedrock.
        for i in 0..10 {
            let chore = test_support::create_test_chore_manual(&db, &product.id, format!("split {i}"));
            let decision =
                decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
            assert_eq!(decision.reason, REASON_ALLOCATION);
            assert_eq!(decision.driver.as_deref(), Some("claude"));
        }

        // 2. Redistribution: when Claude is exhausted and Bedrock holds 50%, Bedrock is STILL unavailable.
        let signal = boss_engine_driver::ProviderLimitSignal {
            kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
            provider_message: "quota hit".into(),
            reset_epoch_s: Some(now + 3600),
            retry_after_secs: None,
        };
        db.record_driver_exhaustion("claude", "exec_fake", &signal, now)
            .unwrap();
        let avail = db.driver_availability().unwrap();
        assert!(avail.all_unavailable);
        assert!(avail.effective.is_none());
        assert!(
            avail.exclusions.iter().any(|e| e.contains("bedrock excluded:")),
            "{:?}",
            avail.exclusions
        );
        let dispatch = db.driver_dispatch_statuses().unwrap();
        let bedrock_dispatch = dispatch.iter().find(|s| s.driver == DRIVER_SLUG_BEDROCK).unwrap();
        assert_eq!(bedrock_dispatch.state, DriverDispatchState::BillingLimit);

        // Clear Claude exhaustion so overflow targets are healthy again.
        db.connect()
            .unwrap()
            .execute("DELETE FROM metadata WHERE key = 'driver_exhaustion'", [])
            .unwrap();

        // 3. Trial (bedrock_opencode_trial_5pct) falls back to Claude instead of launching Bedrock.
        enable_bedrock_trial(&db);
        let trial_chore = enroll_trial_chore(&db, &product.id, "budget trial");
        let trial_exec = test_support::create_ready_chore_execution(&db, &trial_chore.id);
        let trial_decision = db.get_execution_driver_decision(&trial_exec.id).unwrap().unwrap();
        assert_ne!(trial_decision.reason, REASON_TRIAL);
        assert_ne!(trial_decision.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
        assert_eq!(trial_decision.driver.as_deref(), Some("claude"));

        // 4. Explicit task pin waits with bedrock_budget reason naming limit and reset.
        let pinned_chore = test_support::create_test_chore_manual(&db, &product.id, "pinned bedrock");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&pinned_chore.id])
            .unwrap();
        let pinned_exec = test_support::create_ready_chore_execution(&db, &pinned_chore.id);
        let err = decide_execution_driver(
            &db.connect().unwrap(),
            &pinned_chore.id,
            ExecutionKind::ChoreImplementation,
        )
        .unwrap_err();
        let wait = err.downcast_ref::<DriverAllocationWait>().expect("budget wait");
        assert_eq!(wait.wait_source(), DISPATCH_WAIT_REASON_BEDROCK_BUDGET);
        let text = wait.to_string();
        assert!(text.contains("$10.00"), "{text}");
        assert!(text.contains("resets "), "{text}");

        let stored_source: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
                [&pinned_exec.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_source.as_deref(), Some(DISPATCH_WAIT_REASON_BEDROCK_BUDGET));

        // Claiming the held execution must be rejected.
        assert!(matches!(
            db.claim_execution_for_dispatch(&pinned_exec.id).unwrap(),
            DispatchClaimOutcome::Rejected
        ));

        // Probe bypass check: even refresh_execution_driver_decision with probe id cannot bypass.
        assert!(db.refresh_execution_driver_decision(&pinned_exec.id).is_err());

        // 5. Product default_driver pin also waits.
        let bedrock_product = test_support::create_test_product_named(&db, "Bedrock Default");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET default_driver='bedrock' WHERE id=?1",
                [&bedrock_product.id],
            )
            .unwrap();
        let prod_chore = test_support::create_test_chore_manual(&db, &bedrock_product.id, "product default");
        let prod_err = decide_execution_driver(
            &db.connect().unwrap(),
            &prod_chore.id,
            ExecutionKind::ChoreImplementation,
        )
        .unwrap_err();
        assert_eq!(
            prod_err.downcast_ref::<DriverAllocationWait>().unwrap().wait_source(),
            DISPATCH_WAIT_REASON_BEDROCK_BUDGET
        );

        // 6. Retry / resume of a pinned Bedrock execution is held at claim/refresh.
        let resume_predecessor = test_support::create_ready_chore_execution(&db, &pinned_chore.id);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status='orphaned', driver='bedrock' WHERE id=?1",
                [&resume_predecessor.id],
            )
            .unwrap();
        let successor = db
            .request_resume_execution(&resume_predecessor.id, 1, now - 10, "retry")
            .unwrap()
            .expect("successor created");
        assert!(matches!(
            db.claim_execution_for_dispatch(&successor.id).unwrap(),
            DispatchClaimOutcome::Rejected
        ));
        let succ_source: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
                [&successor.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(succ_source.as_deref(), Some(DISPATCH_WAIT_REASON_BEDROCK_BUDGET));

        // Raising the limit releases held pinned work immediately.
        let raised = db.set_bedrock_monthly_budget_usd(50).unwrap();
        assert!(!raised.held);
        let released_source: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
                [&pinned_exec.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(released_source, None);
        let decision = db.get_execution_driver_decision(&pinned_exec.id).unwrap().unwrap();
        assert_eq!(decision.reason, REASON_EXPLICIT);
        assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
    }

    #[test]
    fn month_rollover_and_cross_month_run_split_tokens_by_recorded_month_in_local_tz() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let tz = MonthZone::Fixed(FixedOffset::east_opt(3600).unwrap()); // UTC+01:00
        // 2026-12-31 23:55:00+01:00 and 2027-01-01 00:05:00+01:00.
        let offset = FixedOffset::east_opt(3600).unwrap();
        let dec_at = offset
            .with_ymd_and_hms(2026, 12, 31, 23, 55, 0)
            .single()
            .unwrap()
            .timestamp();
        let jan_at = offset
            .with_ymd_and_hms(2027, 1, 1, 0, 5, 0)
            .single()
            .unwrap()
            .timestamp();

        db.set_bedrock_monthly_budget_usd(10).unwrap();
        let chore = test_support::create_test_chore_manual(&db, &product.id, "spanning run");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
            .unwrap();
        let exec = test_support::create_ready_chore_execution(&db, &chore.id);
        let (_, run) = db
            .start_execution_run(&exec.id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_runs SET created_at = ?2, started_at = ?2 WHERE id = ?1",
            params![run.id, dec_at.to_string()],
        )
        .unwrap();

        // Update 1 in December: $10 (10M net input).
        conn.execute(
            "UPDATE work_runs SET model = ?2, input_tokens = 10000000, output_tokens = 0,
                    cache_creation_tokens = 0, cache_read_tokens = 0,
                    usage_unavailable = NULL, usage_updated_at = ?3
              WHERE id = ?1",
            params![run.id, ERGO_GLOBAL, dec_at],
        )
        .unwrap();
        let snap_dec = read_run_snapshot(&conn, &run.id).unwrap().unwrap();
        record_snapshot_delta_in_tz(&conn, None, &snap_dec, dec_at, tz).unwrap();

        // In December, spend is $10 -> held.
        let dec_status = evaluate_in_tz(&conn, dec_at, tz);
        assert_eq!(dec_status.month_key, "2026-12");
        assert_eq!(dec_status.spent_microusd, Some(10_000_000));
        assert_eq!(dec_status.state, BedrockBudgetState::LimitReached, "{dec_status:?}");
        assert!(dec_status.held);

        // At 2027-01-01 00:05+01:00 (before any new hook), January spend resets to $0.
        let jan_initial = evaluate_in_tz(&conn, jan_at, tz);
        assert_eq!(jan_initial.month_key, "2027-01");
        assert_eq!(jan_initial.spent_microusd, Some(0));
        assert_eq!(jan_initial.state, BedrockBudgetState::Ok);
        assert!(!jan_initial.held);

        // Update 2 in January adds $3 (cumulative 13M input -> +3M delta in 2027-01).
        conn.execute(
            "UPDATE work_runs SET input_tokens = 13000000, usage_updated_at = ?2 WHERE id = ?1",
            params![run.id, jan_at],
        )
        .unwrap();
        let snap_jan = read_run_snapshot(&conn, &run.id).unwrap().unwrap();
        record_snapshot_delta_in_tz(&conn, Some(&snap_dec), &snap_jan, jan_at, tz).unwrap();

        let dec_after = evaluate_in_tz(&conn, dec_at, tz);
        let jan_after = evaluate_in_tz(&conn, jan_at, tz);
        assert_eq!(dec_after.spent_microusd, Some(10_000_000));
        assert_eq!(jan_after.spent_microusd, Some(3_000_000));
        assert!(!jan_after.held);

        // Non-monotonic full replacement reduces total from 13M to 11M (takes 2M from Jan, leaving 1M).
        conn.execute(
            "UPDATE work_runs SET input_tokens = 11000000, usage_updated_at = ?2 WHERE id = ?1",
            params![run.id, jan_at],
        )
        .unwrap();
        let snap_adj = read_run_snapshot(&conn, &run.id).unwrap().unwrap();
        record_snapshot_delta_in_tz(&conn, Some(&snap_jan), &snap_adj, jan_at, tz).unwrap();
        assert_eq!(evaluate_in_tz(&conn, dec_at, tz).spent_microusd, Some(10_000_000));
        assert_eq!(evaluate_in_tz(&conn, jan_at, tz).spent_microusd, Some(1_000_000));

        // Verify local-time reset releases held work after rollover using NowGuard on real Local month.
        let curr_month_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
        let prev_month_epoch = curr_month_epoch - 40 * 86_400;
        let (_dir2, db2) = test_support::open_db();
        let prod2 = test_support::create_test_product(&db2);
        db2.set_bedrock_monthly_budget_usd(5).unwrap();
        record_bedrock_spend_usd(&db2, &prod2.id, 5, prev_month_epoch);
        let parked = {
            let _prev = NowGuard::set(prev_month_epoch);
            let chore = test_support::create_test_chore_manual(&db2, &prod2.id, "parked over the month boundary");
            db2.connect()
                .unwrap()
                .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
                .unwrap();
            let parked = test_support::create_ready_chore_execution(&db2, &chore.id);
            assert!(matches!(
                db2.claim_execution_for_dispatch(&parked.id).unwrap(),
                DispatchClaimOutcome::Rejected
            ));
            parked
        };
        let _g = NowGuard::set(curr_month_epoch);
        let rolled = db2.bedrock_monthly_budget_status().unwrap();
        assert_eq!(rolled.spent_microusd, Some(0));
        assert!(!rolled.held);
        assert!(matches!(
            db2.claim_execution_for_dispatch(&parked.id).unwrap(),
            DispatchClaimOutcome::Won
        ));
    }

    #[test]
    fn upgrade_boundary_seeds_preexisting_run_tokens_into_prior_month() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let offset = FixedOffset::east_opt(0).unwrap();
        let tz = MonthZone::Fixed(offset);
        let nov_at = offset
            .with_ymd_and_hms(2026, 11, 30, 23, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let dec_at = offset
            .with_ymd_and_hms(2026, 12, 1, 1, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let chore = test_support::create_test_chore_manual(&db, &product.id, "upgrade span");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
            .unwrap();
        let exec = test_support::create_ready_chore_execution(&db, &chore.id);
        let (_, run) = db
            .start_execution_run(&exec.id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_runs SET created_at = ?2, started_at = ?2, model = ?3,
                    input_tokens = 4000000, output_tokens = 0,
                    cache_creation_tokens = 0, cache_read_tokens = 0,
                    usage_unavailable = NULL, usage_updated_at = ?4
              WHERE id = ?1",
            params![run.id, nov_at.to_string(), ERGO_GLOBAL, nov_at],
        )
        .unwrap();
        let prev = read_run_snapshot(&conn, &run.id).unwrap().unwrap();
        conn.execute(
            "UPDATE work_runs SET input_tokens = 6000000, usage_updated_at = ?2 WHERE id = ?1",
            params![run.id, dec_at],
        )
        .unwrap();
        let next = read_run_snapshot(&conn, &run.id).unwrap().unwrap();
        record_snapshot_delta_in_tz(&conn, Some(&prev), &next, dec_at, tz).unwrap();

        assert_eq!(evaluate_in_tz(&conn, nov_at, tz).spent_microusd, Some(4_000_000));
        assert_eq!(evaluate_in_tz(&conn, dec_at, tz).spent_microusd, Some(2_000_000));
    }

    #[test]
    fn fail_closed_on_missing_or_unreadable_data_and_never_launched_counts_as_zero() {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        // 1. Pre-start never-launched run counts as zero.
        {
            let (_dir, db) = test_support::open_db();
            let product = test_support::create_test_product(&db);
            let chore = test_support::create_test_chore_manual(&db, &product.id, "never launched");
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
                .unwrap();
            let exec = test_support::create_ready_chore_execution(&db, &chore.id);
            db.fail_execution_start(&exec.id, "agent-bedrock", None, "missing token")
                .unwrap();
            let status = db.bedrock_monthly_budget_status().unwrap();
            assert_eq!(status.spent_microusd, Some(0));
            assert_eq!(status.unmeasured_runs, 0);
            assert!(!status.held);
            let tokens = status.token_usage.unwrap();
            assert_eq!(tokens.total_tokens, 0);
            assert_eq!(tokens.runs_without_tokens, 0);
        }

        // 2. Launched run with no recorded tokens is charged the reservation (never
        //    treated as free, not a hold), while its own unstarted launch
        //    revalidation does not self-block.
        {
            let (_dir, db) = test_support::open_db();
            let product = test_support::create_test_product(&db);
            let chore = test_support::create_test_chore_manual(&db, &product.id, "launched blank");
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
                .unwrap();
            let exec = test_support::create_ready_chore_execution(&db, &chore.id);
            let (_, run) = db
                .start_execution_run(&exec.id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
                .unwrap();
            // Worker spawn revalidates the execution right after start_execution_run
            // inserts the fresh active run row with the default usage_unavailable text.
            let self_decision = db
                .refresh_execution_driver_decision(&exec.id)
                .expect("fresh unstarted run must not block its own launch")
                .unwrap();
            assert_eq!(self_decision.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
            // Freeze driver/model just as launch composition does before spawning.
            db.record_execution_launch_config(&exec.id, DRIVER_SLUG_BEDROCK, ERGO_GLOBAL, None)
                .unwrap();

            // The pending run is charged a reservation instead of holding Bedrock.
            let status = db.bedrock_monthly_budget_status().unwrap();
            assert!(!status.held, "{status:?}");
            assert_eq!(status.unmeasured_runs, 0);
            assert_eq!(status.spent_microusd, Some(BEDROCK_UNMEASURED_RUN_RESERVATION_MICROUSD));
            assert_eq!(status.token_usage.unwrap().runs_without_tokens, 1);

            // A different execution is still admitted while the first run is pending.
            let other_chore = test_support::create_test_chore_manual(&db, &product.id, "second bedrock");
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&other_chore.id])
                .unwrap();
            let other_exec = test_support::create_ready_chore_execution(&db, &other_chore.id);
            assert!(budget_admits(&db, &other_exec.id));

            // A transcript alone does not make the pending run unmeasurable, but an
            // explicit usage_unavailable reason fails closed even on the execution's
            // own revalidation.
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET transcript_path='/tmp/t.jsonl' WHERE id=?1",
                    [&run.id],
                )
                .unwrap();
            assert!(budget_admits(&db, &exec.id));

            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET transcript_path=NULL, usage_unavailable='collector error' WHERE id=?1",
                    [&run.id],
                )
                .unwrap();
            assert!(db.refresh_execution_driver_decision(&exec.id).is_err());

            // An in-progress run that stays tokenless past the grace window fails closed.
            let stale = (now - BEDROCK_PENDING_RUN_GRACE_SECS - 60).to_string();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET usage_unavailable=?3, started_at=?2, created_at=?2 WHERE id=?1",
                    params![run.id, stale, boss_protocol::DEFAULT_NO_TOKEN_USAGE_REASON],
                )
                .unwrap();
            assert!(!budget_admits(&db, &other_exec.id));
            let stale_status = db.bedrock_monthly_budget_status().unwrap();
            assert!(stale_status.held);
            assert_eq!(stale_status.unmeasured_runs, 1);
        }

        // 4. Unpriced Bedrock model fails closed.
        {
            let (_dir, db) = test_support::open_db();
            let product = test_support::create_test_product(&db);
            let chore = test_support::create_test_chore_manual(&db, &product.id, "unpriced");
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
                .unwrap();
            let exec = test_support::create_ready_chore_execution(&db, &chore.id);
            let (_, _run) = db
                .start_execution_run(&exec.id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
                .unwrap();
            db.set_run_cost_snapshot(
                &exec.id,
                boss_engine_storage_values::RunCostSnapshot::builder()
                    .model("us.amazon.unpriced-9.9")
                    .input_tokens(1000)
                    .output_tokens(100)
                    .cache_creation_tokens(0)
                    .cache_read_tokens(0)
                    .build(),
            )
            .unwrap();
            let status = db.bedrock_monthly_budget_status().unwrap();
            assert_eq!(status.state, BedrockBudgetState::Unavailable);
            assert!(status.held);
            assert_eq!(status.unpriced_models, vec!["us.amazon.unpriced-9.9".to_owned()]);
        }

        // 5. Unreadable limit metadata fails closed.
        {
            let (_dir, db) = test_support::open_db();
            db.set_metadata(METADATA_KEY_BEDROCK_MONTHLY_BUDGET_USD, "unlimited")
                .unwrap();
            let status = db.bedrock_monthly_budget_status().unwrap();
            assert_eq!(status.state, BedrockBudgetState::Unavailable);
            assert!(status.held);
            assert_eq!(status.limit_usd, None);
        }

        // 6. Partial token classes and usage_unavailable fail closed.
        {
            let (_dir, db) = test_support::open_db();
            let product = test_support::create_test_product(&db);
            let chore = test_support::create_test_chore_manual(&db, &product.id, "partial");
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
                .unwrap();
            let exec = test_support::create_ready_chore_execution(&db, &chore.id);
            let (_, _run) = db
                .start_execution_run(&exec.id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
                .unwrap();
            db.set_run_cost_snapshot(
                &exec.id,
                boss_engine_storage_values::RunCostSnapshot::builder()
                    .model(ERGO_GLOBAL)
                    .input_tokens(1000)
                    .output_tokens(100)
                    .build(),
            )
            .unwrap();
            let partial = db.bedrock_monthly_budget_status().unwrap();
            assert_eq!(partial.state, BedrockBudgetState::Unavailable);
            assert!(partial.held);
            assert!(partial.reason.as_deref().unwrap().contains("incomplete token classes"));

            db.set_run_cost_snapshot(
                &exec.id,
                boss_engine_storage_values::RunCostSnapshot::builder()
                    .model(ERGO_GLOBAL)
                    .input_tokens(1000)
                    .output_tokens(100)
                    .cache_creation_tokens(0)
                    .cache_read_tokens(0)
                    .usage_unavailable("missing subagent usage")
                    .build(),
            )
            .unwrap();
            let unavail = db.bedrock_monthly_budget_status().unwrap();
            assert_eq!(unavail.state, BedrockBudgetState::Unavailable);
            assert!(unavail.held);
            assert!(unavail.reason.as_deref().unwrap().contains("usage unavailable"));
        }

        // 7. Unreadable timestamp fails closed; finished unmeasured run from prior month does not block current month.
        {
            let (_dir, db) = test_support::open_db();
            let product = test_support::create_test_product(&db);
            let chore = test_support::create_test_chore_manual(&db, &product.id, "old unmeasured");
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
                .unwrap();
            let exec = test_support::create_ready_chore_execution(&db, &chore.id);
            let old = (now - 45 * 86_400).to_string();
            db.create_run(
                CreateRunInput::builder()
                    .execution_id(&exec.id)
                    .agent_id("agent-bedrock")
                    .status("failed")
                    .started_at(&old)
                    .finished_at(&old)
                    .build(),
            )
            .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET started_at = ?2 WHERE id = ?1",
                    params![exec.id, old],
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET created_at = ?2 WHERE execution_id = ?1",
                    params![exec.id, old],
                )
                .unwrap();
            assert!(!db.bedrock_monthly_budget_status().unwrap().held);

            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET started_at = 'not-a-timestamp' WHERE execution_id = ?1",
                    [&exec.id],
                )
                .unwrap();
            let bad = db.bedrock_monthly_budget_status().unwrap();
            assert_eq!(bad.state, BedrockBudgetState::Unavailable);
            assert!(bad.held);
            assert!(bad.reason.as_deref().unwrap().contains("unreadable started_at"));
        }

        // 8. Zero tokens explicitly recorded on a priced model counts as $0 (not missing).
        {
            let (_dir, db) = test_support::open_db();
            let product = test_support::create_test_product(&db);
            record_bedrock_spend_usd(&db, &product.id, 0, now);
            let status = db.bedrock_monthly_budget_status().unwrap();
            assert_eq!(status.spent_microusd, Some(0));
            assert_eq!(status.unmeasured_runs, 0);
            assert!(!status.held);
        }
    }

    /// Whether the monthly budget alone lets a launch of `execution_id` proceed.
    fn budget_admits(db: &WorkDb, execution_id: &str) -> bool {
        let conn = db.connect().unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        active_wait(&conn, now, None, Some(execution_id)).is_none()
    }

    fn bedrock_exec(db: &WorkDb, product_id: &str, name: &str) -> String {
        let chore = test_support::create_test_chore_manual(db, product_id, name.to_owned());
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
            .unwrap();
        test_support::create_ready_chore_execution(db, &chore.id).id
    }

    fn start_bedrock_run(db: &WorkDb, execution_id: &str) -> String {
        db.start_execution_run(execution_id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .expect("start bedrock run")
            .1
            .id
    }

    fn snapshot(model: &str, input_tokens: i64) -> boss_engine_storage_values::RunCostSnapshot {
        boss_engine_storage_values::RunCostSnapshot::builder()
            .model(model)
            .input_tokens(input_tokens)
            .output_tokens(0)
            .cache_creation_tokens(0)
            .cache_read_tokens(0)
            .build()
    }

    #[test]
    fn a_spawn_that_fails_before_launch_leaves_bedrock_eligible() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let execution_id = bedrock_exec(&db, &product.id, "spawn fails");
        let run_id = start_bedrock_run(&db, &execution_id);
        // The spawn path holds this guard; returning early drops it armed.
        drop(crate::ProviderNeverReachedOnDrop::new(&db, &execution_id));
        fail_run(&db, &execution_id, &run_id);

        let status = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(status.unmeasured_runs, 0);
        assert!(!status.held, "{status:?}");
        let next = bedrock_exec(&db, &product.id, "next");
        assert!(db.refresh_execution_driver_decision(&next).is_ok());
    }

    #[test]
    fn a_pre_start_failure_after_a_measured_session_leaves_bedrock_eligible() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let execution_id = bedrock_exec(&db, &product.id, "restarted");
        let session = start_bedrock_run(&db, &execution_id);
        db.set_run_cost_snapshot(&execution_id, snapshot(ERGO_GLOBAL, 1000))
            .unwrap();
        db.finish_execution_run(
            boss_protocol::FinishExecutionRunInput::builder()
                .execution_id(&execution_id)
                .run_id(&session)
                .execution_status(boss_protocol::ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'ready', finished_at = NULL WHERE id = ?1",
                [&execution_id],
            )
            .unwrap();
        db.record_pre_start_failure(&execution_id, "agent-bedrock", None, "cube lease failed", &[])
            .unwrap();

        let status = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(status.unmeasured_runs, 0);
        assert!(!status.held, "{status:?}");
    }

    #[test]
    fn an_unmarked_unmeasured_run_is_charged_the_reservation_when_the_execution_start_time_is_cleared() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let execution_id = bedrock_exec(&db, &product.id, "worker may exist");
        let run_id = start_bedrock_run(&db, &execution_id);
        fail_run(&db, &execution_id, &run_id);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET started_at = NULL WHERE id = ?1",
                [&execution_id],
            )
            .unwrap();

        // A finished tokenless run is charged the reservation, not held forever.
        let status = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(status.unmeasured_runs, 0);
        assert!(!status.held, "{status:?}");
        assert_eq!(status.spent_microusd, Some(BEDROCK_UNMEASURED_RUN_RESERVATION_MICROUSD));
    }

    #[test]
    fn a_pending_run_with_no_usage_yet_does_not_hold_other_launches() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let first = bedrock_exec(&db, &product.id, "first");
        start_bedrock_run(&db, &first);
        let second = bedrock_exec(&db, &product.id, "second");

        let status = db.bedrock_monthly_budget_status().unwrap();
        assert!(!status.held, "{status:?}");
        assert_eq!(status.state, BedrockBudgetState::Ok);
        assert!(budget_admits(&db, &second));
    }

    #[test]
    fn a_limit_hold_caused_only_by_a_reservation_is_rechecked_and_releases_when_usage_lands() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        db.set_bedrock_monthly_budget_usd(5).unwrap();
        let exec = bedrock_exec(&db, &product.id, "in flight");
        start_bedrock_run(&db, &exec);

        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let wait = {
            let conn = db.connect().unwrap();
            active_wait(&conn, now, None, None).expect("reservation reaches the limit")
        };
        assert_eq!(wait.until_epoch_s, now + BEDROCK_BUDGET_UNAVAILABLE_RECHECK_SECS);
        let status = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(status.state, BedrockBudgetState::LimitReached);
        assert!(
            status.reason.as_deref().unwrap().contains("reserved for 1 run(s)"),
            "{status:?}"
        );

        // Real usage far below the reservation lands; no limit or flag change.
        db.set_run_cost_snapshot(&exec, snapshot(ERGO_GLOBAL, 1000)).unwrap();
        let conn = db.connect().unwrap();
        assert!(active_wait(&conn, now + BEDROCK_BUDGET_UNAVAILABLE_RECHECK_SECS, None, None).is_none());
    }

    #[test]
    fn a_finished_tokenless_run_is_charged_and_the_limit_still_applies() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let first = bedrock_exec(&db, &product.id, "dies early");
        let run = start_bedrock_run(&db, &first);
        fail_run(&db, &first, &run);

        let status = db.bedrock_monthly_budget_status().unwrap();
        assert!(!status.held, "{status:?}");
        let next = bedrock_exec(&db, &product.id, "next");
        assert!(db.refresh_execution_driver_decision(&next).is_ok());

        // The reservation counts toward the limit: a limit at or below it holds,
        // and raising the limit releases the hold.
        db.set_bedrock_monthly_budget_usd(5).unwrap();
        let limited = db.bedrock_monthly_budget_status().unwrap();
        assert_eq!(limited.state, BedrockBudgetState::LimitReached);
        assert!(limited.held);
        assert!(db.refresh_execution_driver_decision(&next).is_err());
        db.set_bedrock_monthly_budget_usd(200).unwrap();
        assert!(!db.bedrock_monthly_budget_status().unwrap().held);
        assert!(db.refresh_execution_driver_decision(&next).is_ok());
    }

    fn fail_run(db: &WorkDb, execution_id: &str, run_id: &str) {
        db.finish_execution_run(
            boss_protocol::FinishExecutionRunInput::builder()
                .execution_id(execution_id)
                .run_id(run_id)
                .execution_status(boss_protocol::ExecutionStatus::Failed)
                .run_status("failed")
                .build(),
        )
        .unwrap();
    }

    #[test]
    fn kill_switch_releases_budget_waits_and_reports_no_hold() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        db.set_bedrock_monthly_budget_usd(5).unwrap();
        record_bedrock_spend_usd(&db, &product.id, 5, boss_engine_utils::epoch_time::now_epoch_secs());
        let parked = bedrock_exec(&db, &product.id, "parked");
        assert!(matches!(
            db.claim_execution_for_dispatch(&parked).unwrap(),
            DispatchClaimOutcome::Rejected
        ));
        // The concurrency switch does not touch this gate.
        db.set_bedrock_concurrency_cap(false).unwrap();
        assert!(db.bedrock_monthly_budget_status().unwrap().held);

        db.set_bedrock_monthly_budget_enforcement(false).unwrap();
        let off = db.bedrock_monthly_budget_status().unwrap();
        assert!(!off.held);
        assert_eq!(off.state, BedrockBudgetState::Ok);
        assert_eq!(off.reason, None);
        assert_eq!(off.spent_microusd, Some(5_000_000));
        assert!(matches!(
            db.claim_execution_for_dispatch(&parked).unwrap(),
            DispatchClaimOutcome::Won
        ));

        db.set_bedrock_monthly_budget_enforcement(true).unwrap();
        assert!(db.bedrock_monthly_budget_status().unwrap().held);
    }

    #[test]
    fn a_rejected_ledger_write_rolls_back_the_run_snapshot() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let exec = bedrock_exec(&db, &product.id, "atomic");
        let run = start_bedrock_run(&db, &exec);
        db.set_run_cost_snapshot(&exec, snapshot(ERGO_GLOBAL, 1_000_000))
            .unwrap();
        db.connect()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_ledger BEFORE UPDATE ON bedrock_monthly_usage
                 BEGIN SELECT RAISE(ABORT, 'ledger rejected'); END;",
            )
            .unwrap();
        assert!(
            db.set_run_cost_snapshot(&exec, snapshot(ERGO_GLOBAL, 3_000_000))
                .is_err()
        );
        let (run_tokens, ledger_tokens): (i64, i64) = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT input_tokens,
                        (SELECT SUM(input_tokens) FROM bedrock_monthly_usage WHERE run_id = ?1)
                   FROM work_runs WHERE id = ?1",
                [&run],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((run_tokens, ledger_tokens), (1_000_000, 1_000_000));
    }

    #[test]
    fn model_corrections_apply_when_token_totals_do_not_change() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let exec = bedrock_exec(&db, &product.id, "corrected");
        start_bedrock_run(&db, &exec);
        let status_for = |model: &str| {
            db.set_run_cost_snapshot(&exec, snapshot(model, 1_000_000)).unwrap();
            db.bedrock_monthly_budget_status().unwrap()
        };
        assert_eq!(status_for(ERGO_GLOBAL).spent_microusd, Some(1_000_000));
        assert!(status_for("vendor.unpriced-model").held);
        assert!(status_for(MIXED_MODEL_SENTINEL).held);
        let dearer = status_for("claude-opus-4-8");
        assert!(dearer.spent_microusd.unwrap() > 1_000_000, "{dearer:?}");
    }

    #[test]
    fn a_zero_delta_update_after_seeding_writes_no_current_month_row() {
        let (_dir, db) = test_support::open_db();
        let product = test_support::create_test_product(&db);
        let offset = FixedOffset::east_opt(0).unwrap();
        let tz = MonthZone::Fixed(offset);
        let at = |month, day| {
            offset
                .with_ymd_and_hms(2026, month, day, 1, 0, 0)
                .single()
                .unwrap()
                .timestamp()
        };
        let (nov_at, dec_at) = (at(11, 30), at(12, 1));
        let exec = bedrock_exec(&db, &product.id, "idle over the boundary");
        let run = start_bedrock_run(&db, &exec);
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_runs SET created_at = ?2, started_at = ?2, model = ?3,
                    input_tokens = 4000000, output_tokens = 0,
                    cache_creation_tokens = 0, cache_read_tokens = 0,
                    usage_unavailable = NULL, usage_updated_at = ?4
              WHERE id = ?1",
            params![run, nov_at.to_string(), ERGO_GLOBAL, nov_at],
        )
        .unwrap();
        let prev = read_run_snapshot(&conn, &run).unwrap().unwrap();
        record_snapshot_delta_in_tz(&conn, Some(&prev), &prev, dec_at, tz).unwrap();
        let months: Vec<String> = conn
            .prepare("SELECT month_key FROM bedrock_monthly_usage WHERE run_id = ?1")
            .unwrap()
            .query_map([&run], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(months, ["2026-11"]);
    }

    fn spend_test_insert_exec(conn: &Connection, id: &str, driver: Option<&str>) {
        conn.execute(
            "INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, driver)
             VALUES (?1, ?2, 'chore_implementation', 'completed', 'repo', '100', ?3)",
            params![id, format!("item-{id}"), driver],
        )
        .unwrap();
    }

    fn spend_test_insert_decision(conn: &Connection, exec_id: &str, driver: &str) {
        conn.execute(
            "INSERT INTO execution_driver_decisions(execution_id, work_item_id, driver, reason, created_at)
             VALUES (?1, ?2, ?3, 'allocation', '100')",
            params![exec_id, format!("item-{exec_id}"), driver],
        )
        .unwrap();
    }

    fn spend_test_insert_run(
        conn: &Connection,
        id: &str,
        exec_id: &str,
        status: &str,
        tokens: Option<(i64, i64, i64, i64)>,
        at: i64,
    ) {
        conn.execute(
            "INSERT INTO work_runs(
                 id, execution_id, agent_id, status, created_at, started_at, finished_at,
                 model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                 usage_updated_at, usage_unavailable
             ) VALUES (?1, ?2, 'agent', ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?4, NULL)",
            params![
                id,
                exec_id,
                status,
                at.to_string(),
                (status == "completed").then(|| at.to_string()),
                ERGO_GLOBAL,
                tokens.map(|t| t.0),
                tokens.map(|t| t.1),
                tokens.map(|t| t.2),
                tokens.map(|t| t.3),
            ],
        )
        .unwrap();
    }

    fn spend_test_insert_month_row(
        conn: &Connection,
        run_id: &str,
        month_key: &str,
        input_tokens: i64,
        recorded_at: i64,
    ) {
        conn.execute(
            "INSERT INTO bedrock_monthly_usage(
                 run_id, month_key, model, input_tokens, output_tokens,
                 cache_creation_tokens, cache_read_tokens, recorded_at
             ) VALUES (?1, ?2, ?3, ?4, 0, 0, 0, ?5)",
            params![run_id, month_key, ERGO_GLOBAL, input_tokens, recorded_at],
        )
        .unwrap();
    }

    fn spend_query_plan(conn: &Connection, sql: &str, month_key: &str) -> String {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params![month_key, DRIVER_SLUG_BEDROCK], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n")
    }

    /// A mixed run history covering explicit Bedrock drivers, decision-only
    /// Bedrock drivers, non-Bedrock overrides, missing/partial/in-progress
    /// usage, cross-month ledger rows, and never-launched runs.
    fn seed_mixed_bedrock_spend_fixture(conn: &Connection) -> (i64, String) {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let month_key = month_key_for_epoch_in_tz(now, MonthZone::Local).unwrap();
        let previous_month = now - 40 * 86_400;

        // Explicit execution driver.
        spend_test_insert_exec(conn, "exec-a", Some(DRIVER_SLUG_BEDROCK));
        spend_test_insert_run(conn, "run-a", "exec-a", "completed", Some((1_000_000, 0, 0, 0)), now);
        spend_test_insert_run(conn, "run-a2", "exec-a", "completed", Some((500_000, 0, 0, 0)), now);
        spend_test_insert_month_row(conn, "run-a", &month_key, 1_000_000, now);

        // Unset execution driver, Bedrock allocation decision.
        spend_test_insert_exec(conn, "exec-b", None);
        spend_test_insert_decision(conn, "exec-b", DRIVER_SLUG_BEDROCK);
        spend_test_insert_run(conn, "run-b", "exec-b", "completed", Some((2_000_000, 0, 0, 0)), now);
        spend_test_insert_month_row(conn, "run-b", &month_key, 2_000_000, now);

        // The execution's own driver wins over the decision.
        spend_test_insert_exec(conn, "exec-c", Some("claude"));
        spend_test_insert_decision(conn, "exec-c", DRIVER_SLUG_BEDROCK);
        spend_test_insert_run(conn, "run-c", "exec-c", "completed", Some((9_000_000, 0, 0, 0)), now);
        spend_test_insert_month_row(conn, "run-c", &month_key, 9_000_000, now);

        // Non-Bedrock decision with an unset execution driver.
        spend_test_insert_exec(conn, "exec-d", None);
        spend_test_insert_decision(conn, "exec-d", "claude");
        spend_test_insert_run(conn, "run-d", "exec-d", "completed", Some((8_000_000, 0, 0, 0)), now);

        // Unset driver and no decision.
        spend_test_insert_exec(conn, "exec-e", None);
        spend_test_insert_run(conn, "run-e", "exec-e", "completed", Some((7_000_000, 0, 0, 0)), now);

        // Bedrock overrides a non-Bedrock decision; incomplete token classes.
        spend_test_insert_exec(conn, "exec-f", Some(DRIVER_SLUG_BEDROCK));
        spend_test_insert_decision(conn, "exec-f", "claude");
        spend_test_insert_run(conn, "run-f", "exec-f", "completed", Some((1_000_000, 0, 0, 0)), now);
        conn.execute(
            "UPDATE work_runs SET output_tokens = NULL, cache_creation_tokens = NULL, cache_read_tokens = NULL
              WHERE id = 'run-f'",
            [],
        )
        .unwrap();

        // In-progress tokenless run inside the grace window.
        spend_test_insert_exec(conn, "exec-g", Some(DRIVER_SLUG_BEDROCK));
        spend_test_insert_run(conn, "run-g", "exec-g", "active", None, now);

        // Explicit usage-unavailable reason.
        spend_test_insert_exec(conn, "exec-h", Some(DRIVER_SLUG_BEDROCK));
        spend_test_insert_run(conn, "run-h", "exec-h", "completed", None, now);
        conn.execute(
            "UPDATE work_runs SET usage_unavailable = 'collector failed' WHERE id = 'run-h'",
            [],
        )
        .unwrap();

        // A previous-month-only ledger row and activity.
        spend_test_insert_exec(conn, "exec-i", Some(DRIVER_SLUG_BEDROCK));
        spend_test_insert_run(
            conn,
            "run-i",
            "exec-i",
            "completed",
            Some((3_000_000, 0, 0, 0)),
            previous_month,
        );
        let previous_month_key = month_key_for_epoch_in_tz(previous_month, MonthZone::Local).unwrap();
        spend_test_insert_month_row(conn, "run-i", &previous_month_key, 3_000_000, previous_month);

        // Decision-only Bedrock run spanning both months.
        spend_test_insert_exec(conn, "exec-j", None);
        spend_test_insert_decision(conn, "exec-j", DRIVER_SLUG_BEDROCK);
        spend_test_insert_run(conn, "run-j", "exec-j", "completed", Some((4_000_000, 0, 0, 0)), now);
        spend_test_insert_month_row(conn, "run-j", &previous_month_key, 1_000_000, previous_month);
        spend_test_insert_month_row(conn, "run-j", &month_key, 3_000_000, now);

        // Never reached the provider: no transcript and no tokens.
        spend_test_insert_exec(conn, "exec-k", Some(DRIVER_SLUG_BEDROCK));
        spend_test_insert_run(conn, "run-k", "exec-k", "completed", None, now);
        conn.execute("UPDATE work_runs SET provider_never_reached = 1 WHERE id = 'run-k'", [])
            .unwrap();

        // Stale in-progress tokenless run past the grace window.
        spend_test_insert_exec(conn, "exec-l", Some(DRIVER_SLUG_BEDROCK));
        spend_test_insert_run(
            conn,
            "run-l",
            "exec-l",
            "active",
            None,
            now - BEDROCK_PENDING_RUN_GRACE_SECS - 60,
        );

        (now, month_key)
    }

    #[test]
    fn bedrock_spend_queries_use_indexes_instead_of_scanning_runs() {
        let (_dir, db) = test_support::open_db();
        let conn = db.connect().unwrap();
        let (_now, month_key) = seed_mixed_bedrock_spend_fixture(&conn);

        let audit_plan = spend_query_plan(&conn, BEDROCK_RUN_AUDIT_SQL, &month_key);
        eprintln!("bedrock audit plan:\n{audit_plan}");
        let audit_lower = audit_plan.to_ascii_lowercase();
        assert!(!audit_lower.contains("scan wr"), "audit scans work_runs:\n{audit_plan}");
        assert!(
            !audit_lower.contains("scan we"),
            "audit scans work_executions:\n{audit_plan}"
        );
        assert!(
            audit_plan.contains("work_executions_driver_idx"),
            "audit must seek explicit-driver executions:\n{audit_plan}"
        );
        assert!(
            audit_plan.contains("execution_driver_decisions_driver_idx"),
            "audit must seek decision-only Bedrock executions:\n{audit_plan}"
        );

        let monthly_plan = spend_query_plan(&conn, BEDROCK_MONTHLY_USAGE_SQL, &month_key);
        eprintln!("bedrock monthly plan:\n{monthly_plan}");
        let monthly_lower = monthly_plan.to_ascii_lowercase();
        assert!(
            !monthly_lower.contains("scan wr"),
            "monthly query scans work_runs:\n{monthly_plan}"
        );
        assert!(
            !monthly_lower.contains("scan we"),
            "monthly query scans work_executions:\n{monthly_plan}"
        );
        assert!(
            monthly_plan.contains("bedrock_monthly_usage_month_idx"),
            "monthly query must start from the month index:\n{monthly_plan}"
        );
    }

    #[test]
    fn indexed_bedrock_spend_queries_match_legacy_results_on_mixed_runs() {
        let (_dir, db) = test_support::open_db();
        let conn = db.connect().unwrap();
        let (now, month_key) = seed_mixed_bedrock_spend_fixture(&conn);

        let old_audit = query_run_audit_rows(&conn, LEGACY_BEDROCK_RUN_AUDIT_SQL, &month_key).unwrap();
        let new_audit = query_run_audit_rows(&conn, BEDROCK_RUN_AUDIT_SQL, &month_key).unwrap();
        assert_eq!(new_audit, old_audit);

        let old_monthly = query_monthly_usage_rows(&conn, LEGACY_BEDROCK_MONTHLY_USAGE_SQL, &month_key).unwrap();
        let new_monthly = query_monthly_usage_rows(&conn, BEDROCK_MONTHLY_USAGE_SQL, &month_key).unwrap();
        assert_eq!(new_monthly, old_monthly);

        let mut old_reserved = Reserved::default();
        let old_status = evaluate_inner_with_queries(
            &conn,
            now,
            MonthZone::Local,
            None,
            &mut old_reserved,
            &LEGACY_SPEND_QUERIES,
        )
        .unwrap();
        let mut new_reserved = Reserved::default();
        let new_status =
            evaluate_inner_with_queries(&conn, now, MonthZone::Local, None, &mut new_reserved, &SPEND_QUERIES).unwrap();
        assert_eq!(new_status, old_status);
        assert_eq!(new_reserved.runs, old_reserved.runs);
        assert_eq!(new_reserved.microusd, old_reserved.microusd);
        assert!(
            new_status.held,
            "the stale tokenless in-progress run must hold: {new_status:?}"
        );
    }

    #[test]
    #[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
    fn bedrock_spend_driver_lookup_scale_measurement() {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let month_key = month_key_for_epoch_in_tz(now, MonthZone::Local).unwrap();
        let (_dir, db) = crate::test_support::open_seeded_wal_db(|conn| {
            conn.execute_batch(&format!(
                "BEGIN;
                 WITH RECURSIVE n(v) AS (SELECT 1 UNION ALL SELECT v + 1 FROM n WHERE v < 50000)
                 INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, driver)
                 SELECT 'exec_' || v, 'item_' || v, 'chore_implementation', 'completed',
                        'https://github.com/test/repo', '{now}',
                        CASE WHEN v <= 10 THEN 'bedrock' WHEN v <= 20 THEN NULL ELSE 'claude' END
                 FROM n;
                 WITH RECURSIVE n(v) AS (SELECT 1 UNION ALL SELECT v + 1 FROM n WHERE v < 50000)
                 INSERT INTO execution_driver_decisions(execution_id, work_item_id, driver, reason, created_at)
                 SELECT 'exec_' || v, 'item_' || v,
                        CASE WHEN v BETWEEN 11 AND 20 THEN 'bedrock' ELSE 'claude' END,
                        'allocation', '{now}'
                 FROM n;
                 WITH RECURSIVE n(v) AS (SELECT 1 UNION ALL SELECT v + 1 FROM n WHERE v < 50000)
                 INSERT INTO work_runs(
                     id, execution_id, agent_id, status, created_at, started_at, finished_at,
                     model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                     usage_updated_at, usage_unavailable
                 )
                 SELECT 'run_' || v, 'exec_' || v, 'agent', 'completed', '{now}', '{now}', '{now}',
                        CASE WHEN v <= 20 THEN '{ERGO_GLOBAL}' ELSE 'claude-sonnet-4-5' END,
                        CASE WHEN v <= 20 THEN 1000000 ELSE NULL END,
                        CASE WHEN v <= 20 THEN 0 ELSE NULL END,
                        CASE WHEN v <= 20 THEN 0 ELSE NULL END,
                        CASE WHEN v <= 20 THEN 0 ELSE NULL END,
                        CASE WHEN v <= 20 THEN {now} ELSE NULL END,
                        NULL
                 FROM n;
                 COMMIT;
                 ANALYZE;"
            ))
            .unwrap();
        });
        let conn = db.connect().unwrap();
        let counts: (i64, i64) = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM work_runs),
                        (SELECT COUNT(*) FROM work_runs wr
                           JOIN work_executions we ON we.id = wr.execution_id
                           LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
                          WHERE COALESCE(we.driver, edd.driver) = 'bedrock')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (50_000, 20));

        let old_plan = spend_query_plan(&conn, LEGACY_BEDROCK_RUN_AUDIT_SQL, &month_key);
        let new_plan = spend_query_plan(&conn, BEDROCK_RUN_AUDIT_SQL, &month_key);
        eprintln!("bedrock scale legacy plan:\n{old_plan}");
        eprintln!("bedrock scale indexed plan:\n{new_plan}");
        assert!(!new_plan.to_ascii_lowercase().contains("scan wr"));
        assert!(!new_plan.to_ascii_lowercase().contains("scan we"));

        let mut old_samples = Vec::new();
        let mut new_samples = Vec::new();
        for _ in 0..7 {
            let started = std::time::Instant::now();
            let mut old_reserved = Reserved::default();
            let old_status = evaluate_inner_with_queries(
                &conn,
                now,
                MonthZone::Local,
                None,
                &mut old_reserved,
                &LEGACY_SPEND_QUERIES,
            )
            .unwrap();
            old_samples.push(started.elapsed());

            let started = std::time::Instant::now();
            let mut new_reserved = Reserved::default();
            let new_status =
                evaluate_inner_with_queries(&conn, now, MonthZone::Local, None, &mut new_reserved, &SPEND_QUERIES)
                    .unwrap();
            new_samples.push(started.elapsed());

            assert_eq!(new_status, old_status);
            assert_eq!(new_reserved.runs, old_reserved.runs);
            assert_eq!(new_reserved.microusd, old_reserved.microusd);
        }
        let median = |mut samples: Vec<std::time::Duration>| {
            samples.sort();
            samples[samples.len() / 2]
        };
        eprintln!(
            "bedrock spend scale: {counts:?}; legacy median {:?}, indexed median {:?} (7 runs each)",
            median(old_samples),
            median(new_samples)
        );
    }
}
