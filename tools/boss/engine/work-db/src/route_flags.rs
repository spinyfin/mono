//! The router flags, as storage sees them.
//!
//! Storage holds no flag store, so the engine app pushes one snapshot of every
//! router flag here: at startup and after each flag change. Flags are matched
//! by name, so a new router flag needs no new plumbing.
//!
//! A `route_driver_<driver>` switch is different from the other router flags:
//! until the owner sets it, its value is derived from the current traffic split
//! rather than persisted. The snapshot names only the explicitly set switches,
//! so a later split edit stays visible through restart and through the
//! calibration period.

use std::collections::BTreeMap;

use boss_feature_flags::{
    ROUTE_DRIVER_AGY_3P_FLAG, ROUTE_DRIVER_AGY_FLAG, ROUTE_DRIVER_BEDROCK_FLAG, ROUTE_DRIVER_CLAUDE_FLAG,
    ROUTE_DRIVER_CODEX_FLAG, ROUTE_DRIVER_GROK_FLAG, ROUTE_DRIVER_KIRO_FLAG,
};
use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK,
    DRIVER_SLUG_KIRO, DriverTrafficSplit,
};

use super::*;

/// `metadata` key holding the snapshot, as a JSON object of name to state.
pub(crate) const ROUTER_FLAGS_METADATA_KEY: &str = "router_flags";

/// Each routed driver and its `route_driver_<driver>` switch. OpenRouter is
/// absent: its automatic traffic remains governed by
/// `openrouter_traffic_allocation`.
const ROUTE_DRIVER_SWITCHES: &[(&str, &str)] = &[
    (DRIVER_SLUG_CLAUDE, ROUTE_DRIVER_CLAUDE_FLAG),
    (DRIVER_SLUG_CODEX, ROUTE_DRIVER_CODEX_FLAG),
    (DRIVER_SLUG_GROK, ROUTE_DRIVER_GROK_FLAG),
    (DRIVER_SLUG_AGY, ROUTE_DRIVER_AGY_FLAG),
    (DRIVER_SLUG_AGY_3P, ROUTE_DRIVER_AGY_3P_FLAG),
    (DRIVER_SLUG_KIRO, ROUTE_DRIVER_KIRO_FLAG),
    (DRIVER_SLUG_BEDROCK, ROUTE_DRIVER_BEDROCK_FLAG),
];

/// Whether `name` is a router flag: `router`, `router_*` or `route_*`.
pub fn is_router_flag(name: &str) -> bool {
    name == "router" || name.starts_with("router_") || name.starts_with("route_")
}

/// Whether `name` is one of the per-driver routing switches.
pub fn is_route_driver_flag(name: &str) -> bool {
    ROUTE_DRIVER_SWITCHES.iter().any(|(_, flag)| *flag == name)
}

/// The routing-switch flag for `driver`, or `None` when the driver has no
/// switch.
pub fn route_driver_flag_name(driver: &str) -> Option<&'static str> {
    ROUTE_DRIVER_SWITCHES
        .iter()
        .find(|(slug, _)| *slug == driver)
        .map(|(_, flag)| *flag)
}

/// Every effective routing switch, given the stored split.
///
/// An explicit setting for a flag wins over the split. Otherwise a positive
/// share is on and a zero share is off. `bedrock_traffic_allocation` then gates
/// Bedrock over either source: off disables it even when explicitly on.
fn effective_route_driver_switches(
    split: &DriverTrafficSplit,
    bedrock_traffic_allocation: bool,
    explicit: &BTreeMap<String, bool>,
) -> BTreeMap<String, bool> {
    ROUTE_DRIVER_SWITCHES
        .iter()
        .map(|&(driver, flag)| {
            let mut enabled = explicit
                .get(flag)
                .copied()
                .unwrap_or_else(|| split.share_for(driver).unwrap_or(0) > 0);
            if driver == DRIVER_SLUG_BEDROCK {
                enabled &= bedrock_traffic_allocation;
            }
            (flag.to_owned(), enabled)
        })
        .collect()
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Replace the stored snapshot with the router flags among `flags`.
    /// Other names are ignored, so a caller can pass every flag it has.
    ///
    /// Every route-driver flag in `flags` is an explicit owner setting; leave
    /// an unset switch out so it stays derived from the split.
    pub fn set_router_flags<'a>(&self, flags: impl IntoIterator<Item = (&'a str, bool)>) -> Result<()> {
        let snapshot: BTreeMap<&str, bool> = flags.into_iter().filter(|(name, _)| is_router_flag(name)).collect();
        self.set_metadata(ROUTER_FLAGS_METADATA_KEY, &serde_json::to_string(&snapshot)?)
    }

    /// The current effective routing switches: explicit owner settings where
    /// present, otherwise derived from the stored split.
    pub fn route_driver_switches(&self) -> Result<BTreeMap<String, bool>> {
        let conn = self.connect()?;
        load_route_driver_switches_conn(&conn)
    }
}

/// Every stored router flag in the snapshot. A missing snapshot is empty.
pub(crate) fn router_flags_conn(conn: &Connection) -> Result<BTreeMap<String, bool>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [ROUTER_FLAGS_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(BTreeMap::new());
    };
    serde_json::from_str(&stored).context("stored router flags snapshot")
}

/// The stored state of router flag `name`; `None` when the snapshot does not
/// name it, so the caller applies the flag's own default.
pub(crate) fn router_flag_conn(conn: &Connection, name: &str) -> Result<Option<bool>> {
    Ok(router_flags_conn(conn)?.get(name).copied())
}

/// Effective switches from storage, including Bedrock's allocation gate.
pub(crate) fn load_route_driver_switches_conn(conn: &Connection) -> Result<BTreeMap<String, bool>> {
    let split = super::driver_allocation::load_driver_traffic_split_conn(conn)?;
    let bedrock_allocation = super::driver_allocation::bedrock_traffic_allocation_enabled(conn)?;
    let explicit = router_flags_conn(conn)?;
    Ok(effective_route_driver_switches(&split, bedrock_allocation, &explicit))
}

#[cfg(test)]
#[path = "route_flags_tests.rs"]
mod tests;
