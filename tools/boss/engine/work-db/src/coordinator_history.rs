//! Durable cross-session coordinator chat history.
//!
//! The tables live in `schema_coordinator_history`; this module owns the
//! writes and the cursor-paginated reads used by
//! `CoordinatorChatOperation::FetchHistory`. Raw ACP wire frames stay in
//! `GenerationStore`; rows here hold reduced, already-redacted chat items.

use super::*;

/// Default number of historical items in one page.
pub const DEFAULT_COORDINATOR_HISTORY_PAGE_LIMIT: u32 = 50;
/// Hard upper bound on one page.
pub const MAX_COORDINATOR_HISTORY_PAGE_LIMIT: u32 = 200;

/// One `coordinator_history_sessions` row.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHistorySessionRecord {
    pub session_id: String,
    pub source_kind: String,
    pub generation_id: Option<String>,
    pub driver: String,
    pub spawn_token: Option<String>,
    pub start_reason: Option<String>,
    pub handoff_write_id: Option<String>,
    pub source_key: String,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
}

/// One `coordinator_history_turns` row.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHistoryTurnRecord {
    pub turn_uid: String,
    pub session_id: String,
    pub turn_seq: i64,
    pub primary_product_id: Option<String>,
    pub product_source: String,
    #[builder(default)]
    pub compaction_before: bool,
    #[builder(default = "[]".to_owned())]
    pub latent_work_items_json: String,
    #[builder(default = "[]".to_owned())]
    pub referenced_entities_json: String,
    #[builder(default)]
    pub owner_excerpt: String,
    #[builder(default)]
    pub reply_excerpt: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
}

/// One archived item row plus the text written to the FTS index.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHistoryItemRecord {
    pub item_uid: String,
    pub session_id: String,
    pub turn_uid: String,
    pub item_id: String,
    pub item_seq: i64,
    pub created_at_ms: i64,
    pub item_kind: String,
    pub item_json: String,
    #[builder(default)]
    pub searchable_text: String,
}

/// One page row: the archived item plus its turn's compaction flag.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHistoryPageItem {
    pub item_uid: String,
    pub session_id: String,
    pub turn_uid: String,
    pub item_id: String,
    pub item_seq: i64,
    pub created_at_ms: i64,
    pub item_kind: String,
    pub item_json: String,
    pub compaction_before: bool,
}

/// One cursor-paginated page of history, before protocol mapping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoordinatorHistoryPageRecord {
    pub items: Vec<CoordinatorHistoryPageItem>,
    pub sessions: Vec<CoordinatorHistorySessionRecord>,
    pub next_cursor: Option<String>,
}

/// Keyset pagination request. `before_cursor` is the opaque value returned by
/// the previous page.
#[derive(Debug, Clone, Default)]
pub struct CoordinatorHistoryPageQuery {
    pub before_cursor: Option<String>,
    pub product_id: Option<String>,
    pub limit: u32,
}

/// Encode the keyset cursor for the oldest item in a page.
pub fn coordinator_history_cursor(created_at_ms: i64, item_uid: &str) -> String {
    format!("{created_at_ms}:{item_uid}")
}

fn parse_cursor(raw: &str) -> Result<(i64, String)> {
    let Some((created_at, item_uid)) = raw.split_once(':') else {
        bail!("invalid coordinator history cursor: {raw:?}");
    };
    let created_at_ms = created_at
        .parse::<i64>()
        .map_err(|_| anyhow::anyhow!("invalid coordinator history cursor timestamp: {raw:?}"))?;
    if item_uid.is_empty() {
        bail!("invalid coordinator history cursor: empty item id");
    }
    Ok((created_at_ms, item_uid.to_owned()))
}

fn page_limit(requested: u32) -> usize {
    let requested = if requested == 0 {
        DEFAULT_COORDINATOR_HISTORY_PAGE_LIMIT
    } else {
        requested.min(MAX_COORDINATOR_HISTORY_PAGE_LIMIT)
    };
    requested as usize
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Insert or refresh a history session. `source_key` is the idempotency
    /// key for imported transcripts and native generations.
    pub fn upsert_coordinator_history_session(&self, record: &CoordinatorHistorySessionRecord) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO coordinator_history_sessions (
                 session_id, source_kind, generation_id, driver, spawn_token,
                 start_reason, handoff_write_id, source_key, started_at, ended_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(session_id) DO UPDATE SET
                 source_kind = excluded.source_kind,
                 generation_id = excluded.generation_id,
                 driver = excluded.driver,
                 spawn_token = COALESCE(excluded.spawn_token, coordinator_history_sessions.spawn_token),
                 start_reason = COALESCE(excluded.start_reason, coordinator_history_sessions.start_reason),
                 handoff_write_id = COALESCE(
                     excluded.handoff_write_id,
                     coordinator_history_sessions.handoff_write_id
                 ),
                 started_at = MIN(coordinator_history_sessions.started_at, excluded.started_at),
                 ended_at = CASE
                     WHEN coordinator_history_sessions.ended_at IS NULL AND excluded.ended_at IS NULL THEN NULL
                     ELSE MAX(
                         COALESCE(coordinator_history_sessions.ended_at, 0),
                         COALESCE(excluded.ended_at, 0)
                     )
                 END",
            params![
                record.session_id,
                record.source_kind,
                record.generation_id,
                record.driver,
                record.spawn_token,
                record.start_reason,
                record.handoff_write_id,
                record.source_key,
                record.started_at_ms,
                record.ended_at_ms,
            ],
        )?;
        Ok(())
    }

    /// True when a session with this import source key is already archived.
    pub fn coordinator_history_source_exists(&self, source_key: &str) -> Result<bool> {
        let conn = self.connect()?;
        let exists: i64 = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_history_sessions WHERE source_key = ?1)",
            [source_key],
            |row| row.get(0),
        )?;
        Ok(exists != 0)
    }

    /// Insert or refresh one turn span.
    pub fn upsert_coordinator_history_turn(&self, record: &CoordinatorHistoryTurnRecord) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO coordinator_history_turns (
                 turn_uid, session_id, turn_seq, primary_product_id, product_source,
                 compaction_before, latent_work_items_json, referenced_entities_json,
                 owner_excerpt, reply_excerpt, started_at, ended_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(turn_uid) DO UPDATE SET
                 primary_product_id = excluded.primary_product_id,
                 product_source = excluded.product_source,
                 compaction_before = excluded.compaction_before,
                 latent_work_items_json = excluded.latent_work_items_json,
                 referenced_entities_json = excluded.referenced_entities_json,
                 owner_excerpt = excluded.owner_excerpt,
                 reply_excerpt = excluded.reply_excerpt,
                 started_at = excluded.started_at,
                 ended_at = excluded.ended_at",
            params![
                record.turn_uid,
                record.session_id,
                record.turn_seq,
                record.primary_product_id,
                record.product_source,
                record.compaction_before as i64,
                record.latent_work_items_json,
                record.referenced_entities_json,
                record.owner_excerpt,
                record.reply_excerpt,
                record.started_at_ms,
                record.ended_at_ms,
            ],
        )?;
        Ok(())
    }

    /// Replace the product memberships for one turn. Empty is valid for an
    /// unscoped turn.
    pub fn replace_coordinator_history_turn_products(&self, turn_uid: &str, product_ids: &[String]) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM coordinator_history_turn_products WHERE turn_uid = ?1",
            [turn_uid],
        )?;
        for product_id in product_ids {
            tx.execute(
                "INSERT OR IGNORE INTO coordinator_history_turn_products (turn_uid, product_id)
                 VALUES (?1, ?2)",
                params![turn_uid, product_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Insert or refresh one archived item and its FTS row. Re-archiving an
    /// item never moves it to a different turn.
    pub fn upsert_coordinator_history_item(&self, record: &CoordinatorHistoryItemRecord) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO coordinator_history_items (
                 item_uid, session_id, turn_uid, item_id, item_seq, created_at,
                 item_kind, item_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(item_uid) DO UPDATE SET
                 item_id = excluded.item_id,
                 item_seq = excluded.item_seq,
                 created_at = excluded.created_at,
                 item_kind = excluded.item_kind,
                 item_json = excluded.item_json",
            params![
                record.item_uid,
                record.session_id,
                record.turn_uid,
                record.item_id,
                record.item_seq,
                record.created_at_ms,
                record.item_kind,
                record.item_json,
            ],
        )?;
        tx.execute(
            "DELETE FROM coordinator_history_fts WHERE item_uid = ?1",
            [record.item_uid.as_str()],
        )?;
        tx.execute(
            "INSERT INTO coordinator_history_fts (item_uid, turn_uid, searchable_text)
             VALUES (?1, ?2, ?3)",
            params![record.item_uid, record.turn_uid, record.searchable_text],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Fetch one keyset-paginated page, newest first in SQL and returned
    /// oldest-first for direct timeline append. Product filtering keeps only
    /// turns with a matching `coordinator_history_turn_products` row.
    pub fn coordinator_history_page(
        &self,
        query: &CoordinatorHistoryPageQuery,
    ) -> Result<CoordinatorHistoryPageRecord> {
        let conn = self.connect()?;
        let limit = page_limit(query.limit);
        let cursor = query.before_cursor.as_deref().map(parse_cursor).transpose()?;
        let (created_before, uid_before) = match &cursor {
            Some((created_at, item_uid)) => (Some(*created_at), Some(item_uid.clone())),
            None => (None, None),
        };
        let fetch_limit = limit as i64 + 1;
        let rows = if let Some(product_id) = query.product_id.as_deref() {
            let sql = "SELECT i.item_uid, i.session_id, i.turn_uid, i.item_id, i.item_seq,
                             i.created_at, i.item_kind, i.item_json,
                             CASE WHEN t.compaction_before = 1
                                       AND i.item_seq = (
                                           SELECT MIN(i2.item_seq)
                                           FROM coordinator_history_items i2
                                           WHERE i2.turn_uid = i.turn_uid
                                       )
                                  THEN 1 ELSE 0 END
                      FROM coordinator_history_items i
                      JOIN coordinator_history_turns t ON t.turn_uid = i.turn_uid
                      JOIN coordinator_history_turn_products tp
                        ON tp.turn_uid = i.turn_uid AND tp.product_id = ?1
                      WHERE (?2 IS NULL OR i.created_at < ?2 OR (i.created_at = ?2 AND i.item_uid < ?3))
                      ORDER BY i.created_at DESC, i.item_uid DESC
                      LIMIT ?4";
            let mut rows = Vec::new();
            let mut stmt = conn.prepare(sql)?;
            let mapped = stmt.query_map(
                params![product_id, created_before, uid_before, fetch_limit],
                map_page_item,
            )?;
            for row in mapped {
                rows.push(row?);
            }
            rows
        } else {
            let sql = "SELECT i.item_uid, i.session_id, i.turn_uid, i.item_id, i.item_seq,
                             i.created_at, i.item_kind, i.item_json,
                             CASE WHEN t.compaction_before = 1
                                       AND i.item_seq = (
                                           SELECT MIN(i2.item_seq)
                                           FROM coordinator_history_items i2
                                           WHERE i2.turn_uid = i.turn_uid
                                       )
                                  THEN 1 ELSE 0 END
                      FROM coordinator_history_items i
                      JOIN coordinator_history_turns t ON t.turn_uid = i.turn_uid
                      WHERE (?1 IS NULL OR i.created_at < ?1 OR (i.created_at = ?1 AND i.item_uid < ?2))
                      ORDER BY i.created_at DESC, i.item_uid DESC
                      LIMIT ?3";
            let mut rows = Vec::new();
            let mut stmt = conn.prepare(sql)?;
            let mapped = stmt.query_map(params![created_before, uid_before, fetch_limit], map_page_item)?;
            for row in mapped {
                rows.push(row?);
            }
            rows
        };
        let mut rows = rows;
        let has_more = rows.len() > limit;
        if has_more {
            rows.truncate(limit);
        }
        let next_cursor = if has_more {
            rows.last()
                .map(|row| coordinator_history_cursor(row.created_at_ms, &row.item_uid))
        } else {
            None
        };
        let mut session_ids: Vec<String> = Vec::new();
        for row in rows.iter().rev() {
            if !session_ids.iter().any(|id| id == &row.session_id) {
                session_ids.push(row.session_id.clone());
            }
        }
        let sessions = self.coordinator_history_sessions_by_ids(&conn, &session_ids)?;
        rows.reverse();
        Ok(CoordinatorHistoryPageRecord {
            items: rows,
            sessions,
            next_cursor,
        })
    }

    fn coordinator_history_sessions_by_ids(
        &self,
        conn: &Connection,
        session_ids: &[String],
    ) -> Result<Vec<CoordinatorHistorySessionRecord>> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", session_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT session_id, source_kind, generation_id, driver, spawn_token,
                    start_reason, handoff_write_id, source_key, started_at, ended_at
             FROM coordinator_history_sessions
             WHERE session_id IN ({placeholders})
             ORDER BY started_at ASC, session_id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mapped = stmt.query_map(rusqlite::params_from_iter(session_ids.iter()), |row| {
            Ok(CoordinatorHistorySessionRecord {
                session_id: row.get(0)?,
                source_kind: row.get(1)?,
                generation_id: row.get(2)?,
                driver: row.get(3)?,
                spawn_token: row.get(4)?,
                start_reason: row.get(5)?,
                handoff_write_id: row.get(6)?,
                source_key: row.get(7)?,
                started_at_ms: row.get(8)?,
                ended_at_ms: row.get(9)?,
            })
        })?;
        let mut sessions = Vec::new();
        for row in mapped {
            sessions.push(row?);
        }
        Ok(sessions)
    }
}

fn map_page_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<CoordinatorHistoryPageItem> {
    Ok(CoordinatorHistoryPageItem {
        item_uid: row.get(0)?,
        session_id: row.get(1)?,
        turn_uid: row.get(2)?,
        item_id: row.get(3)?,
        item_seq: row.get(4)?,
        created_at_ms: row.get(5)?,
        item_kind: row.get(6)?,
        item_json: row.get(7)?,
        compaction_before: row.get::<_, i64>(8)? != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    fn seed_session(db: &WorkDb, session_id: &str, started_at_ms: i64) {
        db.upsert_coordinator_history_session(
            &CoordinatorHistorySessionRecord::builder()
                .session_id(session_id)
                .source_kind("chat_generation")
                .driver("claude")
                .source_key(format!("gen:{session_id}"))
                .started_at_ms(started_at_ms)
                .maybe_generation_id(Some(session_id.trim_start_matches("gen:").to_owned()))
                .build(),
        )
        .unwrap();
    }

    fn seed_turn(db: &WorkDb, session_id: &str, turn_seq: i64, started_at_ms: i64, product: Option<&str>) {
        let turn_uid = format!("{session_id}:turn:{turn_seq}");
        db.upsert_coordinator_history_turn(
            &CoordinatorHistoryTurnRecord::builder()
                .turn_uid(turn_uid.clone())
                .session_id(session_id)
                .turn_seq(turn_seq)
                .product_source(if product.is_some() {
                    "selected_product"
                } else {
                    "unscoped"
                })
                .maybe_primary_product_id(product.map(str::to_owned))
                .started_at_ms(started_at_ms)
                .ended_at_ms(started_at_ms + 10)
                .build(),
        )
        .unwrap();
        if let Some(product_id) = product {
            db.replace_coordinator_history_turn_products(&turn_uid, &[product_id.to_owned()])
                .unwrap();
        }
    }

    fn seed_item(
        db: &WorkDb,
        session_id: &str,
        turn_seq: i64,
        item_id: &str,
        item_seq: i64,
        created_at_ms: i64,
        text: &str,
    ) {
        let turn_uid = format!("{session_id}:turn:{turn_seq}");
        let item_uid = format!("{session_id}:{item_id}");
        db.upsert_coordinator_history_item(
            &CoordinatorHistoryItemRecord::builder()
                .item_uid(item_uid)
                .session_id(session_id)
                .turn_uid(turn_uid)
                .item_id(item_id)
                .item_seq(item_seq)
                .created_at_ms(created_at_ms)
                .item_kind("message")
                .item_json(format!(r#"{{"id":"{item_id}","seq":{item_seq},"text":"{text}"}}"#))
                .searchable_text(text)
                .build(),
        )
        .unwrap();
    }

    #[test]
    fn pagination_is_keyset_stable_across_sessions_and_product_filters() {
        let (_dir, db) = test_support::open_db();
        seed_session(&db, "gen:g1", 1_000);
        seed_session(&db, "claude:abc", 2_000);
        seed_turn(&db, "gen:g1", 0, 1_000, Some("prod-a"));
        seed_turn(&db, "claude:abc", 0, 2_000, Some("prod-b"));
        seed_turn(&db, "claude:abc", 1, 3_000, Some("prod-a"));
        seed_item(&db, "gen:g1", 0, "msg-1", 1, 1_000, "old");
        seed_item(&db, "gen:g1", 0, "msg-2", 2, 1_010, "older page");
        seed_item(&db, "claude:abc", 0, "msg-3", 1, 2_000, "other product");
        seed_item(&db, "claude:abc", 1, "msg-4", 2, 3_000, "new");
        seed_item(&db, "claude:abc", 1, "msg-5", 3, 3_000, "newer same ms");

        let first = db
            .coordinator_history_page(&CoordinatorHistoryPageQuery {
                before_cursor: None,
                product_id: None,
                limit: 2,
            })
            .unwrap();
        assert_eq!(
            first.items.iter().map(|item| item.item_id.as_str()).collect::<Vec<_>>(),
            vec!["msg-4", "msg-5"]
        );
        assert_eq!(first.sessions.len(), 1);
        assert_eq!(first.sessions[0].session_id, "claude:abc");
        let cursor = first.next_cursor.clone().expect("more history");

        let second = db
            .coordinator_history_page(&CoordinatorHistoryPageQuery {
                before_cursor: Some(cursor),
                product_id: None,
                limit: 2,
            })
            .unwrap();
        assert_eq!(
            second
                .items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["msg-2", "msg-3"]
        );
        assert!(second.next_cursor.is_some());

        let third = db
            .coordinator_history_page(&CoordinatorHistoryPageQuery {
                before_cursor: second.next_cursor,
                product_id: None,
                limit: 2,
            })
            .unwrap();
        assert_eq!(
            third.items.iter().map(|item| item.item_id.as_str()).collect::<Vec<_>>(),
            vec!["msg-1"]
        );
        assert!(third.next_cursor.is_none());

        let product_a = db
            .coordinator_history_page(&CoordinatorHistoryPageQuery {
                before_cursor: None,
                product_id: Some("prod-a".to_owned()),
                limit: 50,
            })
            .unwrap();
        assert_eq!(
            product_a
                .items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["msg-1", "msg-2", "msg-4", "msg-5"]
        );
        assert_eq!(
            product_a
                .sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["gen:g1", "claude:abc"]
        );
    }

    #[test]
    fn session_upsert_preserves_null_end_until_it_is_known() {
        let (_dir, db) = test_support::open_db();
        seed_session(&db, "gen:g1", 1_000);
        let read_ended = |db: &WorkDb| -> Option<i64> {
            db.connect()
                .unwrap()
                .query_row(
                    "SELECT ended_at FROM coordinator_history_sessions WHERE session_id = 'gen:g1'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(read_ended(&db), None);
        db.upsert_coordinator_history_session(
            &CoordinatorHistorySessionRecord::builder()
                .session_id("gen:g1")
                .source_kind("chat_generation")
                .driver("claude")
                .source_key("gen:g1")
                .started_at_ms(1_000)
                .ended_at_ms(2_000)
                .build(),
        )
        .unwrap();
        assert_eq!(read_ended(&db), Some(2_000));
    }

    #[test]
    fn rearchiving_an_item_updates_it_without_moving_turns() {
        let (_dir, db) = test_support::open_db();
        seed_session(&db, "gen:g1", 1_000);
        seed_turn(&db, "gen:g1", 0, 1_000, None);
        seed_turn(&db, "gen:g1", 1, 2_000, None);
        seed_item(&db, "gen:g1", 0, "msg-1", 1, 1_000, "running");
        // Same item id arriving again with a later payload must stay in turn 0.
        seed_item(&db, "gen:g1", 0, "msg-1", 1, 1_000, "done");
        let page = db
            .coordinator_history_page(&CoordinatorHistoryPageQuery {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].turn_uid, "gen:g1:turn:0");
        let conn = db.connect().unwrap();
        let text: String = conn
            .query_row(
                "SELECT searchable_text FROM coordinator_history_fts WHERE item_uid = 'gen:g1:msg-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(text, "done");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM coordinator_history_fts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "FTS row must be replaced, not duplicated");
    }
}
