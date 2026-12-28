//! Perpetual coordinator chat history storage and cursor-paginated queries.
//!
//! Stores reduced, fail-closed-redacted coordinator sessions, turns,
//! per-product turn memberships, chat items, and an FTS5 full-text index in
//! `WorkDb` (`state.db`). Raw ACP wire journals (`GenerationStore`) remain a
//! bounded 14-day / 256 MiB flight recorder; these tables survive resets,
//! rotations, driver switches, and `GenerationStore` pruning indefinitely.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use boss_protocol::{
    CoordinatorChatClearPoint, CoordinatorChatHistoricalItem, CoordinatorChatHistoryPage, CoordinatorChatItem,
    CoordinatorChatSessionDivider,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, types::Value as SqlValue};

use crate::WorkDb;
use crate::coordinator::coordinator_chat_clear::push_clear_filter;

/// Default number of historical items returned per `FetchHistory` page when
/// the caller passes `limit == 0`.
pub const DEFAULT_COORDINATOR_HISTORY_LIMIT: u32 = 100;

/// Hard upper bound on historical items returned per `FetchHistory` page.
pub const MAX_COORDINATOR_HISTORY_LIMIT: u32 = 500;

pub const COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION: &str = "chat_generation";
pub const COORDINATOR_HISTORY_SOURCE_CLAUDE_TRANSCRIPT: &str = "claude_transcript";
pub const COORDINATOR_HISTORY_SOURCE_CODEX_TRANSCRIPT: &str = "codex_transcript";

pub const PRODUCT_SOURCE_EXPLICIT: &str = "explicit";
pub const PRODUCT_SOURCE_WORK_ITEM: &str = "work_item";
pub const PRODUCT_SOURCE_SELECTED_PRODUCT: &str = "selected_product";
pub const PRODUCT_SOURCE_UNSCOPED: &str = "unscoped";

/// Keyset pagination cursor for [`WorkDb::fetch_coordinator_history_page`].
///
/// Encodes `(created_at_ms, item_seq, item_uid)` so paging across sessions
/// with identical timestamps is strictly total-ordered, lossless, and free of
/// duplicates.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CoordinatorHistoryCursor {
    pub created_at_ms: i64,
    pub item_seq: i64,
    pub item_uid: String,
}

impl CoordinatorHistoryCursor {
    pub fn format(&self) -> String {
        format!("{}:{}:{}", self.created_at_ms, self.item_seq, self.item_uid)
    }

    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        let mut parts = raw.splitn(3, ':');
        let (Some(ts_str), Some(seq_str), Some(item_uid)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("expected `<created_at_ms>:<item_seq>:<item_uid>`, got {raw:?}"));
        };
        if item_uid.is_empty() {
            return Err("history cursor item_uid must not be empty".to_owned());
        }
        let created_at_ms = ts_str
            .parse::<i64>()
            .ok()
            .filter(|&v| v >= 0)
            .ok_or_else(|| format!("invalid created_at_ms in history cursor {raw:?}"))?;
        let item_seq = seq_str
            .parse::<i64>()
            .ok()
            .filter(|&v| v >= 0)
            .ok_or_else(|| format!("invalid item_seq in history cursor {raw:?}"))?;
        Ok(Self {
            created_at_ms,
            item_seq,
            item_uid: item_uid.to_owned(),
        })
    }
}

/// Session-level provenance persisted in `coordinator_history_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHistorySessionInput {
    pub session_id: String,
    #[builder(default = crate::MAIN_COORDINATOR_INSTANCE_ID.to_owned())]
    pub instance_id: String,
    pub driver: String,
    pub source_key: String,
    pub source_kind: String,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub generation_id: Option<String>,
    pub provider_session_id: Option<String>,
    pub handoff_write_id: Option<String>,
    pub spawn_token: Option<String>,
    pub start_reason: Option<String>,
}

/// One redacted item persisted in `coordinator_history_items` and `coordinator_history_fts`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHistoryItemInput {
    pub item_uid: String,
    pub item_id: String,
    pub created_at_ms: i64,
    pub item_json: String,
    pub item_kind: String,
    pub item_seq: i64,
    #[builder(default)]
    pub searchable_text: String,
}

/// One redacted turn span persisted in `coordinator_history_turns` and
/// `coordinator_history_turn_products`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHistoryTurnInput {
    pub turn_uid: String,
    #[builder(default)]
    pub compaction_before: bool,
    pub ended_at_ms: i64,
    #[builder(default)]
    pub items: Vec<CoordinatorHistoryItemInput>,
    #[builder(default)]
    pub latent_work_items: Vec<String>,
    #[builder(default)]
    pub owner_excerpt: String,
    #[builder(default)]
    pub product_ids: Vec<String>,
    pub product_source: String,
    #[builder(default)]
    pub referenced_entities: Vec<String>,
    #[builder(default)]
    pub reply_excerpt: String,
    pub started_at_ms: i64,
    pub turn_seq: i64,
    pub primary_product_id: Option<String>,
}

/// Summary of an idempotent session persistence write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorHistoryPersistStats {
    pub session_id: String,
    pub session_inserted: bool,
    pub turns_upserted: usize,
    pub items_written: usize,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ExistingTurnRow {
    primary_product_id: Option<String>,
    product_source: String,
    compaction_before: i64,
    latent_work_items_json: String,
    referenced_entities_json: String,
    owner_excerpt: String,
    reply_excerpt: String,
    started_at: i64,
    ended_at: i64,
}

fn product_source_rank(source: &str) -> u8 {
    match source {
        PRODUCT_SOURCE_EXPLICIT => 3,
        PRODUCT_SOURCE_WORK_ITEM => 2,
        PRODUCT_SOURCE_SELECTED_PRODUCT => 1,
        _ => 0,
    }
}

fn merge_json_string_array(existing_json: &str, incoming: &[String]) -> String {
    let mut merged: BTreeSet<String> = serde_json::from_str::<Vec<String>>(existing_json)
        .unwrap_or_default()
        .into_iter()
        .collect();
    for value in incoming {
        if !value.is_empty() {
            merged.insert(value.clone());
        }
    }
    serde_json::to_string(&merged.into_iter().collect::<Vec<_>>()).unwrap_or_else(|_| "[]".to_owned())
}

fn rewrite_session_prefix(uid: &str, old_session_id: &str, canonical_session_id: &str) -> String {
    if old_session_id == canonical_session_id {
        return uid.to_owned();
    }
    if let Some(rest) = uid.strip_prefix(&format!("{old_session_id}:")) {
        format!("{canonical_session_id}:{rest}")
    } else {
        uid.to_owned()
    }
}

fn load_valid_product_ids(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT id FROM products")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut ids = HashSet::new();
    for row in rows {
        ids.insert(row?);
    }
    Ok(ids)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Provider identities remain available even after generation retention removes journals.
    pub fn coordinator_history_provider_session_ids(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare("SELECT provider_session_id FROM coordinator_history_sessions WHERE source_kind = 'chat_generation' AND provider_session_id IS NOT NULL")?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Returns true if a session with `source_key` has already been recorded.
    pub fn coordinator_history_session_exists_by_source_key(&self, source_key: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_history_sessions WHERE source_key = ?1)",
            [source_key],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// Atomically and idempotently persists a coordinator session, its turns,
    /// per-product turn memberships, redacted items, and FTS5 entries.
    ///
    /// Re-persisting the same `source_key` reuses its canonical `session_id`,
    /// merges metadata/entities without overwriting higher-priority product
    /// attribution, and skips items whose serialized JSON is unchanged so
    /// repeated live updates and startup imports stay idempotent and cheap.
    pub fn persist_coordinator_history_session(
        &self,
        session: &CoordinatorHistorySessionInput,
        turns: &[CoordinatorHistoryTurnInput],
    ) -> Result<CoordinatorHistoryPersistStats> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let existing_session_id: Option<String> = tx
            .query_row(
                "SELECT session_id FROM coordinator_history_sessions WHERE source_key = ?1",
                [session.source_key.as_str()],
                |row| row.get(0),
            )
            .optional()?;

        let (canonical_session_id, session_inserted) = if let Some(existing_id) = existing_session_id {
            tx.execute(
                "UPDATE coordinator_history_sessions
                    SET generation_id = COALESCE(generation_id, ?2),
                        provider_session_id = COALESCE(?8, provider_session_id),
                        spawn_token = COALESCE(spawn_token, ?3),
                        start_reason = COALESCE(start_reason, ?4),
                        handoff_write_id = COALESCE(handoff_write_id, ?5),
                        instance_id = COALESCE(NULLIF(instance_id, ''), ?9),
                        started_at = CASE WHEN ?6 < started_at AND ?6 > 0 THEN ?6 ELSE started_at END,
                        ended_at = CASE
                            WHEN ?7 IS NULL THEN ended_at
                            WHEN ended_at IS NULL THEN ?7
                            WHEN ?7 > ended_at THEN ?7
                            ELSE ended_at
                        END
                  WHERE session_id = ?1",
                params![
                    existing_id,
                    session.generation_id.as_deref(),
                    session.spawn_token.as_deref(),
                    session.start_reason.as_deref(),
                    session.handoff_write_id.as_deref(),
                    session.started_at_ms,
                    session.ended_at_ms,
                    session.provider_session_id.as_deref(),
                    session.instance_id.as_str(),
                ],
            )?;
            (existing_id, false)
        } else {
            tx.execute(
                "INSERT INTO coordinator_history_sessions (
                     session_id, source_kind, generation_id, driver,
                     spawn_token, start_reason, handoff_write_id,
                     source_key, started_at, ended_at, provider_session_id,
                     instance_id
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    session.session_id.as_str(),
                    session.source_kind.as_str(),
                    session.generation_id.as_deref(),
                    session.driver.as_str(),
                    session.spawn_token.as_deref(),
                    session.start_reason.as_deref(),
                    session.handoff_write_id.as_deref(),
                    session.source_key.as_str(),
                    session.started_at_ms,
                    session.ended_at_ms,
                    session.provider_session_id.as_deref(),
                    session.instance_id.as_str(),
                ],
            )?;
            (session.session_id.clone(), true)
        };

        let valid_products = if turns
            .iter()
            .any(|t| t.primary_product_id.is_some() || !t.product_ids.is_empty())
        {
            load_valid_product_ids(&tx)?
        } else {
            HashSet::new()
        };

        let mut turns_upserted = 0usize;
        let mut items_written = 0usize;
        let purged_before = super::coordinator_history_retention::purged_before(&tx)?;

        for turn in turns {
            // Retention deleted it; a replayed transcript must not restore it.
            if turn.started_at_ms.max(turn.ended_at_ms) < purged_before {
                continue;
            }
            let turn_uid = rewrite_session_prefix(&turn.turn_uid, &session.session_id, &canonical_session_id);

            let mut valid_turn_products: BTreeSet<String> = turn
                .product_ids
                .iter()
                .filter(|pid| valid_products.contains(*pid))
                .cloned()
                .collect();
            let mut primary_product_id = turn
                .primary_product_id
                .as_ref()
                .filter(|pid| valid_products.contains(*pid))
                .cloned();
            if let Some(ref pid) = primary_product_id {
                valid_turn_products.insert(pid.clone());
            } else if let Some(first) = valid_turn_products.iter().next().cloned() {
                primary_product_id = Some(first);
            }
            let product_source = if primary_product_id.is_some() {
                turn.product_source.as_str()
            } else {
                PRODUCT_SOURCE_UNSCOPED
            };

            let existing_turn: Option<ExistingTurnRow> = tx
                .query_row(
                    "SELECT primary_product_id, product_source, compaction_before,
                            latent_work_items_json, referenced_entities_json,
                            owner_excerpt, reply_excerpt, started_at, ended_at
                       FROM coordinator_history_turns
                      WHERE turn_uid = ?1",
                    [turn_uid.as_str()],
                    |row| {
                        Ok(ExistingTurnRow {
                            primary_product_id: row.get(0)?,
                            product_source: row.get(1)?,
                            compaction_before: row.get(2)?,
                            latent_work_items_json: row.get(3)?,
                            referenced_entities_json: row.get(4)?,
                            owner_excerpt: row.get(5)?,
                            reply_excerpt: row.get(6)?,
                            started_at: row.get(7)?,
                            ended_at: row.get(8)?,
                        })
                    },
                )
                .optional()?;

            if let Some(existing) = existing_turn {
                let (merged_primary, merged_source) = if product_source_rank(product_source)
                    > product_source_rank(&existing.product_source)
                    || (existing.primary_product_id.is_none() && primary_product_id.is_some())
                {
                    (primary_product_id.as_deref(), product_source)
                } else {
                    (existing.primary_product_id.as_deref(), existing.product_source.as_str())
                };
                let merged_compaction = if existing.compaction_before != 0 || turn.compaction_before {
                    1i64
                } else {
                    0i64
                };
                let merged_latent = merge_json_string_array(&existing.latent_work_items_json, &turn.latent_work_items);
                let merged_refs =
                    merge_json_string_array(&existing.referenced_entities_json, &turn.referenced_entities);
                let merged_owner = if !turn.owner_excerpt.is_empty() {
                    turn.owner_excerpt.as_str()
                } else {
                    existing.owner_excerpt.as_str()
                };
                let merged_reply = if !turn.reply_excerpt.is_empty() {
                    turn.reply_excerpt.as_str()
                } else {
                    existing.reply_excerpt.as_str()
                };
                let merged_started = if turn.started_at_ms > 0 && turn.started_at_ms < existing.started_at {
                    turn.started_at_ms
                } else {
                    existing.started_at
                };
                let merged_ended = existing.ended_at.max(turn.ended_at_ms);

                tx.execute(
                    "UPDATE coordinator_history_turns
                        SET primary_product_id = ?2,
                            product_source = ?3,
                            compaction_before = ?4,
                            latent_work_items_json = ?5,
                            referenced_entities_json = ?6,
                            owner_excerpt = ?7,
                            reply_excerpt = ?8,
                            started_at = ?9,
                            ended_at = ?10
                      WHERE turn_uid = ?1",
                    params![
                        turn_uid.as_str(),
                        merged_primary,
                        merged_source,
                        merged_compaction,
                        merged_latent,
                        merged_refs,
                        merged_owner,
                        merged_reply,
                        merged_started,
                        merged_ended,
                    ],
                )?;
            } else {
                let latent_json = merge_json_string_array("[]", &turn.latent_work_items);
                let refs_json = merge_json_string_array("[]", &turn.referenced_entities);
                tx.execute(
                    "INSERT INTO coordinator_history_turns (
                         turn_uid, session_id, turn_seq, primary_product_id, product_source,
                         compaction_before, latent_work_items_json, referenced_entities_json,
                         owner_excerpt, reply_excerpt, started_at, ended_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        turn_uid.as_str(),
                        canonical_session_id.as_str(),
                        turn.turn_seq,
                        primary_product_id.as_deref(),
                        product_source,
                        i64::from(turn.compaction_before),
                        latent_json,
                        refs_json,
                        turn.owner_excerpt.as_str(),
                        turn.reply_excerpt.as_str(),
                        turn.started_at_ms,
                        turn.ended_at_ms,
                    ],
                )?;
            }
            turns_upserted += 1;

            for pid in &valid_turn_products {
                tx.execute(
                    "INSERT OR IGNORE INTO coordinator_history_turn_products (turn_uid, product_id)
                     VALUES (?1, ?2)",
                    params![turn_uid.as_str(), pid.as_str()],
                )?;
            }

            for item in &turn.items {
                let item_uid = rewrite_session_prefix(&item.item_uid, &session.session_id, &canonical_session_id);
                let existing_json: Option<String> = tx
                    .query_row(
                        "SELECT item_json FROM coordinator_history_items WHERE item_uid = ?1",
                        [item_uid.as_str()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if existing_json.as_deref() == Some(item.item_json.as_str()) {
                    continue;
                }
                tx.execute(
                    "INSERT INTO coordinator_history_items (
                         item_uid, session_id, turn_uid, item_id, item_seq,
                         created_at, item_kind, item_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(item_uid) DO UPDATE SET
                         turn_uid = excluded.turn_uid,
                         item_seq = excluded.item_seq,
                         created_at = excluded.created_at,
                         item_kind = excluded.item_kind,
                         item_json = excluded.item_json",
                    params![
                        item_uid.as_str(),
                        canonical_session_id.as_str(),
                        turn_uid.as_str(),
                        item.item_id.as_str(),
                        item.item_seq,
                        item.created_at_ms,
                        item.item_kind.as_str(),
                        item.item_json.as_str(),
                    ],
                )?;
                tx.execute(
                    "DELETE FROM coordinator_history_fts WHERE item_uid = ?1",
                    [item_uid.as_str()],
                )?;
                if !item.searchable_text.trim().is_empty() {
                    tx.execute(
                        "INSERT INTO coordinator_history_fts (item_uid, turn_uid, searchable_text)
                         VALUES (?1, ?2, ?3)",
                        params![item_uid.as_str(), turn_uid.as_str(), item.searchable_text.as_str()],
                    )?;
                }
                items_written += 1;
            }
        }

        tx.commit()?;
        Ok(CoordinatorHistoryPersistStats {
            session_id: canonical_session_id,
            session_inserted,
            turns_upserted,
            items_written,
        })
    }

    /// Stamp `ended_at` on a chat-generation history session when it stops or is replaced.
    pub fn mark_coordinator_history_session_ended(&self, generation_id: &str, ended_at_ms: i64) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE coordinator_history_sessions
                SET ended_at = CASE
                    WHEN ended_at IS NULL OR ?2 > ended_at THEN ?2
                    ELSE ended_at
                END
              WHERE generation_id = ?1",
            params![generation_id, ended_at_ms],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Fetch a chronological page of durable coordinator history items strictly
    /// older than `before`, optionally scoped to `product_id`.
    pub fn fetch_coordinator_history_page(
        &self,
        before: Option<&CoordinatorHistoryCursor>,
        product_id: Option<&str>,
        limit: u32,
    ) -> Result<CoordinatorChatHistoryPage> {
        self.fetch_coordinator_thread_history_page(before, product_id, None, limit)
    }

    /// Filter before pagination so sparse thread timelines span every session.
    pub fn fetch_coordinator_thread_history_page(
        &self,
        before: Option<&CoordinatorHistoryCursor>,
        product_id: Option<&str>,
        thread_id: Option<&str>,
        limit: u32,
    ) -> Result<CoordinatorChatHistoryPage> {
        self.fetch_coordinator_instance_history_page(before, product_id, thread_id, None, limit)
    }

    /// Fetch a chronological page of durable coordinator history items,
    /// optionally scoped to `product_id`, `thread_id`, and/or a set of
    /// `instance_id`s. `None` is unrestricted; `Some(&[])` matches nothing.
    pub fn fetch_coordinator_instance_history_page(
        &self,
        before: Option<&CoordinatorHistoryCursor>,
        product_id: Option<&str>,
        thread_id: Option<&str>,
        instance_ids: Option<&[String]>,
        limit: u32,
    ) -> Result<CoordinatorChatHistoryPage> {
        self.fetch_coordinator_history_page_since(before, product_id, thread_id, instance_ids, None, limit)
    }

    /// The same page without the rows `clear` hides. Filtering happens before
    /// pagination, so paging back ends at the clear point.
    pub fn fetch_coordinator_history_page_since(
        &self,
        before: Option<&CoordinatorHistoryCursor>,
        product_id: Option<&str>,
        thread_id: Option<&str>,
        instance_ids: Option<&[String]>,
        clear: Option<&CoordinatorChatClearPoint>,
        limit: u32,
    ) -> Result<CoordinatorChatHistoryPage> {
        let effective_limit = if limit == 0 {
            DEFAULT_COORDINATOR_HISTORY_LIMIT
        } else {
            limit.clamp(1, MAX_COORDINATOR_HISTORY_LIMIT)
        } as usize;
        let query_limit = (effective_limit + 1) as i64;

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;

        let mut sql = String::from(
            "SELECT i.item_uid, i.session_id, i.turn_uid, i.item_seq, i.created_at, i.item_json,
                    t.primary_product_id, t.compaction_before,
                    (SELECT MIN(i2.item_seq) FROM coordinator_history_items i2 WHERE i2.turn_uid = i.turn_uid)
               FROM coordinator_history_items i
               JOIN coordinator_history_turns t ON t.turn_uid = i.turn_uid
               JOIN coordinator_history_sessions s ON s.session_id = i.session_id
              WHERE 1 = 1",
        );
        let mut bound: Vec<SqlValue> = Vec::new();

        if let Some(cursor) = before {
            let p1 = bound.len() + 1;
            let p2 = bound.len() + 2;
            let p3 = bound.len() + 3;
            sql.push_str(&format!(
                " AND (i.created_at < ?{p1}
                   OR (i.created_at = ?{p1} AND (i.item_seq < ?{p2}
                       OR (i.item_seq = ?{p2} AND i.item_uid < ?{p3}))))"
            ));
            bound.push(SqlValue::Integer(cursor.created_at_ms));
            bound.push(SqlValue::Integer(cursor.item_seq));
            bound.push(SqlValue::Text(cursor.item_uid.clone()));
        }

        if let Some(pid) = product_id.filter(|p| !p.trim().is_empty()) {
            let p = bound.len() + 1;
            sql.push_str(&format!(
                " AND EXISTS (
                      SELECT 1 FROM coordinator_history_turn_products tp
                       WHERE tp.turn_uid = i.turn_uid AND tp.product_id = ?{p}
                  )"
            ));
            bound.push(SqlValue::Text(pid.to_owned()));
        }

        if let Some(thread_id) = thread_id {
            let p = bound.len() + 1;
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM coordinator_thread_items ti
                    WHERE ti.item_uid = i.item_uid AND ti.thread_id = COALESCE(
                        (SELECT thread_id FROM coordinator_thread_aliases WHERE retired_id = ?{p}), ?{p}))"
            ));
            bound.push(SqlValue::Text(thread_id.to_owned()));
        }

        match instance_ids {
            None => {}
            Some([]) => sql.push_str(" AND 1 = 0"),
            Some(ids) => {
                let start = bound.len() + 1;
                let placeholders = (0..ids.len())
                    .map(|offset| format!("?{}", start + offset))
                    .collect::<Vec<_>>()
                    .join(", ");
                sql.push_str(&format!(" AND s.instance_id IN ({placeholders})"));
                for id in ids {
                    bound.push(SqlValue::Text(id.clone()));
                }
            }
        }

        if let Some(clear) = clear {
            push_clear_filter(&mut sql, &mut bound, clear);
        }

        let limit_param = bound.len() + 1;
        sql.push_str(&format!(
            " ORDER BY i.created_at DESC, i.item_seq DESC, i.item_uid DESC LIMIT ?{limit_param}"
        ));
        bound.push(SqlValue::Integer(query_limit));

        struct RawItemRow {
            item_uid: String,
            session_id: String,
            turn_uid: String,
            item_seq: i64,
            created_at: i64,
            item_json: String,
            primary_product_id: Option<String>,
            compaction_before: i64,
            min_turn_item_seq: i64,
        }

        let mut stmt = tx.prepare(&sql)?;
        let mut rows: Vec<RawItemRow> = stmt
            .query_map(rusqlite::params_from_iter(bound.iter()), |row| {
                Ok(RawItemRow {
                    item_uid: row.get(0)?,
                    session_id: row.get(1)?,
                    turn_uid: row.get(2)?,
                    item_seq: row.get(3)?,
                    created_at: row.get(4)?,
                    item_json: row.get(5)?,
                    primary_product_id: row.get(6)?,
                    compaction_before: row.get(7)?,
                    min_turn_item_seq: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        let has_more = rows.len() > effective_limit;
        if has_more {
            rows.truncate(effective_limit);
        }
        // Return items in chronological (oldest -> newest) order.
        rows.reverse();

        if rows.is_empty() {
            return Ok(CoordinatorChatHistoryPage::default());
        }

        let next_cursor = if has_more {
            rows.first().map(|oldest| {
                CoordinatorHistoryCursor {
                    created_at_ms: oldest.created_at,
                    item_seq: oldest.item_seq,
                    item_uid: oldest.item_uid.clone(),
                }
                .format()
            })
        } else {
            None
        };

        let turn_uids: Vec<String> = rows
            .iter()
            .map(|r| r.turn_uid.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut products_by_turn: HashMap<String, Vec<String>> = HashMap::new();
        if !turn_uids.is_empty() {
            let placeholders = (1..=turn_uids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut tp_stmt = tx.prepare(&format!(
                "SELECT turn_uid, product_id
                   FROM coordinator_history_turn_products
                  WHERE turn_uid IN ({placeholders})
                  ORDER BY product_id ASC"
            ))?;
            let tp_rows = tp_stmt.query_map(rusqlite::params_from_iter(turn_uids.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for entry in tp_rows {
                let (turn_uid, pid) = entry?;
                products_by_turn.entry(turn_uid).or_default().push(pid);
            }
        }

        let session_ids: Vec<String> = rows
            .iter()
            .map(|r| r.session_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut session_dividers = Vec::new();
        if !session_ids.is_empty() {
            let placeholders = (1..=session_ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut sess_stmt = tx.prepare(&format!(
                "SELECT session_id, source_kind, generation_id, driver,
                        spawn_token, start_reason, handoff_write_id,
                        started_at, ended_at, instance_id
                   FROM coordinator_history_sessions
                  WHERE session_id IN ({placeholders})
                  ORDER BY started_at ASC, session_id ASC"
            ))?;
            let sess_rows = sess_stmt.query_map(rusqlite::params_from_iter(session_ids.iter()), |row| {
                let started_at: i64 = row.get(7)?;
                let ended_at: Option<i64> = row.get(8)?;
                Ok(CoordinatorChatSessionDivider::builder()
                    .session_id(row.get::<_, String>(0)?)
                    .source_kind(row.get::<_, String>(1)?)
                    .maybe_generation_id(row.get::<_, Option<String>>(2)?)
                    .driver(row.get::<_, String>(3)?)
                    .maybe_spawn_token(row.get::<_, Option<String>>(4)?)
                    .maybe_start_reason(row.get::<_, Option<String>>(5)?)
                    .maybe_handoff_write_id(row.get::<_, Option<String>>(6)?)
                    .started_at_ms(u64::try_from(started_at.max(0)).unwrap_or(0))
                    .maybe_ended_at_ms(ended_at.map(|v| u64::try_from(v.max(0)).unwrap_or(0)))
                    .instance_id(row.get::<_, String>(9)?)
                    .build())
            })?;
            for divider in sess_rows {
                session_dividers.push(divider?);
            }
        }

        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let decoded: CoordinatorChatItem = serde_json::from_str(&row.item_json)
                .with_context(|| format!("decoding coordinator_history_items.item_json for {}", row.item_uid))?;
            let product_ids = products_by_turn.get(&row.turn_uid).cloned().unwrap_or_default();
            items.push(
                CoordinatorChatHistoricalItem::builder()
                    .item_uid(row.item_uid)
                    .session_id(row.session_id)
                    .turn_uid(row.turn_uid)
                    .compaction_before(row.compaction_before != 0 && row.item_seq == row.min_turn_item_seq)
                    .created_at_ms(u64::try_from(row.created_at.max(0)).unwrap_or(0))
                    .item(decoded)
                    .item_seq(u64::try_from(row.item_seq.max(0)).unwrap_or(0))
                    .product_ids(product_ids)
                    .maybe_primary_product_id(row.primary_product_id)
                    .build(),
            );
        }

        let item_uids = items.iter().map(|item| item.item_uid.clone()).collect::<Vec<_>>();
        let item_threads = super::coordinator_threads::item_thread_tags(&tx, &item_uids)?;
        Ok(CoordinatorChatHistoryPage {
            item_threads,
            items,
            session_dividers,
            next_cursor,
        })
    }

    /// Search `coordinator_history_fts` for matching `item_uid`s.
    pub fn search_coordinator_history_fts(&self, fts_query: &str, limit: u32) -> Result<Vec<String>> {
        let limit = i64::from(limit.clamp(1, MAX_COORDINATOR_HISTORY_LIMIT));
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let mut stmt = tx.prepare(
            "SELECT item_uid
               FROM coordinator_history_fts
              WHERE coordinator_history_fts MATCH ?1
              LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![fts_query, limit], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole};

    fn msg_item(id: &str, seq: u64, ts_ms: u64, role: CoordinatorChatMessageRole, text: &str) -> CoordinatorChatItem {
        CoordinatorChatItem {
            id: id.to_owned(),
            seq,
            updated_seq: seq,
            ts_ms,
            kind: CoordinatorChatItemKind::Message(CoordinatorChatMessageItem::builder().role(role).text(text).build()),
        }
    }

    fn item_input(session_id: &str, item: &CoordinatorChatItem) -> CoordinatorHistoryItemInput {
        let text = match &item.kind {
            CoordinatorChatItemKind::Message(m) => m.text.clone(),
            _ => String::new(),
        };
        CoordinatorHistoryItemInput::builder()
            .item_uid(format!("{session_id}:{}", item.id))
            .item_id(item.id.clone())
            .item_seq(item.seq as i64)
            .created_at_ms(item.ts_ms as i64)
            .item_kind("message")
            .item_json(serde_json::to_string(item).unwrap())
            .searchable_text(text)
            .build()
    }

    #[test]
    fn cursor_parse_validates_shape_and_preserves_colons_in_item_uid() {
        let cursor = CoordinatorHistoryCursor {
            created_at_ms: 1_795_000_000_123,
            item_seq: 42,
            item_uid: "gen:g1:msg-42".to_owned(),
        };
        let encoded = cursor.format();
        assert_eq!(encoded, "1795000000123:42:gen:g1:msg-42");
        assert_eq!(CoordinatorHistoryCursor::parse(&encoded).unwrap(), cursor);
        assert!(CoordinatorHistoryCursor::parse("not-a-cursor").is_err());
        assert!(CoordinatorHistoryCursor::parse("-1:2:gen:g1:msg-1").is_err());
        assert!(CoordinatorHistoryCursor::parse("100:2:").is_err());
    }

    #[test]
    fn persist_is_idempotent_paginates_across_sessions_and_filters_by_product() {
        let (_dir, db) = crate::test_support::open_db();
        let prod_a = crate::test_support::create_test_product(&db);
        let prod_b = db
            .create_product(boss_protocol::CreateProductInput::builder().name("Beta").build())
            .unwrap();

        let s1 = CoordinatorHistorySessionInput::builder()
            .session_id("gen:g1")
            .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
            .generation_id("g1")
            .driver("claude")
            .spawn_token("tok-1")
            .start_reason("first_creation")
            .handoff_write_id("hw-1")
            .source_key("gen:g1")
            .started_at_ms(1_000)
            .ended_at_ms(2_000)
            .build();
        let i1 = msg_item("msg-1", 1, 1_100, CoordinatorChatMessageRole::Operator, "Fix cache");
        let i2 = msg_item(
            "msg-2",
            2,
            1_200,
            CoordinatorChatMessageRole::Coordinator,
            "Checking cache",
        );
        let t1 = CoordinatorHistoryTurnInput::builder()
            .turn_uid("gen:g1:turn:1")
            .turn_seq(1)
            .primary_product_id(prod_a.id.clone())
            .product_source(PRODUCT_SOURCE_SELECTED_PRODUCT)
            .product_ids(vec![prod_a.id.clone()])
            .owner_excerpt("Fix cache")
            .reply_excerpt("Checking cache")
            .started_at_ms(1_100)
            .ended_at_ms(1_200)
            .items(vec![item_input("gen:g1", &i1), item_input("gen:g1", &i2)])
            .build();

        let first = db
            .persist_coordinator_history_session(&s1, std::slice::from_ref(&t1))
            .unwrap();
        assert!(first.session_inserted);
        assert_eq!(first.items_written, 2);

        // Idempotent replay writes zero duplicate items or FTS rows.
        let second = db
            .persist_coordinator_history_session(&s1, std::slice::from_ref(&t1))
            .unwrap();
        assert!(!second.session_inserted);
        assert_eq!(second.items_written, 0);
        assert_eq!(db.search_coordinator_history_fts("cache", 10).unwrap().len(), 2);

        let s2 = CoordinatorHistorySessionInput::builder()
            .session_id("gen:g2")
            .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
            .generation_id("g2")
            .driver("codex")
            .spawn_token("tok-2")
            .start_reason("recreate_operator_reset")
            .handoff_write_id("hw-2")
            .source_key("gen:g2")
            .started_at_ms(3_000)
            .build();
        let i3 = msg_item(
            "msg-1",
            1,
            3_100,
            CoordinatorChatMessageRole::Operator,
            "Deploy beta pipeline",
        );
        let i4 = msg_item(
            "msg-2",
            2,
            3_200,
            CoordinatorChatMessageRole::Coordinator,
            "Pipeline ready",
        );
        let t2 = CoordinatorHistoryTurnInput::builder()
            .turn_uid("gen:g2:turn:1")
            .turn_seq(1)
            .primary_product_id(prod_b.id.clone())
            .product_source(PRODUCT_SOURCE_EXPLICIT)
            .product_ids(vec![prod_b.id.clone()])
            .compaction_before(true)
            .started_at_ms(3_100)
            .ended_at_ms(3_200)
            .items(vec![item_input("gen:g2", &i3), item_input("gen:g2", &i4)])
            .build();
        db.persist_coordinator_history_session(&s2, &[t2]).unwrap();

        // Unfiltered pagination with page size 2 walks newest -> oldest without loss or overlap.
        let page1 = db.fetch_coordinator_history_page(None, None, 2).unwrap();
        assert_eq!(page1.items.len(), 2);
        assert_eq!(page1.items[0].item_uid, "gen:g2:msg-1");
        assert!(page1.items[0].compaction_before, "first item of compacted turn");
        assert_eq!(page1.items[1].item_uid, "gen:g2:msg-2");
        assert!(!page1.items[1].compaction_before, "subsequent item in same turn");
        assert_eq!(page1.session_dividers.len(), 1);
        assert_eq!(page1.session_dividers[0].handoff_write_id.as_deref(), Some("hw-2"));
        let cursor = CoordinatorHistoryCursor::parse(page1.next_cursor.as_deref().unwrap()).unwrap();

        let page2 = db.fetch_coordinator_history_page(Some(&cursor), None, 2).unwrap();
        assert_eq!(page2.items.len(), 2);
        assert_eq!(page2.items[0].item_uid, "gen:g1:msg-1");
        assert_eq!(page2.items[1].item_uid, "gen:g1:msg-2");
        assert!(page2.next_cursor.is_none());

        // Product-scoped filter isolates each product cleanly.
        let only_a = db.fetch_coordinator_history_page(None, Some(&prod_a.id), 10).unwrap();
        assert_eq!(only_a.items.len(), 2);
        assert!(only_a.items.iter().all(|i| i.session_id == "gen:g1"));
        let only_b = db.fetch_coordinator_history_page(None, Some(&prod_b.id), 10).unwrap();
        assert_eq!(only_b.items.len(), 2);
        assert!(only_b.items.iter().all(|i| i.session_id == "gen:g2"));
    }

    #[test]
    fn history_sessions_stamp_and_filter_by_instance_id() {
        let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let main_item = msg_item("m1", 1, 1000, CoordinatorChatMessageRole::Operator, "from desktop");
        let main_session = CoordinatorHistorySessionInput::builder()
            .session_id("gen:main-1")
            .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
            .generation_id("main-1")
            .driver("claude")
            .source_key("gen:main-1")
            .started_at_ms(1000)
            .build();
        let main_turn = CoordinatorHistoryTurnInput::builder()
            .turn_uid("gen:main-1:t1")
            .turn_seq(1)
            .product_source(PRODUCT_SOURCE_UNSCOPED)
            .started_at_ms(1000)
            .ended_at_ms(1100)
            .items(vec![item_input("gen:main-1", &main_item)])
            .build();
        db.persist_coordinator_history_session(&main_session, &[main_turn])
            .unwrap();

        let dev_item = msg_item("d1", 1, 2000, CoordinatorChatMessageRole::Operator, "from phone");
        let dev_session = CoordinatorHistorySessionInput::builder()
            .session_id("gen:dev-1")
            .instance_id("device:iphone-1")
            .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
            .generation_id("dev-1")
            .driver("claude")
            .source_key("gen:dev-1")
            .started_at_ms(2000)
            .build();
        let dev_turn = CoordinatorHistoryTurnInput::builder()
            .turn_uid("gen:dev-1:t1")
            .turn_seq(1)
            .product_source(PRODUCT_SOURCE_UNSCOPED)
            .started_at_ms(2000)
            .ended_at_ms(2100)
            .items(vec![item_input("gen:dev-1", &dev_item)])
            .build();
        db.persist_coordinator_history_session(&dev_session, &[dev_turn])
            .unwrap();

        let unified = db
            .fetch_coordinator_instance_history_page(None, None, None, None, 10)
            .unwrap();
        assert_eq!(unified.items.len(), 2);
        assert_eq!(unified.session_dividers.len(), 2);
        assert_eq!(unified.session_dividers[0].instance_id, "main");
        assert_eq!(unified.session_dividers[1].instance_id, "device:iphone-1");

        let only_phone = db
            .fetch_coordinator_instance_history_page(None, None, None, Some(&["device:iphone-1".to_owned()]), 10)
            .unwrap();
        let allowed = db
            .fetch_coordinator_instance_history_page(
                None,
                None,
                None,
                Some(&["main".to_owned(), "device:iphone-1".to_owned()]),
                10,
            )
            .unwrap();
        assert_eq!(allowed.items.len(), 2);
        let none_allowed = db
            .fetch_coordinator_instance_history_page(None, None, None, Some(&[]), 10)
            .unwrap();
        assert!(none_allowed.items.is_empty());
        assert_eq!(only_phone.items.len(), 1);
        assert_eq!(only_phone.items[0].session_id, "gen:dev-1");
        assert_eq!(only_phone.session_dividers[0].instance_id, "device:iphone-1");
    }
}
