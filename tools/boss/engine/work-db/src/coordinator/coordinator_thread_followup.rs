//! Durable inputs for the detached coordinator-thread follow-up classifier.
//!
//! Plain reads over perpetual history plus one compare-and-set title write.
//! They hold no policy: the engine decides which turns to classify and what to
//! do with the answer.
use super::*;
use anyhow::Context;
use boss_protocol::{CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageRole};

/// A redacted owner/coordinator exchange from `coordinator_history_turns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorTurnExcerpt {
    pub turn_uid: String,
    pub owner_excerpt: String,
    pub reply_excerpt: String,
    /// Unix epoch milliseconds.
    pub started_at: i64,
    /// Root work items this turn filed without starting a thread for them.
    pub latent_work_item_ids: Vec<String>,
}

const TURN_COLUMNS: &str = "t.turn_uid, t.owner_excerpt, t.reply_excerpt, t.started_at, t.latent_work_items_json";

fn map_turn(row: &rusqlite::Row<'_>) -> rusqlite::Result<CoordinatorTurnExcerpt> {
    let latent: String = row.get(4)?;
    Ok(CoordinatorTurnExcerpt {
        turn_uid: row.get(0)?,
        owner_excerpt: row.get(1)?,
        reply_excerpt: row.get(2)?,
        started_at: row.get(3)?,
        latent_work_item_ids: serde_json::from_str(&latent).unwrap_or_default(),
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Recent turns in a product that no thread has claimed, newest first.
    ///
    /// Only turns that started in `[since_ms, before_ms]` and carry an owner
    /// excerpt qualify, and `exclude_turn_uid` (the turn being classified) is
    /// skipped. A turn counts as threaded once any non-notice item of it is
    /// tagged, so a notice tagged to a thread does not hide the turn that
    /// produced it.
    pub fn coordinator_unthreaded_turns(
        &self,
        product_id: &str,
        exclude_turn_uid: &str,
        since_ms: i64,
        before_ms: i64,
        limit: u32,
    ) -> Result<Vec<CoordinatorTurnExcerpt>> {
        let conn = self.connect()?;
        conn.prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM coordinator_history_turns t
             WHERE t.turn_uid != ?2 AND t.started_at >= ?3 AND t.started_at <= ?4 AND t.owner_excerpt != ''
             AND (t.primary_product_id = ?1 OR EXISTS(
                SELECT 1 FROM coordinator_history_turn_products p WHERE p.turn_uid = t.turn_uid AND p.product_id = ?1))
             AND NOT EXISTS(
                SELECT 1 FROM coordinator_thread_items i WHERE i.turn_uid = t.turn_uid AND i.tag_source != 'engine_notice')
             ORDER BY t.started_at DESC, t.turn_uid DESC LIMIT ?5"
        ))?
        .query_map(
            params![product_id, exclude_turn_uid, since_ms, before_ms, limit.clamp(1, 50)],
            map_turn,
        )?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
    }

    /// One stored turn, for naming a thread from the conversation that opened
    /// it. `None` when the turn is not archived.
    pub fn coordinator_turn_excerpt(&self, turn_uid: &str) -> Result<Option<CoordinatorTurnExcerpt>> {
        self.connect()?
            .prepare(&format!(
                "SELECT {TURN_COLUMNS} FROM coordinator_history_turns t WHERE t.turn_uid = ?1"
            ))?
            .query_row([turn_uid], map_turn)
            .optional()
            .map_err(Into::into)
    }

    /// The owner's full stored message text for a turn, with line breaks
    /// intact. `owner_excerpt` is whitespace-collapsed and capped for history
    /// display, so naming must read the operator message items instead.
    pub fn coordinator_turn_owner_text(&self, turn_uid: &str) -> Result<String> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT item_json FROM coordinator_history_items
             WHERE turn_uid = ?1 ORDER BY item_seq ASC, item_uid ASC",
        )?;
        let rows = stmt.query_map([turn_uid], |row| row.get::<_, String>(0))?;
        let mut messages = Vec::new();
        for row in rows {
            let json = row?;
            let item: CoordinatorChatItem = serde_json::from_str(&json)
                .with_context(|| format!("decoding coordinator_history_items.item_json for turn {turn_uid}"))?;
            if let CoordinatorChatItemKind::Message(message) = item.kind
                && message.role == CoordinatorChatMessageRole::Operator
            {
                messages.push(message.text);
            }
        }
        Ok(messages.join("\n"))
    }

    /// Exchanges already tagged to a thread, ignoring notices. Newest first
    /// when `newest_first`, oldest first otherwise.
    pub fn coordinator_thread_turn_excerpts(
        &self,
        thread_id: &str,
        newest_first: bool,
        limit: u32,
    ) -> Result<Vec<CoordinatorTurnExcerpt>> {
        let conn = self.connect()?;
        conn.prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM coordinator_history_turns t
             WHERE t.turn_uid IN (SELECT turn_uid FROM coordinator_thread_items
                WHERE thread_id = ?1 AND turn_uid IS NOT NULL AND tag_source != 'engine_notice')
             ORDER BY (CASE WHEN ?2 THEN -t.started_at ELSE t.started_at END), t.turn_uid LIMIT ?3"
        ))?
        .query_map(params![thread_id, newest_first, limit.clamp(1, 50)], map_turn)?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
    }

    /// Replace a generic `seed` title exactly once. Returns the updated thread,
    /// or `None` when the thread no longer carries a seed title (already
    /// refined, named from work, renamed by hand, or deleted), so a settled
    /// title is never overwritten.
    pub fn refine_coordinator_thread_seed_title(
        &self,
        id: &str,
        title: &str,
        now_ms: i64,
    ) -> Result<Option<CoordinatorThreadSummary>> {
        self.settle_coordinator_thread_seed_title(id, title, "utility_refined", now_ms)
    }

    /// Settle a generic `seed` title exactly once, either with the model's
    /// noun phrase (`utility_refined`) or with the fallback work-item/agent
    /// name (`work_item`). Returns `None` when the thread no longer carries a
    /// seed title, so a settled title is never overwritten.
    pub fn settle_coordinator_thread_seed_title(
        &self,
        id: &str,
        title: &str,
        title_source: &str,
        now_ms: i64,
    ) -> Result<Option<CoordinatorThreadSummary>> {
        anyhow::ensure!(!title.trim().is_empty(), "settled thread title is required");
        anyhow::ensure!(
            matches!(title_source, "utility_refined" | "work_item"),
            "seed title must settle as utility_refined or work_item"
        );
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = canonical_id(&tx, id)?;
        let changed = tx.execute(
            "UPDATE coordinator_threads SET title=?2, title_source=?3, updated_at=MAX(updated_at,?4)
             WHERE id=?1 AND title_source='seed'",
            params![id, title, title_source, now_ms],
        )?;
        let settled = if changed > 0 { read_thread(&tx, &id)? } else { None };
        tx.commit()?;
        Ok(settled)
    }
}
