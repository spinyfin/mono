//! Where each conversation's chat starts showing from after it is cleared.
//!
//! Clearing deletes nothing: it stores a point, and history reads for the chat
//! filter on it.

use anyhow::Result;
use boss_protocol::{CoordinatorChatClearPoint, CoordinatorChatView};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, types::Value as SqlValue};

use crate::WorkDb;

pub(crate) const MIGRATION_ID: &str = "20261228_1740_coordinator_chat_clear_points";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_chat_clear_points (
            instance_id TEXT PRIMARY KEY,
            point_json  TEXT,
            revision    INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

/// Restrict a `coordinator_history_items i` query to what `clear` shows. The
/// SQL form of [`CoordinatorChatClearPoint::shows`].
pub(crate) fn push_clear_filter(sql: &mut String, bound: &mut Vec<SqlValue>, clear: &CoordinatorChatClearPoint) {
    let as_sql_ms = |ms: u64| SqlValue::Integer(i64::try_from(ms).unwrap_or(i64::MAX));
    sql.push_str(&format!(" AND (i.created_at > ?{}", bound.len() + 1));
    bound.push(as_sql_ms(clear.cleared_before_ms));
    for kept in &clear.kept {
        let ts = bound.len() + 1;
        let id = ts + 1;
        sql.push_str(&format!(
            " OR (i.created_at = ?{ts} AND i.item_uid = i.session_id || ':' || ?{id})"
        ));
        bound.push(as_sql_ms(kept.ts_ms));
        bound.push(SqlValue::Text(kept.item_id.clone()));
    }
    sql.push(')');
}

fn read_view(conn: &Connection, instance_id: &str) -> Result<CoordinatorChatView> {
    let row: Option<(Option<String>, i64)> = conn
        .query_row(
            "SELECT point_json, revision FROM coordinator_chat_clear_points WHERE instance_id = ?1",
            [instance_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((point_json, revision)) = row else {
        return Ok(CoordinatorChatView::default());
    };
    Ok(CoordinatorChatView {
        revision: u64::try_from(revision).unwrap_or(0),
        point: point_json.as_deref().map(serde_json::from_str).transpose()?,
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// What the chat of conversation `instance_id` currently shows.
    pub fn coordinator_chat_view(&self, instance_id: &str) -> Result<CoordinatorChatView> {
        let conn = self.connect()?;
        read_view(&conn, instance_id)
    }

    /// Clear the chat up to `point`, or restore the whole history with `None`.
    /// Restoring a chat that is not cleared changes nothing.
    pub fn set_coordinator_chat_clear_point(
        &self,
        instance_id: &str,
        point: Option<&CoordinatorChatClearPoint>,
    ) -> Result<CoordinatorChatView> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if point.is_some() || read_view(&tx, instance_id)?.cleared() {
            let point_json = point.map(serde_json::to_string).transpose()?;
            tx.execute(
                "INSERT INTO coordinator_chat_clear_points (instance_id, point_json, revision)
                 VALUES (?1, ?2, 1)
                 ON CONFLICT(instance_id) DO UPDATE SET point_json = ?2, revision = revision + 1",
                params![instance_id, point_json],
            )?;
        }
        let view = read_view(&tx, instance_id)?;
        tx.commit()?;
        Ok(view)
    }
}

#[cfg(test)]
#[path = "coordinator_chat_clear_tests.rs"]
mod tests;
