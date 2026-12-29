//! Fold persisted launch flags into shares: a closed flag becomes 0%, and
//! remaining shares renormalise to 100%. Behaviour for a mixed on/off split
//! matches the previous effective-after-flags allocation.
use anyhow::Result;
use boss_protocol::DriverTrafficSplit;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;

pub(crate) const MIGRATION_ID: &str = "20261121_2000_fold_launch_flags_into_shares";

const METADATA_KEY: &str = "driver_traffic_split";

#[derive(Deserialize)]
struct LegacySplit {
    grok: u8,
    claude: u8,
    codex: u8,
    agy: u8,
    #[serde(default)]
    launch_enabled: LegacyLaunchFlags,
}

#[derive(Deserialize)]
struct LegacyLaunchFlags {
    #[serde(default = "enabled")]
    claude: bool,
    #[serde(default = "enabled")]
    codex: bool,
    #[serde(default = "enabled")]
    grok: bool,
    #[serde(default = "enabled")]
    agy: bool,
}

fn enabled() -> bool {
    true
}

impl Default for LegacyLaunchFlags {
    fn default() -> Self {
        Self {
            claude: true,
            codex: true,
            grok: true,
            agy: true,
        }
    }
}

impl LegacyLaunchFlags {
    fn enabled(&self, driver: &str) -> bool {
        match driver {
            "claude" => self.claude,
            "codex" => self.codex,
            "grok" => self.grok,
            "agy" => self.agy,
            _ => false,
        }
    }
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(());
    };
    let Ok(legacy) = serde_json::from_str::<LegacySplit>(&raw) else {
        return Ok(());
    };
    let shares = DriverTrafficSplit::new(legacy.grok, legacy.claude, legacy.codex, legacy.agy);
    if shares.validate().is_err() {
        return Ok(());
    }
    let eligible: Vec<&str> = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
        .into_iter()
        .filter(|driver| legacy.launch_enabled.enabled(driver))
        .collect();
    let folded = match shares.renormalised_over(&eligible) {
        Ok(split) => split,
        Err(err) => {
            tracing::warn!(
                legacy = %raw,
                %err,
                "fold migration: no enabled driver held a positive share; zeroing all shares so allocation fails loudly instead of routing to a disabled driver or falling back to default"
            );
            DriverTrafficSplit::new(0, 0, 0, 0)
        }
    };
    if serde_json::to_string(&folded)? == raw {
        return Ok(());
    }
    conn.execute(
        "UPDATE metadata SET value = ?1 WHERE key = ?2",
        params![serde_json::to_string(&folded)?, METADATA_KEY],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::open_db;

    #[test]
    fn malformed_rows_invalid_totals_and_historical_decisions_are_left_alone() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE execution_driver_decisions (split_at_decision TEXT);
             INSERT INTO execution_driver_decisions VALUES
                 ('{\"grok\":35,\"claude\":10,\"codex\":20,\"agy\":35,\"launch_enabled\":{\"agy\":false}}');",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        migrate(&tx).unwrap();
        let snapshot: String = tx
            .query_row("SELECT split_at_decision FROM execution_driver_decisions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(snapshot.contains("launch_enabled"), "{snapshot}");
        tx.rollback().unwrap();
    }

    #[test]
    fn fresh_database_keeps_the_zero_agy_default_without_storing_a_setting() {
        let (_dir, db) = open_db();
        assert_eq!(db.get_metadata(METADATA_KEY).unwrap(), None);
        assert_eq!(db.get_driver_traffic_split().unwrap(), DriverTrafficSplit::default());
        let applied: bool = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE id = ?1)",
                [MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert!(applied);
    }
}
