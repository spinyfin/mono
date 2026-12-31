//! Admission caps for OpenRouter workers: one stored maximum per model.
//!
//! DeepSeek (`openrouter`) defaults to 1 worker and Ergo (`openrouter-ergo`)
//! defaults to 2 workers, matching Bedrock's default ceiling. Both are settable
//! from 1 to 8. Occupancy is counted separately per model so DeepSeek runs do
//! not hold up Ergo runs and vice versa. Lowering a maximum stops nothing:
//! running workers finish and new work is bounded by the new maximum.

use crate::event_publish::{PendingEvents, commit_and_publish};
use crate::{DriverAllocationWait, Result, WorkDb};
use boss_engine_driver::opencode::openrouter_models;
use boss_protocol::{
    DRIVER_SLUG_OPENROUTER, DRIVER_SLUG_OPENROUTER_ERGO, DriverTrafficSplit, OpenRouterMaxWorkersSetting,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

const DEEPSEEK_METADATA_KEY: &str = "openrouter_max_workers";
const ERGO_METADATA_KEY: &str = "openrouter_ergo_max_workers";
const DEFAULT_DEEPSEEK_MAX_WORKERS: u32 = 1;
/// Matches Bedrock's default maximum ceiling.
pub(crate) const DEFAULT_ERGO_MAX_WORKERS: u32 = 2;
/// Matches Bedrock's upper bound.
const MAX_WORKERS_UPPER_BOUND: u32 = 8;

const LIVE_DRIVER_STATUSES: &str = "'claimed','running','waiting_human'";

fn allowed() -> std::ops::RangeInclusive<u32> {
    1..=MAX_WORKERS_UPPER_BOUND
}

fn is_ergo_model(model: Option<&str>) -> bool {
    model
        .and_then(openrouter_models::find)
        .is_some_and(|def| def.spec.id == openrouter_models::ERGO_MODEL)
}

/// Read the stored maximum for one metadata key, or `default` when absent/invalid.
fn max_workers_for_key(conn: &Connection, key: &str, default: u32) -> Result<u32> {
    let stored: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", params![key], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(stored
        .and_then(|value| value.parse().ok())
        .filter(|value| allowed().contains(value))
        .unwrap_or(default))
}

/// Live OpenRouter occupancy split by model: `(deepseek_count, ergo_count)`.
///
/// Uses the frozen launched model (`work_executions.model`) when present, then
/// the recorded allocation model (`execution_driver_decisions.model`), then an
/// explicit `tasks.model_override`. Anything unset or unrecognized counts
/// against DeepSeek (the legacy default model).
pub(crate) fn model_occupancies(conn: &Connection, execution: Option<&str>) -> Result<(u32, u32)> {
    let sql = match execution {
        Some(_) => format!(
            "SELECT COALESCE(
                 NULLIF(we.model, ''),
                 NULLIF(edd.model, ''),
                 (SELECT NULLIF(t.model_override, '') FROM tasks t WHERE t.id = we.work_item_id)
             )
               FROM work_executions we
               LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
              WHERE we.driver = ?1 AND we.status IN ({LIVE_DRIVER_STATUSES}) AND we.id != ?2"
        ),
        None => format!(
            "SELECT COALESCE(
                 NULLIF(we.model, ''),
                 NULLIF(edd.model, ''),
                 (SELECT NULLIF(t.model_override, '') FROM tasks t WHERE t.id = we.work_item_id)
             )
               FROM work_executions we
               LEFT JOIN execution_driver_decisions edd ON edd.execution_id = we.id
              WHERE we.driver = ?1 AND we.status IN ({LIVE_DRIVER_STATUSES})"
        ),
    };
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut deepseek = 0u32;
    let mut ergo = 0u32;
    let mut count_row = |model: Option<String>| {
        if is_ergo_model(model.as_deref()) {
            ergo = ergo.saturating_add(1);
        } else {
            deepseek = deepseek.saturating_add(1);
        }
    };
    match execution {
        Some(id) => {
            let rows = stmt.query_map(params![DRIVER_SLUG_OPENROUTER, id], |row| {
                row.get::<_, Option<String>>(0)
            })?;
            for row in rows {
                count_row(row?);
            }
        }
        None => {
            let rows = stmt.query_map(params![DRIVER_SLUG_OPENROUTER], |row| row.get::<_, Option<String>>(0))?;
            for row in rows {
                count_row(row?);
            }
        }
    }
    Ok((deepseek, ergo))
}

pub(crate) fn max_workers_setting(conn: &Connection) -> Result<OpenRouterMaxWorkersSetting> {
    let (deepseek, _) = model_occupancies(conn, None)?;
    Ok(OpenRouterMaxWorkersSetting {
        max_workers: max_workers_for_key(conn, DEEPSEEK_METADATA_KEY, DEFAULT_DEEPSEEK_MAX_WORKERS)?,
        upper_bound: MAX_WORKERS_UPPER_BOUND,
        occupancy: Some(deepseek),
    })
}

pub(crate) fn ergo_max_workers_setting(conn: &Connection) -> Result<OpenRouterMaxWorkersSetting> {
    let (_, ergo) = model_occupancies(conn, None)?;
    Ok(OpenRouterMaxWorkersSetting {
        max_workers: max_workers_for_key(conn, ERGO_METADATA_KEY, DEFAULT_ERGO_MAX_WORKERS)?,
        upper_bound: MAX_WORKERS_UPPER_BOUND,
        occupancy: Some(ergo),
    })
}

pub(crate) fn at_limit(conn: &Connection, execution: Option<&str>) -> Result<bool> {
    let (deepseek, _) = model_occupancies(conn, execution)?;
    Ok(deepseek >= max_workers_for_key(conn, DEEPSEEK_METADATA_KEY, DEFAULT_DEEPSEEK_MAX_WORKERS)?)
}

pub(crate) fn ergo_at_limit(conn: &Connection, execution: Option<&str>) -> Result<bool> {
    let (_, ergo) = model_occupancies(conn, execution)?;
    Ok(ergo >= max_workers_for_key(conn, ERGO_METADATA_KEY, DEFAULT_ERGO_MAX_WORKERS)?)
}

pub(crate) fn at_limit_for_model(conn: &Connection, model: Option<&str>, execution: Option<&str>) -> Result<bool> {
    if is_ergo_model(model) {
        ergo_at_limit(conn, execution)
    } else {
        at_limit(conn, execution)
    }
}

fn set_max_workers(db: &WorkDb, key: &str, label: &str, default: u32, max: u32) -> Result<u32> {
    anyhow::ensure!(
        allowed().contains(&max),
        "{label} maximum workers must be between 1 and {MAX_WORKERS_UPPER_BOUND}, got {max}"
    );
    let mut conn = db.connect()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let previous = max_workers_for_key(&tx, key, default)?;
    tx.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, max.to_string()],
    )?;
    let mut pending = PendingEvents::new();
    crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
    commit_and_publish(tx, pending, db.event_bus())?;
    Ok(previous)
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn openrouter_max_workers(&self) -> Result<OpenRouterMaxWorkersSetting> {
        let conn = self.connect()?;
        max_workers_setting(&conn)
    }

    pub fn openrouter_ergo_max_workers(&self) -> Result<OpenRouterMaxWorkersSetting> {
        let conn = self.connect()?;
        ergo_max_workers_setting(&conn)
    }

    /// Store a new maximum for DeepSeek workers and return the previous one.
    /// Waiting work is re-evaluated so that a raise takes effect immediately.
    pub fn set_openrouter_max_workers(&self, max: u32) -> Result<u32> {
        set_max_workers(
            self,
            DEEPSEEK_METADATA_KEY,
            "OpenRouter DeepSeek",
            DEFAULT_DEEPSEEK_MAX_WORKERS,
            max,
        )
    }

    /// Store a new maximum for Ergo workers and return the previous one.
    /// Waiting work is re-evaluated so that a raise takes effect immediately.
    pub fn set_openrouter_ergo_max_workers(&self, max: u32) -> Result<u32> {
        set_max_workers(
            self,
            ERGO_METADATA_KEY,
            "OpenRouter Ergo",
            DEFAULT_ERGO_MAX_WORKERS,
            max,
        )
    }
}

impl DriverAllocationWait {
    pub fn openrouter_concurrency(split: Option<DriverTrafficSplit>, now: i64) -> Self {
        Self::builder()
            .drivers(vec![DRIVER_SLUG_OPENROUTER.to_owned()])
            .until_epoch_s(now.saturating_add(crate::kiro_concurrency::CONCURRENCY_RECHECK_SECS))
            .maybe_split(split)
            .openrouter_concurrency(true)
            .build()
    }

    pub fn openrouter_ergo_concurrency(split: Option<DriverTrafficSplit>, now: i64) -> Self {
        Self::builder()
            .drivers(vec![DRIVER_SLUG_OPENROUTER_ERGO.to_owned()])
            .until_epoch_s(now.saturating_add(crate::kiro_concurrency::CONCURRENCY_RECHECK_SECS))
            .maybe_split(split)
            .openrouter_concurrency(true)
            .build()
    }
}
