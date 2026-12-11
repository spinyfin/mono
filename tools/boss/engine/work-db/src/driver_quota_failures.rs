//! Latest failed quota observations are diagnostics, never routing holds.
use super::*;
use boss_protocol::{DriverQuotaEntry, DriverQuotaOutcome};
use std::collections::BTreeMap;

const KEY: &str = "driver_quota_probe_failures";

pub(super) fn load(conn: &Connection) -> Result<BTreeMap<String, DriverQuotaEntry>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [KEY], |r| r.get(0))
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .unwrap_or_else(|| Ok(BTreeMap::new()))
}

pub(super) fn store(conn: &Connection, failures: &BTreeMap<String, DriverQuotaEntry>) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![KEY, serde_json::to_string(failures)?],
    )?;
    Ok(())
}

pub(super) fn annotate(conn: &Connection, exclusions: &mut [String]) -> Result<()> {
    for (driver, entry) in load(conn)? {
        let DriverQuotaOutcome::Unavailable { kind, reason } = entry.outcome else {
            continue;
        };
        for exclusion in exclusions
            .iter_mut()
            .filter(|s| s.starts_with(&format!("{driver} excluded:")))
        {
            exclusion.push_str(&format!("; quota probe failed ({}): {}", kind.as_str(), reason.trim()));
        }
    }
    Ok(())
}
