//! Fixed admission cap for the hand-pinned OpenRouter trial.

use crate::{DriverAllocationWait, Result};
use boss_protocol::{DRIVER_SLUG_OPENROUTER, DriverTrafficSplit};
use rusqlite::Connection;

pub(crate) fn at_limit(conn: &Connection, execution: Option<&str>) -> Result<bool> {
    Ok(crate::kiro_concurrency::driver_occupancy(conn, DRIVER_SLUG_OPENROUTER, execution)? >= 1)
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
