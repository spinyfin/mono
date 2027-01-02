//! Admission cap for OpenRouter workers: a stored maximum the owner sets.
//!
//! Unlike Bedrock's limit this does not adapt. It bounds pinned and
//! automatically allocated runs alike, and lowering it stops nothing: running
//! workers finish, unpinned work over the maximum overflows onto remaining
//! eligible drivers, and pinned work (or unpinned work with no eligible
//! alternative) waits until occupancy is under the new maximum.

use crate::event_publish::{PendingEvents, commit_and_publish};
use crate::{DriverAllocationWait, Result, WorkDb};
use boss_protocol::{DRIVER_SLUG_OPENROUTER, DriverTrafficSplit, OpenRouterMaxWorkersSetting};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

const METADATA_KEY: &str = "openrouter_max_workers";
const DEFAULT_MAX_WORKERS: u32 = 1;
/// Matches Bedrock's ceiling. It is not measured for OpenRouter.
const MAX_WORKERS_UPPER_BOUND: u32 = 8;

fn allowed() -> std::ops::RangeInclusive<u32> {
    1..=MAX_WORKERS_UPPER_BOUND
}

/// The stored maximum, or the default when nothing valid is stored.
fn max_workers(conn: &Connection) -> Result<u32> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .and_then(|value| value.parse().ok())
        .filter(|value| allowed().contains(value))
        .unwrap_or(DEFAULT_MAX_WORKERS))
}

pub(crate) fn max_workers_setting(conn: &Connection) -> Result<OpenRouterMaxWorkersSetting> {
    Ok(OpenRouterMaxWorkersSetting {
        max_workers: max_workers(conn)?,
        upper_bound: MAX_WORKERS_UPPER_BOUND,
    })
}

pub(crate) fn at_limit(conn: &Connection, execution: Option<&str>) -> Result<bool> {
    Ok(crate::kiro_concurrency::driver_occupancy(conn, DRIVER_SLUG_OPENROUTER, execution)? >= max_workers(conn)?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn openrouter_max_workers(&self) -> Result<OpenRouterMaxWorkersSetting> {
        let conn = self.connect()?;
        max_workers_setting(&conn)
    }

    /// Store a new maximum and return the previous one. Waiting work is
    /// re-evaluated so that a raise takes effect without another trigger.
    pub fn set_openrouter_max_workers(&self, max: u32) -> Result<u32> {
        anyhow::ensure!(
            allowed().contains(&max),
            "OpenRouter maximum workers must be between 1 and {MAX_WORKERS_UPPER_BOUND}, got {max}"
        );
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = max_workers(&tx)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![METADATA_KEY, max.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_exhaustion::refresh_quota_waiters(&tx, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(previous)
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
}
