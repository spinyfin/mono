//! Storage for each work item's [`CreationTrigger`].
//!
//! One row per work item id. There is deliberately no foreign key to `tasks`,
//! so project rows can be recorded too. Both reading and writing follow the
//! `work_item_provenance` kill switch.

use std::collections::HashMap;

use boss_protocol::CreationTrigger;
use rusqlite::{Connection, params};

use crate::Result;
use crate::schema_init::table_exists;
use crate::work_provenance::{is_enabled, to_rusqlite_error};

pub(crate) const MIGRATION_ID: &str = "20261217_1200_work_item_creation_triggers";

const TABLE: &str = "work_item_creation_triggers";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_item_creation_triggers (
             work_item_id TEXT PRIMARY KEY,
             kind         TEXT NOT NULL,
             trigger_json TEXT NOT NULL,
             recorded_at  TEXT NOT NULL
         );",
    )?;
    Ok(())
}

/// Record `trigger` inside the transaction that inserts the work item.
pub(crate) fn record_in_tx(
    conn: &Connection,
    work_item_id: &str,
    trigger: Option<&CreationTrigger>,
    recorded_at: &str,
) -> rusqlite::Result<()> {
    let Some(trigger) = trigger else {
        return Ok(());
    };
    if !table_exists(conn, TABLE).map_err(to_rusqlite_error)? || !is_enabled(conn).map_err(to_rusqlite_error)? {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO work_item_creation_triggers (work_item_id, kind, trigger_json, recorded_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            work_item_id,
            trigger.kind(),
            serde_json::to_string(trigger).map_err(|err| rusqlite::Error::ToSqlConversionFailure(err.into()))?,
            recorded_at
        ],
    )?;
    Ok(())
}

/// Recorded triggers for the ids in `ids_json` (a JSON array), in one query.
/// A row this build cannot parse is skipped, so the item reads as untriggered.
pub(crate) fn load(conn: &Connection, ids_json: &str) -> Result<HashMap<String, CreationTrigger>> {
    // Read-only and open-existing connections skip migrations, so the table
    // may be absent. Board reads are held to a fixed statement count, so this
    // is detected from the preparation error rather than probed for.
    // The one-row outer loop is empty until a trigger exists, so a board with
    // none never walks its id list; otherwise each id is a primary-key probe.
    let mut out = HashMap::new();
    let prepared = conn.prepare_cached(
        "SELECT t.work_item_id, t.trigger_json
         FROM (SELECT 1 FROM work_item_creation_triggers LIMIT 1) AS recorded
         CROSS JOIN json_each(?1) AS ids
         CROSS JOIN work_item_creation_triggers AS t ON t.work_item_id = ids.value",
    );
    let mut stmt = match prepared {
        Ok(stmt) => stmt,
        Err(err) if err.to_string().contains(&format!("no such table: {TABLE}")) => return Ok(out),
        Err(err) => return Err(err.into()),
    };
    for row in stmt.query_map([ids_json], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, json) = row?;
        match serde_json::from_str(&json) {
            Ok(trigger) => {
                out.insert(id, trigger);
            }
            Err(err) => tracing::warn!(?err, work_item_id = %id, "ignoring unreadable creation trigger"),
        }
    }
    Ok(out)
}
