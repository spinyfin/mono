//! Persisted two-driver pre-merge reviewer pair.
//!
//! Dispatch reads this pair when minting a new pre-merge batch. Batches that
//! are already collecting keep the members written at dispatch. Missing
//! metadata yields claude+codex without writing it; present but invalid JSON
//! or an ineligible pair fails closed.

use anyhow::{Result, bail};
use boss_protocol::ReviewDrivers;
use rusqlite::{Connection, OptionalExtension, params};

use crate::WorkDb;

/// Drivers that may occupy a newly dispatched pre-merge leaf slot. Grok
/// remains a historical leaf role for persisted batches but is not eligible
/// for a new pair. Sorted for the RPC `eligible` list.
const ELIGIBLE_REVIEW_DRIVERS: [&str; 3] = ["agy", "claude", "codex"];

const METADATA_KEY_REVIEW_DRIVERS: &str = "review_drivers";

pub fn eligible_review_drivers() -> Vec<String> {
    ELIGIBLE_REVIEW_DRIVERS.iter().map(|slug| (*slug).to_owned()).collect()
}

fn validate_review_drivers(pair: &ReviewDrivers) -> Result<()> {
    let [first, second] = &pair.drivers;
    if first == second {
        bail!("review_drivers: pair must be two distinct drivers, got {first:?} twice");
    }
    let registry = boss_engine_driver::DriverRegistry::default();
    for slug in [first.as_str(), second.as_str()] {
        if !ELIGIBLE_REVIEW_DRIVERS.contains(&slug) {
            bail!(
                "review_drivers: {slug:?} is not an eligible review driver; choose two of {}",
                ELIGIBLE_REVIEW_DRIVERS.join(", ")
            );
        }
        let Some(driver) = registry.get(slug) else {
            bail!("review_drivers: {slug:?} is not a registered driver");
        };
        if !driver.launch_implemented() {
            bail!("review_drivers: {slug:?} cannot launch review work");
        }
    }
    Ok(())
}

pub(crate) fn load_review_drivers_conn(conn: &Connection) -> Result<ReviewDrivers> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![METADATA_KEY_REVIEW_DRIVERS],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(ReviewDrivers::default());
    };
    let pair: ReviewDrivers = serde_json::from_str(&raw)
        .map_err(|err| anyhow::anyhow!("review_drivers: persisted pair is unparseable: {err}"))?;
    validate_review_drivers(&pair)
        .map_err(|err| anyhow::anyhow!("review_drivers: persisted pair is invalid: {err}"))?;
    Ok(pair)
}

fn store_review_drivers_conn(conn: &Connection, pair: ReviewDrivers) -> Result<ReviewDrivers> {
    validate_review_drivers(&pair)?;
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![METADATA_KEY_REVIEW_DRIVERS, serde_json::to_string(&pair)?],
    )?;
    Ok(pair)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Current pre-merge reviewer pair. Missing metadata yields the default
    /// claude+codex pair without writing it. Present but invalid data fails
    /// closed so dispatch never silently substitutes a pair other than the
    /// stored one.
    pub fn get_review_drivers(&self) -> Result<ReviewDrivers> {
        let conn = self.connect()?;
        load_review_drivers_conn(&conn)
    }

    /// Persist `pair` after validating it is exactly two distinct eligible
    /// review drivers. Newly dispatched batches use the stored pair; batches
    /// already collecting keep the members written at dispatch.
    pub fn set_review_drivers(&self, pair: ReviewDrivers) -> Result<ReviewDrivers> {
        let conn = self.connect()?;
        store_review_drivers_conn(&conn, pair)
    }
}
