//! The router flags, as storage sees them.
//!
//! Storage holds no flag store, so the engine app pushes one snapshot of every
//! router flag here: at startup and after each flag change. Flags are matched
//! by name, so a new router flag needs no new plumbing.

use std::collections::BTreeMap;

use super::*;

/// `metadata` key holding the snapshot, as a JSON object of name to state.
pub(crate) const ROUTER_FLAGS_METADATA_KEY: &str = "router_flags";

/// Whether `name` is a router flag: `router`, `router_*` or `route_*`.
pub fn is_router_flag(name: &str) -> bool {
    name == "router" || name.starts_with("router_") || name.starts_with("route_")
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Replace the stored snapshot with the router flags among `flags`.
    /// Other names are ignored, so a caller can pass every flag it has.
    pub fn set_router_flags<'a>(&self, flags: impl IntoIterator<Item = (&'a str, bool)>) -> Result<()> {
        let snapshot: BTreeMap<&str, bool> = flags.into_iter().filter(|(name, _)| is_router_flag(name)).collect();
        self.set_metadata(ROUTER_FLAGS_METADATA_KEY, &serde_json::to_string(&snapshot)?)
    }
}

/// The stored state of router flag `name`; `None` when the snapshot does not
/// name it, so the caller applies the flag's own default.
pub(crate) fn router_flag_conn(conn: &Connection, name: &str) -> Result<Option<bool>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [ROUTER_FLAGS_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let snapshot: BTreeMap<String, bool> = serde_json::from_str(&stored).context("stored router flags snapshot")?;
    Ok(snapshot.get(name).copied())
}
