//! Retention for the coordinator history: delete turns past the cutoff and
//! remember the cutoff, so a replayed transcript cannot bring them back.

use std::collections::BTreeSet;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::WorkDb;

const PURGED_BEFORE_KEY: &str = "coordinator_history_purged_before";
/// How an archived item names a stored image.
const MEDIA_PREFIX: &str = "coordinator-chat-media/";

/// What one retention pass removed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CoordinatorHistoryPurge {
    pub turns: usize,
    /// Image file names no remaining item refers to.
    pub orphaned_media: Vec<String>,
}

/// Turns that ended before this were deleted by retention; `0` when none were.
pub(super) fn purged_before(conn: &Connection) -> Result<i64> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [PURGED_BEFORE_KEY], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(value.and_then(|value| value.parse().ok()).unwrap_or(0))
}

/// The image file names an item's JSON refers to. A name is a digest and an
/// extension, so anything that could leave the media directory is ignored.
fn media_names(item_json: &str) -> impl Iterator<Item = String> + '_ {
    item_json.split(MEDIA_PREFIX).skip(1).filter_map(|rest| {
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '.')
            .collect();
        (!name.is_empty() && !name.starts_with('.')).then_some(name)
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn coordinator_history_purged_before(&self) -> Result<i64> {
        let conn = self.connect()?;
        purged_before(&conn)
    }

    /// Delete every turn that ended before `before_ms`, with its items, search
    /// rows and thread tags. Sessions and threads are kept.
    pub fn purge_coordinator_history(&self, before_ms: i64) -> Result<CoordinatorHistoryPurge> {
        const EXPIRED: &str = "SELECT turn_uid FROM coordinator_history_turns WHERE MAX(started_at,ended_at) < ?1";
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let candidates: BTreeSet<String> = tx
            .prepare(&format!(
                "SELECT item_json FROM coordinator_history_items WHERE turn_uid IN ({EXPIRED})"
            ))?
            .query_map([before_ms], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .flat_map(|json| media_names(json))
            .collect();
        for table in ["coordinator_history_fts", "coordinator_turn_exchanges"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE turn_uid IN ({EXPIRED})"),
                [before_ms],
            )?;
        }
        let turns = tx.execute(
            "DELETE FROM coordinator_history_turns WHERE MAX(started_at,ended_at) < ?1",
            [before_ms],
        )?;
        let watermark = purged_before(&tx)?.max(before_ms);
        tx.execute(
            "INSERT INTO metadata (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![PURGED_BEFORE_KEY, watermark.to_string()],
        )?;
        let orphaned_media = if candidates.is_empty() {
            Vec::new()
        } else {
            let mut referenced = BTreeSet::new();
            let mut statement =
                tx.prepare("SELECT item_json FROM coordinator_history_items WHERE instr(item_json,?1) > 0")?;
            for json in statement.query_map([MEDIA_PREFIX], |r| r.get::<_, String>(0))? {
                referenced.extend(media_names(&json?));
            }
            candidates.difference(&referenced).cloned().collect()
        };
        tx.commit()?;
        Ok(CoordinatorHistoryPurge { turns, orphaned_media })
    }
}
