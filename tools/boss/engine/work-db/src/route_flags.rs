//! The router flags, as storage sees them.
//!
//! Storage holds no flag store, so the engine app pushes one snapshot of every
//! router flag here: at startup and after each flag change. Flags are matched
//! by name, so a new router flag needs no new plumbing.
//!
//! A `route_driver_<driver>` switch is different from the other router flags:
//! until the owner sets it, its value is derived from the current traffic split
//! rather than persisted. The app records only the explicitly set switches in
//! a companion key, so a later split edit stays visible through restart and
//! through the calibration period.

use std::collections::{BTreeMap, BTreeSet};

use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK,
    DRIVER_SLUG_KIRO, DriverTrafficSplit,
};

use super::*;

/// `metadata` key holding the snapshot, as a JSON object of name to state.
pub(crate) const ROUTER_FLAGS_METADATA_KEY: &str = "router_flags";
/// `metadata` key holding the names of route-driver flags whose snapshot value
/// is an explicit owner setting. The key is written even when empty.
pub(crate) const ROUTER_FLAGS_EXPLICIT_METADATA_KEY: &str = "router_flags_explicit";

/// Prefix of the per-driver routing switches.
pub const ROUTE_DRIVER_FLAG_PREFIX: &str = "route_driver_";

/// Drivers with a `route_driver_<driver>` switch. OpenRouter is absent: its
/// automatic traffic remains governed by `openrouter_traffic_allocation`.
pub const ROUTE_DRIVER_SWITCH_DRIVERS: [&str; 7] = [
    DRIVER_SLUG_CLAUDE,
    DRIVER_SLUG_CODEX,
    DRIVER_SLUG_GROK,
    DRIVER_SLUG_AGY,
    DRIVER_SLUG_AGY_3P,
    DRIVER_SLUG_KIRO,
    DRIVER_SLUG_BEDROCK,
];

/// Whether `name` is a router flag: `router`, `router_*` or `route_*`.
pub fn is_router_flag(name: &str) -> bool {
    name == "router" || name.starts_with("router_") || name.starts_with("route_")
}

/// Whether `name` is one of the seven per-driver routing switches.
pub fn is_route_driver_flag(name: &str) -> bool {
    route_driver_flag_driver(name).is_some()
}

/// The routing-switch flag for `driver`, or `None` when the driver has no
/// switch. `agy-3p` maps to the underscore spelling used by flag names.
pub fn route_driver_flag_name(driver: &str) -> Option<&'static str> {
    match driver {
        DRIVER_SLUG_CLAUDE => Some("route_driver_claude"),
        DRIVER_SLUG_CODEX => Some("route_driver_codex"),
        DRIVER_SLUG_GROK => Some("route_driver_grok"),
        DRIVER_SLUG_AGY => Some("route_driver_agy"),
        DRIVER_SLUG_AGY_3P => Some("route_driver_agy_3p"),
        DRIVER_SLUG_KIRO => Some("route_driver_kiro"),
        DRIVER_SLUG_BEDROCK => Some("route_driver_bedrock"),
        _ => None,
    }
}

/// The driver controlled by routing-switch `name`, or `None`.
pub fn route_driver_flag_driver(name: &str) -> Option<&'static str> {
    let suffix = name.strip_prefix(ROUTE_DRIVER_FLAG_PREFIX)?;
    ROUTE_DRIVER_SWITCH_DRIVERS
        .into_iter()
        .find(|driver| driver.replace('-', "_") == suffix)
}

/// Pure derivation of every routing switch from the stored split.
///
/// An explicit setting for a flag wins over the split. Otherwise a positive
/// share is on and a zero share is off. Bedrock additionally honours
/// `bedrock_traffic_allocation`, so a positive share with allocation disabled
/// stays off. Nothing here persists: callers use it for the router-flags
/// snapshot and for the adapter's read-time view, so later split edits remain
/// visible until first enable commits the unset switches.
pub fn propose_route_driver_switches(
    split: &DriverTrafficSplit,
    bedrock_traffic_allocation: bool,
    mut explicit: impl FnMut(&str) -> Option<bool>,
) -> BTreeMap<String, bool> {
    ROUTE_DRIVER_SWITCH_DRIVERS
        .into_iter()
        .map(|driver| {
            let flag = route_driver_flag_name(driver).expect("switch driver has a flag");
            let mut proposed = split.share_for(driver).unwrap_or(0) > 0;
            if driver == DRIVER_SLUG_BEDROCK {
                proposed &= bedrock_traffic_allocation;
            }
            let enabled = explicit(flag).unwrap_or(proposed);
            (flag.to_owned(), enabled)
        })
        .collect()
}

/// Alias for [`propose_route_driver_switches`] emphasizing that the result is
/// derived, not read from a store.
pub fn derive_route_driver_switches(
    split: &DriverTrafficSplit,
    bedrock_traffic_allocation: bool,
    explicit: impl FnMut(&str) -> Option<bool>,
) -> BTreeMap<String, bool> {
    propose_route_driver_switches(split, bedrock_traffic_allocation, explicit)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Replace the stored snapshot with the router flags among `flags`.
    /// Other names are ignored, so a caller can pass every flag it has.
    ///
    /// Every route-driver flag in `flags` is recorded as an explicit owner
    /// setting. The engine app instead uses
    /// [`Self::set_router_flags_with_explicit`] so unset switches stay derived.
    pub fn set_router_flags<'a>(&self, flags: impl IntoIterator<Item = (&'a str, bool)>) -> Result<()> {
        self.set_router_flags_inner(flags, None)
    }

    /// Replace the stored snapshot, naming only the route-driver flags whose
    /// values are explicit owner settings. Unnamed switches are derived from
    /// the current split on read and are not owner-persisted.
    pub fn set_router_flags_with_explicit<'a>(
        &self,
        flags: impl IntoIterator<Item = (&'a str, bool)>,
        explicit: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        self.set_router_flags_inner(flags, Some(explicit.into_iter().collect()))
    }

    fn set_router_flags_inner<'a>(
        &self,
        flags: impl IntoIterator<Item = (&'a str, bool)>,
        explicit: Option<BTreeSet<&'a str>>,
    ) -> Result<()> {
        let snapshot: BTreeMap<&str, bool> = flags.into_iter().filter(|(name, _)| is_router_flag(name)).collect();
        let explicit: BTreeSet<&str> = explicit
            .unwrap_or_else(|| snapshot.keys().copied().collect())
            .into_iter()
            .filter(|name| is_route_driver_flag(name))
            .collect();
        self.set_metadata(ROUTER_FLAGS_METADATA_KEY, &serde_json::to_string(&snapshot)?)?;
        self.set_metadata(ROUTER_FLAGS_EXPLICIT_METADATA_KEY, &serde_json::to_string(&explicit)?)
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

/// The explicit route-driver settings in the snapshot. Older snapshots have
/// no companion key, so every route-driver value in them is treated as
/// explicit. A written empty companion means every switch is derived.
fn explicit_route_driver_flags_conn(conn: &Connection) -> Result<BTreeMap<String, bool>> {
    let snapshot = router_flags_conn(conn)?;
    let explicit_names: Option<BTreeSet<String>> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [ROUTER_FLAGS_EXPLICIT_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?
        .map(|raw: String| serde_json::from_str(&raw).context("stored explicit router flags"))
        .transpose()?;
    Ok(match explicit_names {
        Some(names) => snapshot.into_iter().filter(|(name, _)| names.contains(name)).collect(),
        None => snapshot
            .into_iter()
            .filter(|(name, _)| is_route_driver_flag(name))
            .collect(),
    })
}

/// Effective switches from storage: explicit owner settings where present,
/// otherwise derived from the stored split and Bedrock's allocation flag.
pub(crate) fn load_route_driver_switches_conn(conn: &Connection) -> Result<BTreeMap<String, bool>> {
    let split = super::driver_allocation::load_driver_traffic_split_conn(conn)?;
    let bedrock_allocation = super::driver_allocation::bedrock_traffic_allocation_enabled(conn)?;
    let explicit = explicit_route_driver_flags_conn(conn)?;
    Ok(propose_route_driver_switches(&split, bedrock_allocation, |flag| {
        explicit.get(flag).copied()
    }))
}

#[cfg(test)]
#[path = "route_flags_tests.rs"]
mod tests;
