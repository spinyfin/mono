//! Following new activity rows, to tell clients what to refresh.

use rusqlite::{Connection, params};

use crate::ACTIVITY_BASIS;
use crate::event::enabled;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityTarget {
    pub product_id: String,
    pub work_item_id: String,
}

/// The newest ledger id, to start following from.
pub fn latest_row_id(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COALESCE(MAX(id), 0) FROM task_status_audit", [], |row| {
        row.get(0)
    })
}

/// The work items with activity rows newer than `after`, and the id to pass
/// next time. Empty while the kill switch is off.
pub fn targets_after(conn: &Connection, after: i64) -> rusqlite::Result<(i64, Vec<ActivityTarget>)> {
    let latest = latest_row_id(conn)?;
    if latest <= after {
        return Ok((after, Vec::new()));
    }
    let mut statement = conn.prepare_cached(&format!(
        "SELECT a.work_item_id, COALESCE(t.product_id, p.product_id)
         FROM task_status_audit a
         LEFT JOIN tasks t ON t.id = a.work_item_id
         LEFT JOIN projects p ON p.id = a.work_item_id
         WHERE a.id > ?1 AND a.id <= ?2 AND a.basis = '{ACTIVITY_BASIS}' AND {}
         ORDER BY a.id",
        enabled()
    ))?;
    let rows = statement.query_map(params![after, latest], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut targets = Vec::new();
    for row in rows {
        let (work_item_id, product_id) = row?;
        if let Some(product_id) = product_id {
            targets.push(ActivityTarget {
                product_id,
                work_item_id,
            });
        }
    }
    Ok((latest, targets))
}
