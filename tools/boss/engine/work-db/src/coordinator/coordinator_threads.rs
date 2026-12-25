//! Transactional thread storage. Runtime callers enforce the coordinator_threads switch;
//! durable reads and migrations remain available when the switch is off.
use crate::*;
use boss_protocol::{
    CoordinatorChatItemThreadTags, CoordinatorThreadCreationTrigger, CoordinatorThreadLink, CoordinatorThreadLinkKind,
    CoordinatorThreadStatus, CoordinatorThreadSummary,
};
use std::collections::BTreeSet;

#[path = "coordinator_thread_status.rs"]
mod status;

#[path = "coordinator_thread_followup.rs"]
mod followup;
pub use followup::CoordinatorTurnExcerpt;

#[path = "coordinator_ongoing_efforts.rs"]
pub(crate) mod ongoing;
pub use ongoing::CoordinatorOngoingEffortPromotion;

#[path = "coordinator_thread_lifecycle.rs"]
pub(crate) mod lifecycle;
pub use lifecycle::{CoordinatorThreadFinish, CoordinatorThreadLifecycleFacts};

#[path = "coordinator_thread_merge.rs"]
pub(crate) mod merge;
use merge::canonical_id;
pub use merge::{CoordinatorThreadEvidence, CoordinatorThreadMerge, CoordinatorThreadTurn};

#[path = "../coordinator_thread_reconciliation.rs"]
pub(crate) mod reconciliation;

#[path = "coordinator_thread_requests.rs"]
pub(crate) mod requests;

const COLUMNS: &str = "id, primary_product_id, product_source, title, title_source, status_line,
    status, creation_trigger, primary_project_id, session_mode, fork_generation_id,
    pending_notice_text, created_at, updated_at, last_activity_at, reported_at, last_seen_at,
    unrelated_turns_since_report, closed_at, close_reason";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Create or replace a thread snapshot and its links/product memberships atomically.
    /// Callers allocate stable `thr_` ids; replay is idempotent. Existing item tags and
    /// the original creation time survive updates. Task links are canonicalized, and
    /// their projects/products are included even if absent from the input snapshot.
    pub fn save_coordinator_thread(&self, thread: &CoordinatorThreadSummary) -> Result<CoordinatorThreadSummary> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let saved = save_thread(&tx, thread)?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn get_coordinator_thread(&self, id: &str) -> Result<Option<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        read_thread(&tx, &canonical_id(&tx, id)?)
    }

    /// Change only lifecycle columns, preserving concurrent links and title edits.
    pub fn set_coordinator_thread_closed(
        &self,
        id: &str,
        closed: bool,
        now_ms: i64,
    ) -> Result<CoordinatorThreadSummary> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = canonical_id(&tx, id)?;
        let changed = tx.execute(
            "UPDATE coordinator_threads SET status=CASE WHEN ?2 THEN 'closed' ELSE 'active' END,
             updated_at=?3, closed_at=CASE WHEN ?2 THEN ?3 ELSE NULL END,
             close_reason=CASE WHEN ?2 THEN 'manual' ELSE NULL END,
             reported_at=NULL, unrelated_turns_since_report=0,
             reopened_at=CASE WHEN ?2 THEN reopened_at ELSE ?3 END,
             last_activity_at=CASE WHEN ?2 THEN last_activity_at ELSE MAX(last_activity_at,?3) END
             WHERE id=?1",
            params![id, closed, now_ms],
        )?;
        anyhow::ensure!(changed > 0, "unknown thread: {id}");
        let thread = read_thread(&tx, &id)?.context("updated thread missing")?;
        tx.commit()?;
        Ok(thread)
    }

    /// An omitted id marks the selected product's threads seen. Seen timestamps
    /// are monotonic, so delayed client requests cannot make a thread unread.
    pub fn mark_coordinator_threads_seen(
        &self,
        id: Option<&str>,
        product_id: Option<&str>,
        seen_ms: i64,
    ) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = id.map(|id| canonical_id(&tx, id)).transpose()?;
        if let Some(id) = &id {
            anyhow::ensure!(read_thread(&tx, id)?.is_some(), "unknown thread: {id}");
        }
        let ids = tx
            .prepare(
                "UPDATE coordinator_threads SET last_seen_at=MAX(COALESCE(last_seen_at,0),?3)
             WHERE (?1 IS NOT NULL AND id=?1) OR (?1 IS NULL AND id IN
             (SELECT thread_id FROM coordinator_thread_products WHERE product_id=?2)) RETURNING id",
            )?
            .query_map(params![id, product_id, seen_ms], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let threads = ids
            .iter()
            .map(|id| read_thread(&tx, id)?.context("seen thread missing"))
            .collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(threads)
    }

    /// Threads under `product_id` (any of their products), or across all products
    /// when it is `None`. Open threads are listed awaiting a chat reply, then
    /// running, then an unread result, newest activity first (id descending on
    /// ties) within each group; remaining reported threads and closed threads
    /// follow. Open threads are always listed; `include_closed` adds closed ones,
    /// with `limit` applied to each group. Search is a literal, case-insensitive
    /// substring of title/status.
    pub fn list_coordinator_threads(
        &self,
        product_id: Option<&str>,
        include_closed: bool,
        search: Option<&str>,
        limit: u32,
    ) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let mut stmt = tx.prepare(
            "SELECT t.id FROM coordinator_threads t
            WHERE (?1 IS NULL OR EXISTS(SELECT 1 FROM coordinator_thread_products p
                WHERE p.thread_id=t.id AND p.product_id=?1))
            AND ((t.status IN ('resolved','closed','expired')) = ?2)
            AND (?3 IS NULL OR instr(lower(t.title || ' ' || t.status_line),lower(?3)) > 0)
            ORDER BY t.last_activity_at DESC,t.id DESC LIMIT ?4",
        )?;
        let mut threads = Vec::new();
        let groups: &[bool] = if include_closed { &[false, true] } else { &[false] };
        for closed in groups {
            let ids = stmt
                .query_map(params![product_id, closed, search, limit.clamp(1, 500)], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for id in ids {
                threads.push(read_thread(&tx, &id)?.context("listed thread missing")?);
            }
        }
        threads.sort_by(|a, b| {
            pane_group(a)
                .cmp(&pane_group(b))
                .then(b.last_activity_at.cmp(&a.last_activity_at))
                .then(b.id.cmp(&a.id))
        });
        Ok(threads)
    }

    /// Candidate threads for the follow-up classifier under `product_id`:
    /// open threads first, then resolved or expired threads whose window
    /// (`last_activity_at` for resolved, `finished_at` for expired) reaches
    /// `since_ms`. Status and time-window filtering happen in SQL before `limit`.
    pub fn list_coordinator_followup_candidates(
        &self,
        product_id: &str,
        since_ms: i64,
        limit: u32,
    ) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let mut stmt = tx.prepare(
            "SELECT t.id FROM coordinator_threads t
             WHERE EXISTS(SELECT 1 FROM coordinator_thread_products p
                 WHERE p.thread_id=t.id AND p.product_id=?1)
             AND (
                 t.status NOT IN ('resolved','closed','expired')
                 OR (t.status='resolved' AND t.last_activity_at >= ?2)
                 OR (t.status='expired' AND t.finished_at >= ?2)
             )
             ORDER BY
                 (t.status IN ('resolved','closed','expired')) ASC,
                 CASE WHEN t.status='expired' THEN t.finished_at ELSE t.last_activity_at END DESC,
                 t.id DESC
             LIMIT ?3",
        )?;
        let ids = stmt
            .query_map(params![product_id, since_ms, limit.clamp(1, 500)], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut threads = Vec::with_capacity(ids.len());
        for id in ids {
            threads.push(read_thread(&tx, &id)?.context("candidate thread missing")?);
        }
        Ok(threads)
    }

    /// Resolve a thread by exact id, case-insensitive exact title, or unique
    /// case-insensitive title substring.
    pub fn resolve_coordinator_thread(&self, selector: &str) -> Result<CoordinatorThreadSummary> {
        let selector = selector.trim();
        anyhow::ensure!(!selector.is_empty(), "thread selector must not be empty");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        if let Some(thread) = read_thread(&tx, &canonical_id(&tx, selector)?)? {
            return Ok(thread);
        }
        let exact_ids = tx
            .prepare("SELECT id FROM coordinator_threads WHERE lower(title)=lower(?1) ORDER BY last_activity_at DESC,id DESC")?
            .query_map([selector], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if exact_ids.len() == 1 {
            return read_thread(&tx, &exact_ids[0])?.context("matched thread missing");
        }
        if exact_ids.len() > 1 {
            let candidates = exact_ids
                .iter()
                .filter_map(|id| read_thread(&tx, id).ok().flatten())
                .map(|t| format!("{} ({})", t.id, t.title))
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!("ambiguous thread title {selector:?}; matches: {candidates}");
        }
        let partial_ids = tx
            .prepare(
                "SELECT id FROM coordinator_threads WHERE instr(lower(title),lower(?1)) > 0
                ORDER BY last_activity_at DESC,id DESC LIMIT 10",
            )?
            .query_map([selector], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match partial_ids.len() {
            0 => anyhow::bail!("unknown thread: {selector}"),
            1 => read_thread(&tx, &partial_ids[0])?.context("matched thread missing"),
            _ => {
                let candidates = partial_ids
                    .iter()
                    .filter_map(|id| read_thread(&tx, id).ok().flatten())
                    .map(|t| format!("{} ({})", t.id, t.title))
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow::bail!("ambiguous thread selector {selector:?}; matches: {candidates}");
            }
        }
    }

    /// Rename a thread (marking `title_source = 'manual'`) and optionally set
    /// `status_line`. A non-empty status line is a manual override that later
    /// status refreshes keep; an empty one removes it, restoring the derived status.
    pub fn rename_coordinator_thread(
        &self,
        id: &str,
        title: &str,
        status_line: Option<&str>,
        now_ms: i64,
    ) -> Result<CoordinatorThreadSummary> {
        let title = title.trim();
        anyhow::ensure!(!title.is_empty(), "thread title must not be empty");
        let status_line = status_line.map(str::trim);
        if let Some(line) = status_line {
            anyhow::ensure!(line.chars().count() <= 80, "thread status line exceeds 80 characters");
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = &canonical_id(&tx, id)?;
        let changed = tx.execute(
            "UPDATE coordinator_threads SET title=?2, title_source='manual', updated_at=?3 WHERE id=?1",
            params![id, title, now_ms],
        )?;
        anyhow::ensure!(changed > 0, "unknown thread: {id}");
        if let Some(line) = status_line {
            tx.execute(
                "UPDATE coordinator_threads SET manual_status_line=NULLIF(?2,''), status_line='' WHERE id=?1",
                params![id, line],
            )?;
            let thread = read_thread(&tx, id)?.context("renamed thread missing")?;
            let projected = status::project(&tx, &thread)?;
            tx.execute(
                "UPDATE coordinator_threads SET status_line=?2 WHERE id=?1",
                params![id, projected],
            )?;
        }
        let thread = read_thread(&tx, id)?.context("renamed thread missing")?;
        tx.commit()?;
        Ok(thread)
    }

    /// Create (optional), link (optional), and tag a turn (optional) in one transaction.
    /// Callers must have already validated the turn and link; this is the write side.
    pub fn tag_coordinator_thread_cli(
        &self,
        new_thread: Option<&CoordinatorThreadSummary>,
        thread_id: &str,
        link: Option<&CoordinatorThreadLink>,
        turn_uid: Option<&str>,
        tag_source: &str,
        now_ms: i64,
    ) -> Result<(CoordinatorThreadSummary, usize, Vec<CoordinatorChatItemThreadTags>)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(thread) = new_thread {
            save_thread(&tx, thread)?;
        }
        let mut id = canonical_id(&tx, thread_id)?;
        let mut extra_items = Vec::new();
        if let Some(link) = link {
            tx.execute(
                "DELETE FROM coordinator_effort_removals WHERE thread_id=?1 AND kind=?2 AND target_id=?3",
                params![id, link.target_kind.as_str(), link.target_id],
            )?;
            if link.target_kind == CoordinatorThreadLinkKind::Project {
                tx.execute("DELETE FROM coordinator_effort_removals WHERE thread_id=?1 AND kind='primary_project' AND target_id=?2",
                    params![id,link.target_id])?;
            }
            let linked = link_target(&tx, &id, link, now_ms)?;
            if ongoing::enabled(&tx)? && linked.creation_trigger == CoordinatorThreadCreationTrigger::OngoingEffort {
                let project = match link.target_kind {
                    CoordinatorThreadLinkKind::Project => Some(link.target_id.clone()),
                    CoordinatorThreadLinkKind::WorkItem => normalize_link(&tx, link)?.1,
                    CoordinatorThreadLinkKind::Subagent => None,
                };
                if let Some(project) = project {
                    let (adopted, _, moved) = ongoing::adopt_project(&tx, &id, &project, now_ms)?;
                    id = adopted.id;
                    extra_items.extend(moved);
                }
                extra_items.extend(ongoing::backfill_linked(&tx, &id, now_ms)?);
            }
        }
        let thread_id = &id;
        let tagged_items = if let Some(turn_uid) = turn_uid {
            tx.execute(
                "DELETE FROM coordinator_effort_removals WHERE thread_id=?1 AND kind='turn' AND target_id=?2",
                params![thread_id, turn_uid],
            )?;
            tag_turn(&tx, thread_id, turn_uid, tag_source, now_ms)?
        } else {
            0
        };
        if let Some(turn_uid) = turn_uid {
            extra_items.extend(history_turn_item_uids(&tx, turn_uid)?);
        }
        extra_items.sort();
        extra_items.dedup();
        let item_threads = item_thread_tags(&tx, &extra_items)?;
        let thread = read_thread(&tx, thread_id)?.context("tagged thread missing")?;
        tx.commit()?;
        Ok((thread, tagged_items, item_threads))
    }

    /// Unlink (optional) and untag a turn (optional) in one transaction.
    pub fn untag_coordinator_thread_cli(
        &self,
        thread_id: &str,
        link: Option<&CoordinatorThreadLink>,
        turn_uid: Option<&str>,
        now_ms: i64,
    ) -> Result<(CoordinatorThreadSummary, usize, Vec<CoordinatorChatItemThreadTags>)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let thread_id = &canonical_id(&tx, thread_id)?;
        let mut item_threads = Vec::new();
        let untagged_items = if let Some(turn_uid) = turn_uid {
            let item_uids = history_turn_item_uids(&tx, turn_uid)?;
            let removed = untag_turn(&tx, thread_id, turn_uid)?;
            let remaining = item_thread_tags(&tx, &item_uids)?;
            let mut by_uid: std::collections::HashMap<String, Vec<String>> = remaining
                .into_iter()
                .map(|tag| (tag.item_uid, tag.thread_ids))
                .collect();
            for uid in item_uids {
                let thread_ids = by_uid.remove(&uid).unwrap_or_default();
                item_threads.push(CoordinatorChatItemThreadTags {
                    item_uid: uid,
                    thread_ids,
                });
            }
            removed
        } else {
            0
        };
        // Unlink after untagging, so items removed here no longer justify a product.
        if let Some(link) = link {
            let existing = read_thread(&tx, thread_id)?.context("unknown thread")?;
            if existing.creation_trigger == CoordinatorThreadCreationTrigger::OngoingEffort
                && link.target_kind == CoordinatorThreadLinkKind::Project
                && existing.primary_project_id.as_deref() == Some(link.target_id.as_str())
            {
                ongoing::record_removal(&tx, thread_id, "primary_project", &link.target_id)?;
            }
            ongoing::record_removal(&tx, thread_id, link.target_kind.as_str(), &link.target_id)?;
            unlink_target(&tx, thread_id, link, now_ms)?;
        }
        let thread = read_thread(&tx, thread_id)?.context("untagged thread missing")?;
        tx.commit()?;
        Ok((thread, untagged_items, item_threads))
    }

    /// All durable `item_uid`s belonging to a history turn, in chronological order.
    pub fn coordinator_history_turn_item_uids(&self, turn_uid: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        history_turn_item_uids(&conn, turn_uid)
    }

    /// Durable `turn_uid` shared by `item_uids`, if those items are archived.
    pub fn coordinator_history_turn_uid_for_item_uids(&self, item_uids: &[String]) -> Result<Option<String>> {
        if item_uids.is_empty() {
            return Ok(None);
        }
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT turn_uid FROM coordinator_history_items
             WHERE item_uid IN (SELECT value FROM json_each(?1))",
        )?;
        let uids = stmt
            .query_map([serde_json::to_string(item_uids)?], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match uids.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.clone())),
            _ => anyhow::bail!("history items belong to multiple turns"),
        }
    }

    /// Whether a history turn with `turn_uid` exists in `coordinator_history_turns`.
    pub fn coordinator_history_turn_exists(&self, turn_uid: &str) -> Result<bool> {
        let conn = self.connect()?;
        history_turn_exists(&conn, turn_uid)
    }

    /// The link stored on `thread_id` that `selector` names, by target id or short
    /// id. Unlike work-item resolution this also finds deleted targets, so a link
    /// to a deleted item can still be removed.
    pub fn match_coordinator_thread_link(
        &self,
        thread_id: &str,
        selector: &str,
    ) -> Result<Option<CoordinatorThreadLink>> {
        let conn = self.connect()?;
        let links = read_thread(&conn, thread_id)?.context("unknown thread")?.links;
        if let Some(link) = links.iter().find(|link| link.target_id == selector) {
            return Ok(Some(link.clone()));
        }
        let (short_id, slug) = match boss_protocol::parse_work_item_selector(selector) {
            boss_protocol::WorkItemSelector::ShortId(n) => (n, None),
            boss_protocol::WorkItemSelector::ProductShortId { product_slug, n } => (n, Some(product_slug)),
            _ => return Ok(None),
        };
        let mut stmt = conn.prepare(
            "SELECT EXISTS(
                SELECT 1 FROM (SELECT id,short_id,product_id FROM tasks
                    UNION ALL SELECT id,short_id,product_id FROM projects) w
                JOIN products p ON p.id=w.product_id
                WHERE w.id=?1 AND w.short_id=?2 AND (?3 IS NULL OR p.slug=?3 OR p.id=?3))",
        )?;
        let mut matches = Vec::new();
        for link in links {
            if stmt.query_row(params![link.target_id, short_id, slug], |row| row.get::<_, bool>(0))? {
                matches.push(link);
            }
        }
        anyhow::ensure!(
            matches.len() <= 1,
            "`{selector}` matches several links on this thread; pass the target id"
        );
        Ok(matches.pop())
    }

    /// Total number of durable history items tagged to `thread_id`.
    pub fn count_coordinator_thread_items(&self, thread_id: &str) -> Result<usize> {
        let conn = self.connect()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coordinator_thread_items WHERE thread_id=?1",
            [canonical_id(&conn, thread_id)?],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count.max(0)).unwrap_or(0))
    }

    /// Resolve a revision, design task or child task to open threads linked to
    /// its chain root or project. The primary-project owner sorts first.
    pub fn coordinator_threads_for_link(&self, link: &CoordinatorThreadLink) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let (link, project) = normalize_link(&tx, link)?;
        let project = if link.target_kind == CoordinatorThreadLinkKind::Project {
            Some(link.target_id.clone())
        } else {
            project
        };
        let mut stmt = tx.prepare(
            "SELECT DISTINCT t.id FROM coordinator_threads t
            JOIN coordinator_thread_links l ON l.thread_id=t.id
            WHERE t.status IN ('active','reported') AND
                ((l.target_kind=?1 AND l.target_id=?2) OR (l.target_kind='project' AND l.target_id=?3))
            ORDER BY (t.primary_project_id=?3) DESC,t.created_at,t.id",
        )?;
        let ids = stmt
            .query_map(params![link.target_kind.as_str(), link.target_id, project], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .map(|id| read_thread(&tx, id)?.context("linked thread missing"))
            .collect()
    }

    /// Permanently remove the overlay only; durable history remains untouched.
    pub fn delete_coordinator_thread(&self, id: &str) -> Result<bool> {
        Ok(self
            .connect()?
            .execute("DELETE FROM coordinator_threads WHERE id=?1", [id])?
            > 0)
    }

    /// Attach a complete durable turn. No raw generation files are consulted.
    pub fn tag_coordinator_thread_turn(
        &self,
        thread_id: &str,
        turn_uid: &str,
        tag_source: &str,
        now_ms: i64,
    ) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let thread_id = canonical_id(&tx, thread_id)?;
        let changed = tag_turn(&tx, &thread_id, turn_uid, tag_source, now_ms)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Derive turn membership from the item so callers cannot tag the wrong turn.
    pub fn tag_coordinator_thread_item(
        &self,
        thread_id: &str,
        item_uid: &str,
        tag_source: &str,
        now_ms: i64,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let thread_id = canonical_id(&tx, thread_id)?;
        let turn: String = tx.query_row(
            "SELECT turn_uid FROM coordinator_history_items WHERE item_uid=?1",
            [item_uid],
            |r| r.get(0),
        )?;
        let changed = tx.execute(
            "INSERT INTO coordinator_thread_items VALUES (?1,?2,?3,?4,?5)
            ON CONFLICT(thread_id,item_uid) DO NOTHING",
            params![thread_id, item_uid, turn, tag_source, now_ms],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn untag_coordinator_thread_item(&self, thread_id: &str, item_uid: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = canonical_id(&tx, thread_id)?;
        ongoing::record_removal(&tx, &id, "item", item_uid)?;
        let removed = tx.execute(
            "DELETE FROM coordinator_thread_items WHERE thread_id=?1 AND item_uid=?2",
            params![id, item_uid],
        )?;
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Recover explicit filter attribution after a service restart without
    /// spreading unrelated item-only badges to the rest of a turn. Reads
    /// bindings for many turns with one connection and query.
    pub fn coordinator_turn_tag_threads_batch(
        &self,
        turn_uids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<String>>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT turn_uid,thread_id FROM coordinator_thread_items WHERE turn_uid IN (SELECT value FROM json_each(?1)) AND tag_source IN ('active_filter','cli_manual') ORDER BY turn_uid,thread_id",
        )?;
        let rows = stmt.query_map([serde_json::to_string(turn_uids)?], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut result = std::collections::HashMap::<String, Vec<String>>::new();
        for row in rows {
            let (turn, thread) = row?;
            result.entry(turn).or_default().push(thread);
        }
        Ok(result)
    }

    /// Batch badge lookup over a history page, including closed thread membership.
    pub fn coordinator_chat_item_thread_tags(
        &self,
        item_uids: &[String],
    ) -> Result<Vec<CoordinatorChatItemThreadTags>> {
        let conn = self.connect()?;
        item_thread_tags(&conn, item_uids)
    }

    /// Recompute the work-derived status without changing lifecycle state.
    pub fn refresh_coordinator_thread_status_line(&self, id: &str, now_ms: i64) -> Result<String> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = canonical_id(&tx, id)?;
        let thread = read_thread(&tx, &id)?.context("unknown thread")?;
        let line = status::project(&tx, &thread)?;
        tx.execute(
            "UPDATE coordinator_threads SET status_line=?2,updated_at=?3 WHERE id=?1",
            params![id, line, now_ms],
        )?;
        reconciliation::resume_if_running(&tx, &id)?;
        tx.commit()?;
        Ok(line)
    }
}

fn history_turn_item_uids(conn: &Connection, turn_uid: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT item_uid FROM coordinator_history_items WHERE turn_uid=?1 ORDER BY item_seq ASC, item_uid ASC",
    )?;
    let ids = stmt
        .query_map([turn_uid], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

fn history_turn_exists(conn: &Connection, turn_uid: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_history_turns WHERE turn_uid=?1)",
        [turn_uid],
        |row| row.get(0),
    )?)
}

fn thread_exists(conn: &Connection, thread_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_threads WHERE id=?1)",
        [thread_id],
        |row| row.get(0),
    )?)
}

fn tag_turn(tx: &Connection, thread_id: &str, turn_uid: &str, tag_source: &str, now_ms: i64) -> Result<usize> {
    anyhow::ensure!(history_turn_exists(tx, turn_uid)?, "unknown history turn");
    anyhow::ensure!(thread_exists(tx, thread_id)?, "unknown thread");
    let changed = tx.execute(
        "INSERT INTO coordinator_thread_items (thread_id,item_uid,turn_uid,tag_source,created_at)
            SELECT ?1,item_uid,turn_uid,?3,?4 FROM coordinator_history_items WHERE turn_uid=?2
            ON CONFLICT(thread_id,item_uid) DO NOTHING",
        params![thread_id, turn_uid, tag_source, now_ms],
    )?;
    Ok(changed)
}

fn untag_turn(tx: &Connection, thread_id: &str, turn_uid: &str) -> Result<usize> {
    anyhow::ensure!(thread_exists(tx, thread_id)?, "unknown thread: {thread_id}");
    ongoing::record_removal(tx, thread_id, "turn", turn_uid)?;
    let removed = tx.execute(
        "DELETE FROM coordinator_thread_items WHERE thread_id=?1 AND turn_uid=?2",
        params![thread_id, turn_uid],
    )?;
    Ok(removed)
}

fn link_target(
    tx: &Connection,
    id: &str,
    link: &CoordinatorThreadLink,
    now_ms: i64,
) -> Result<CoordinatorThreadSummary> {
    anyhow::ensure!(read_thread(tx, id)?.is_some(), "unknown thread: {id}");
    let (normalized, project) = normalize_link(tx, link)?;
    let mut links_to_add = vec![normalized];
    if let Some(project_id) = project {
        links_to_add.push(
            normalize_link(
                tx,
                &CoordinatorThreadLink {
                    target_kind: CoordinatorThreadLinkKind::Project,
                    target_id: project_id,
                    product_id: None,
                },
            )?
            .0,
        );
    }
    // The first entry is the requested link; any other is its parent project,
    // added for the caller and removed again once no work item needs it.
    for (index, entry) in links_to_add.iter().enumerate() {
        tx.execute(
            "INSERT INTO coordinator_thread_links (thread_id,target_kind,target_id,product_id,created_at,derived)
                 VALUES (?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(thread_id,target_kind,target_id) DO UPDATE SET
                    product_id=excluded.product_id, derived=MIN(derived,excluded.derived)",
            params![
                id,
                entry.target_kind.as_str(),
                entry.target_id,
                entry.product_id,
                now_ms,
                index > 0
            ],
        )?;
        if let Some(product_id) = &entry.product_id {
            tx.execute(
                "INSERT INTO coordinator_thread_products (thread_id,product_id,added_at)
                     VALUES (?1,?2,?3) ON CONFLICT(thread_id,product_id) DO NOTHING",
                params![id, product_id, now_ms],
            )?;
        }
    }
    let thread = read_thread(tx, id)?.context("linked thread missing")?;
    let line = status::project(tx, &thread)?;
    tx.execute(
        "UPDATE coordinator_threads
                SET status_line=?2, updated_at=?3, last_activity_at=MAX(last_activity_at,?3)
              WHERE id=?1",
        params![id, line, now_ms],
    )?;
    read_thread(tx, id)?.context("linked thread missing")
}

fn unlink_target(
    tx: &Connection,
    id: &str,
    link: &CoordinatorThreadLink,
    now_ms: i64,
) -> Result<CoordinatorThreadSummary> {
    anyhow::ensure!(read_thread(tx, id)?.is_some(), "unknown thread: {id}");
    let target_id = match normalize_link(tx, link) {
        Ok((normalized, _)) => normalized.target_id,
        Err(_) => link.target_id.clone(),
    };
    let removed = tx.execute(
        "DELETE FROM coordinator_thread_links WHERE thread_id=?1 AND target_kind=?2 AND target_id=?3",
        params![id, link.target_kind.as_str(), target_id],
    )?;
    tx.execute(
        "DELETE FROM coordinator_effort_backfilled_links WHERE thread_id=?1 AND target_kind=?2 AND target_id=?3",
        params![id, link.target_kind.as_str(), target_id],
    )?;
    if link.target_kind == CoordinatorThreadLinkKind::Project {
        tx.execute(
            "UPDATE coordinator_threads SET primary_project_id=NULL
                  WHERE id=?1 AND primary_project_id=?2",
            params![id, target_id],
        )?;
    }
    if removed > 0 {
        remove_unjustified_links_and_products(tx, id)?;
    }
    let thread = read_thread(tx, id)?.context("unlinked thread missing")?;
    let line = status::project(tx, &thread)?;
    tx.execute(
        "UPDATE coordinator_threads SET status_line=?2, updated_at=?3 WHERE id=?1",
        params![id, line, now_ms],
    )?;
    read_thread(tx, id)?.context("unlinked thread missing")
}

/// After a link is removed: drop parent-project links that no remaining work
/// item needs (the primary project stays), then product memberships that neither
/// the primary product, a remaining link nor a tagged item's turn accounts for.
fn remove_unjustified_links_and_products(tx: &Connection, id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM coordinator_thread_links
            WHERE thread_id=?1 AND target_kind='project' AND derived=1
              AND target_id IS NOT (SELECT primary_project_id FROM coordinator_threads WHERE id=?1)
              AND NOT EXISTS(SELECT 1 FROM coordinator_thread_links w JOIN tasks t ON t.id=w.target_id
                  WHERE w.thread_id=?1 AND w.target_kind='work_item'
                    AND t.project_id=coordinator_thread_links.target_id)",
        [id],
    )?;
    tx.execute(
        "DELETE FROM coordinator_thread_products WHERE thread_id=?1 AND product_id NOT IN (
            SELECT primary_product_id FROM coordinator_threads WHERE id=?1
            UNION SELECT product_id FROM coordinator_thread_links
                WHERE thread_id=?1 AND product_id IS NOT NULL
            UNION SELECT h.primary_product_id FROM coordinator_thread_items i
                JOIN coordinator_history_turns h ON h.turn_uid=i.turn_uid
                WHERE i.thread_id=?1 AND h.primary_product_id IS NOT NULL)",
        [id],
    )?;
    Ok(())
}

fn normalize_link(conn: &Connection, link: &CoordinatorThreadLink) -> Result<(CoordinatorThreadLink, Option<String>)> {
    let mut link = link.clone();
    let project = match link.target_kind {
        CoordinatorThreadLinkKind::WorkItem => {
            link.target_id = crate::chain_helpers::chain_root(conn, &link.target_id)?;
            let task = query_task(conn, &link.target_id)?.context("unknown linked task")?;
            link.product_id = Some(task.product_id);
            task.project_id
        }
        CoordinatorThreadLinkKind::Project => {
            let project = query_project(conn, &link.target_id)?.context("unknown linked project")?;
            link.product_id = Some(project.product_id);
            None
        }
        CoordinatorThreadLinkKind::Subagent => {
            anyhow::ensure!(
                link.target_id
                    .split_once(':')
                    .is_some_and(|(g, s)| !g.is_empty() && !s.is_empty()),
                "subagent link must include generation and session ids"
            );
            None
        }
    };
    Ok((link, project))
}

/// The coordinator asked in this open thread after the owner's last message in
/// it. An owner turn clears the flag as soon as it is tagged, even while the
/// turn is still running; the settle rule keeps its stricter recorded-exchange
/// test so a filed thread does not resolve before that turn ends.
fn awaits_owner_sql() -> String {
    format!(
        "status IN ('active','reported') AND {}",
        requests::unanswered_question_sql(
            "coordinator_threads.id",
            "i",
            "h",
            "(e.operator OR h.owner_excerpt!='')"
        )
    )
}

/// Pane rank: awaiting a chat reply, then running, then an unread result.
fn pane_group(thread: &CoordinatorThreadSummary) -> u8 {
    if !matches!(
        thread.status,
        CoordinatorThreadStatus::Active | CoordinatorThreadStatus::Reported
    ) {
        return 4;
    }
    if thread.awaiting_owner_reply {
        0
    } else if thread.status == CoordinatorThreadStatus::Active {
        1
    } else if thread.status == CoordinatorThreadStatus::Reported {
        if merge::is_unread(thread) { 2 } else { 3 }
    } else {
        4
    }
}

fn read_thread(conn: &Connection, id: &str) -> Result<Option<CoordinatorThreadSummary>> {
    let mut thread = conn
        .query_row(
            &format!(
                "SELECT {COLUMNS}, ({}) FROM coordinator_threads WHERE id=?1",
                awaits_owner_sql()
            ),
            [id],
            |r| {
                Ok(CoordinatorThreadSummary {
                    id: r.get(0)?,
                    primary_product_id: r.get(1)?,
                    product_source: r.get(2)?,
                    title: r.get(3)?,
                    title_source: r.get(4)?,
                    status_line: r.get(5)?,
                    status: crate::mappers::parse_text_column::<CoordinatorThreadStatus>(6, &r.get::<_, String>(6)?)?,
                    creation_trigger: crate::mappers::parse_text_column::<CoordinatorThreadCreationTrigger>(
                        7,
                        &r.get::<_, String>(7)?,
                    )?,
                    primary_project_id: r.get(8)?,
                    session_mode: r.get(9)?,
                    fork_generation_id: r.get(10)?,
                    pending_notice_text: r.get(11)?,
                    created_at: r.get(12)?,
                    updated_at: r.get(13)?,
                    last_activity_at: r.get(14)?,
                    reported_at: r.get(15)?,
                    last_seen_at: r.get(16)?,
                    unrelated_turns_since_report: r.get(17)?,
                    closed_at: r.get(18)?,
                    close_reason: r.get(19)?,
                    product_ids: Vec::new(),
                    links: Vec::new(),
                    awaiting_owner_reply: r.get(20)?,
                })
            },
        )
        .optional()?;
    if let Some(t) = &mut thread {
        t.product_ids = conn
            .prepare("SELECT product_id FROM coordinator_thread_products WHERE thread_id=?1 ORDER BY product_id")?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        t.links = conn.prepare("SELECT target_kind,target_id,product_id FROM coordinator_thread_links WHERE thread_id=?1 ORDER BY target_kind,target_id")?
            .query_map([id], |r| Ok(CoordinatorThreadLink {
                target_kind:crate::mappers::parse_text_column::<CoordinatorThreadLinkKind>(0,&r.get::<_,String>(0)?)?,target_id:r.get(1)?,product_id:r.get(2)?,
            }))?.collect::<rusqlite::Result<_>>()?;
    }
    Ok(thread)
}

/// Use the caller's transaction for a consistent page and badge snapshot.
pub(super) fn item_thread_tags(conn: &Connection, item_uids: &[String]) -> Result<Vec<CoordinatorChatItemThreadTags>> {
    let mut stmt = conn.prepare(
        "SELECT item_uid,thread_id FROM coordinator_thread_items
            WHERE item_uid IN (SELECT value FROM json_each(?1)) ORDER BY item_uid,thread_id",
    )?;
    let mut tags: Vec<CoordinatorChatItemThreadTags> = Vec::new();
    for row in stmt.query_map([serde_json::to_string(item_uids)?], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (item_uid, thread_id) = row?;
        if let Some(last) = tags.last_mut().filter(|last| last.item_uid == item_uid) {
            last.thread_ids.push(thread_id);
        } else {
            tags.push(CoordinatorChatItemThreadTags {
                item_uid,
                thread_ids: vec![thread_id],
            });
        }
    }
    Ok(tags)
}

fn save_thread(tx: &Connection, thread: &CoordinatorThreadSummary) -> Result<CoordinatorThreadSummary> {
    anyhow::ensure!(
        !thread.id.is_empty() && !thread.title.trim().is_empty(),
        "thread id and title are required"
    );
    anyhow::ensure!(
        thread.status_line.chars().count() <= 80,
        "thread status line exceeds 80 characters"
    );
    let mut links = thread.links.clone();
    if let Some(project) = &thread.primary_project_id {
        links.push(CoordinatorThreadLink {
            target_kind: CoordinatorThreadLinkKind::Project,
            target_id: project.clone(),
            product_id: None,
        });
    }
    let mut normalized = Vec::new();
    let mut requested = BTreeSet::new();
    for link in links {
        let (link, project) = normalize_link(tx, &link)?;
        requested.insert((link.target_kind.as_str(), link.target_id.clone()));
        normalized.push(link);
        if let Some(project) = project {
            normalized.push(
                normalize_link(
                    tx,
                    &CoordinatorThreadLink {
                        target_kind: CoordinatorThreadLinkKind::Project,
                        target_id: project,
                        product_id: None,
                    },
                )?
                .0,
            );
        }
    }
    let mut products: BTreeSet<_> = thread.product_ids.iter().cloned().collect();
    products.insert(thread.primary_product_id.clone());
    products.extend(normalized.iter().filter_map(|l| l.product_id.clone()));
    tx.execute(
        "INSERT INTO coordinator_threads (
                id, primary_product_id, product_source, title, title_source, status_line,
                status, creation_trigger, primary_project_id, session_mode, fork_generation_id,
                pending_notice_text, created_at, updated_at, last_activity_at, reported_at, last_seen_at,
                unrelated_turns_since_report, closed_at, close_reason
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)
             ON CONFLICT(id) DO UPDATE SET
                primary_product_id=excluded.primary_product_id, product_source=excluded.product_source,
                title=excluded.title, title_source=excluded.title_source,
                status_line=CASE WHEN manual_status_line IS NULL THEN excluded.status_line ELSE status_line END,
                status=excluded.status, creation_trigger=excluded.creation_trigger,
                primary_project_id=excluded.primary_project_id, session_mode=excluded.session_mode,
                fork_generation_id=excluded.fork_generation_id, pending_notice_text=excluded.pending_notice_text,
                updated_at=excluded.updated_at, last_activity_at=excluded.last_activity_at,
                reported_at=excluded.reported_at, last_seen_at=excluded.last_seen_at,
                unrelated_turns_since_report=excluded.unrelated_turns_since_report,
                closed_at=excluded.closed_at, close_reason=excluded.close_reason",
        params![
            thread.id,
            thread.primary_product_id,
            thread.product_source,
            thread.title,
            thread.title_source,
            thread.status_line,
            thread.status.as_str(),
            thread.creation_trigger.as_str(),
            thread.primary_project_id,
            thread.session_mode,
            thread.fork_generation_id,
            thread.pending_notice_text,
            thread.created_at,
            thread.updated_at,
            thread.last_activity_at,
            thread.reported_at,
            thread.last_seen_at,
            thread.unrelated_turns_since_report,
            thread.closed_at,
            thread.close_reason
        ],
    )?;
    tx.execute(
        "DELETE FROM coordinator_thread_products WHERE thread_id=?1
             AND product_id NOT IN (SELECT value FROM json_each(?2))",
        params![thread.id, serde_json::to_string(&products)?],
    )?;
    tx.execute(
        "DELETE FROM coordinator_thread_links WHERE thread_id=?1 AND NOT EXISTS (
            SELECT 1 FROM json_each(?2) WHERE json_extract(value,'$.target_kind')=coordinator_thread_links.target_kind
            AND json_extract(value,'$.target_id')=coordinator_thread_links.target_id)",
        params![thread.id, serde_json::to_string(&normalized)?],
    )?;
    for product in products {
        tx.execute(
            "INSERT INTO coordinator_thread_products VALUES (?1,?2,?3) ON CONFLICT(thread_id,product_id) DO NOTHING",
            params![thread.id, product, thread.updated_at],
        )?;
    }
    for link in normalized {
        tx.execute(
            "INSERT INTO coordinator_thread_links (thread_id,target_kind,target_id,product_id,created_at,derived)
                VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(thread_id,target_kind,target_id) DO UPDATE SET product_id=excluded.product_id",
            params![
                thread.id,
                link.target_kind.as_str(),
                link.target_id,
                link.product_id,
                thread.updated_at,
                !requested.contains(&(link.target_kind.as_str(), link.target_id.clone()))
            ],
        )?;
    }
    let saved = read_thread(tx, &thread.id)?.context("saved thread missing")?;
    Ok(saved)
}
