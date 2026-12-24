//! Transactional notice outbox. A notice is acknowledged only after archival.
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Observe a transition and enqueue its notice exactly once. An empty state
    /// resets the transition without emitting anything (for example, reopened work).
    /// `completion` is the work item and when it completed: work first seen
    /// already finished before any thread linked it is recorded silently.
    pub fn queue_coordinator_thread_notice(
        &self,
        key: &str,
        state: &str,
        text: &str,
        completion: Option<(&str, i64)>,
        thread_ids: &[String],
        now: i64,
    ) -> Result<()> {
        if thread_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<(String, i64)> = tx
            .query_row(
                "SELECT state,revision FROM coordinator_thread_work_states WHERE target_id=?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        // Before the collapse to `terminal`, a finished item stored its status.
        let legacy_terminal = state == "terminal";
        if old.as_ref().is_some_and(|(previous, _)| {
            previous == state || (legacy_terminal && matches!(previous.as_str(), "done" | "archived"))
        }) {
            return Ok(());
        }
        let finished_before_tracking = match completion {
            // Date the tracking from the item's own link, else (covered only
            // through a project) from the threads it would notify.
            Some((target, completed_at_ms)) if old.is_none() => tx
                .query_row(
                    "SELECT COALESCE(
                        (SELECT MIN(created_at) FROM coordinator_thread_links WHERE target_id=?1),
                        (SELECT MIN(created_at) FROM coordinator_thread_links
                         WHERE thread_id IN (SELECT value FROM json_each(?2))))",
                    params![target, serde_json::to_string(thread_ids)?],
                    |r| r.get::<_, Option<i64>>(0),
                )?
                .is_some_and(|linked_at_ms| completed_at_ms < linked_at_ms),
            _ => false,
        };
        let revision = old.map_or(1, |(_, revision)| revision + 1);
        tx.execute(
            "INSERT INTO coordinator_thread_work_states VALUES (?1,?2,?3)
            ON CONFLICT(target_id) DO UPDATE SET state=excluded.state,revision=excluded.revision",
            params![key, state, revision],
        )?;
        if !state.is_empty() && !finished_before_tracking {
            tx.execute(
                "INSERT INTO coordinator_thread_notices (id,text,thread_ids,created_at) VALUES (?1,?2,?3,?4)",
                params![next_id("ctn"), text, serde_json::to_string(thread_ids)?, now],
            )?;
            tx.execute(
                "UPDATE coordinator_threads SET pending_notice_text=?2 WHERE id IN (SELECT value FROM json_each(?1))",
                params![serde_json::to_string(thread_ids)?, text],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn pending_coordinator_thread_notices(&self) -> Result<Vec<CoordinatorThreadNotice>> {
        let conn = self.connect()?;
        let rows = conn.prepare("SELECT id,text,thread_ids FROM coordinator_thread_notices WHERE item_uid IS NULL ORDER BY created_at,id")?
            .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, text, threads)| {
                Ok(CoordinatorThreadNotice {
                    id,
                    text,
                    thread_ids: serde_json::from_str(&threads)?,
                })
            })
            .collect()
    }

    /// Match stable service notice ids after the history archiver has persisted
    /// them. Tagging and acknowledging the outbox entry commit together.
    pub fn archive_coordinator_thread_notices(&self) -> Result<Vec<CoordinatorChatItemThreadTags>> {
        let conn = self.connect()?;
        let pending: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM coordinator_thread_notices n
                JOIN coordinator_history_items i ON i.item_id='intent-notice-key-' || n.id
                WHERE n.item_uid IS NULL AND i.item_kind='notice')",
            [],
            |r| r.get(0),
        )?;
        if !pending {
            return Ok(Vec::new());
        }
        drop(conn);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = tx
            .prepare(
                "SELECT n.id,n.thread_ids,i.item_uid,i.turn_uid FROM coordinator_thread_notices n
            JOIN coordinator_history_items i ON i.item_id='intent-notice-key-' || n.id
            WHERE n.item_uid IS NULL AND i.item_kind='notice' ORDER BY i.created_at,i.item_uid",
            )?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut item_ids = Vec::new();
        for (id, threads, item, turn) in rows {
            for thread in serde_json::from_str::<Vec<String>>(&threads)? {
                tx.execute(
                    "INSERT INTO coordinator_thread_items (thread_id,item_uid,turn_uid,tag_source,created_at)
                    SELECT id,?2,?3,'engine_notice',updated_at FROM coordinator_threads WHERE id=?1
                    ON CONFLICT DO NOTHING",
                    params![thread, item, turn],
                )?;
                tx.execute(
                    "INSERT INTO coordinator_history_turn_products (turn_uid,product_id)
                    SELECT ?1,product_id FROM coordinator_thread_products WHERE thread_id=?2 ON CONFLICT DO NOTHING",
                    params![turn, thread],
                )?;
            }
            tx.execute(
                "UPDATE coordinator_thread_notices SET item_uid=?2 WHERE id=?1",
                params![id, item],
            )?;
            item_ids.push(item);
        }
        let tags = item_thread_tags(&tx, &item_ids)?;
        for tag in &tags {
            for thread in &tag.thread_ids {
                tx.execute(
                    "UPDATE coordinator_threads SET pending_notice_text=(
                    SELECT text FROM coordinator_thread_notices n WHERE n.item_uid IS NULL
                    AND EXISTS(SELECT 1 FROM json_each(n.thread_ids) WHERE value=?1) ORDER BY created_at,id LIMIT 1)
                    WHERE id=?1",
                    [thread],
                )?;
            }
        }
        tx.commit()?;
        Ok(tags)
    }

    /// Update only engine-owned activity fields, preserving user edits and
    /// manual closure. Human questions take precedence over running agents,
    /// followed by work status and conversational reports.
    pub fn refresh_coordinator_thread_activity(
        &self,
        id: &str,
        subagent_line: Option<&str>,
        reported: bool,
        now: i64,
    ) -> Result<CoordinatorThreadSummary> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = canonical_id(&tx, id)?;
        let id = id.as_str();
        let mut thread = read_thread(&tx, id)?.context("unknown thread")?;
        if let Some(line) = subagent_line {
            let line: String = line.chars().take(80).collect();
            if reported || line.is_empty() {
                let removed = tx.execute("DELETE FROM coordinator_thread_agent_activity WHERE thread_id=?1", [id])?;
                // An empty line only retires a running caption; any other
                // caption (such as a reported result) is left as it was.
                if !line.is_empty() || removed > 0 {
                    thread.status_line = line;
                }
            } else {
                thread.status_line = line;
                tx.execute(
                    "INSERT INTO coordinator_thread_agent_activity VALUES (?1,?2)
                     ON CONFLICT(thread_id) DO UPDATE SET status_line=excluded.status_line",
                    params![id, &thread.status_line],
                )?;
            }
        }
        // A caption passed as reported is the agents' result reaching the chat.
        if reported && subagent_line.is_some() {
            tx.execute(
                "UPDATE coordinator_thread_requests SET agent_reported_at=MAX(?2,agent_at) WHERE thread_id=?1",
                params![id, now],
            )?;
        }
        let line = status::project(&tx, &thread)?;
        let open_work = has_open_work(&tx, id)?;
        tx.execute(
            "UPDATE coordinator_threads SET status_line=?2,updated_at=MAX(updated_at,?3),
             status=CASE WHEN ?4 AND ?3>=last_activity_at AND status='active' THEN 'reported' ELSE status END,
             reported_at=CASE WHEN ?4 AND ?3>=last_activity_at AND status='active' THEN ?3 ELSE reported_at END WHERE id=?1",
            params![
                id,
                line,
                now,
                reported && !open_work && thread.pending_notice_text.is_none()
            ],
        )?;
        resume_if_running(&tx, id)?;
        let result = read_thread(&tx, id)?.context("updated thread missing")?;
        tx.commit()?;
        Ok(result)
    }

    /// True when the stored running-agent caption is still non-empty.
    pub fn coordinator_thread_has_live_agents(&self, thread_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_thread_agent_activity WHERE thread_id=?1 AND status_line!='')",
            [thread_id],
            |r| r.get(0),
        )
        .map_err(Into::into)
    }

    /// Drop running-agent captions for threads whose subagent links belong to
    /// `generation`, then recompute each thread's work-derived status line.
    pub fn clear_coordinator_thread_agent_activity_for_generation(
        &self,
        generation: &str,
        now: i64,
    ) -> Result<Vec<CoordinatorThreadSummary>> {
        self.clear_agent_activity_matching(
            // Only threads still showing a running caption, and not already
            // carrying an agent of another generation whose caption this is.
            "SELECT DISTINCT l.thread_id FROM coordinator_thread_links l
             JOIN coordinator_thread_agent_activity a ON a.thread_id=l.thread_id
             WHERE l.target_kind='subagent' AND substr(l.target_id,1,length(?1)+1)=?1||':'
               AND NOT EXISTS(
                SELECT 1 FROM coordinator_thread_links o
                WHERE o.thread_id=l.thread_id AND o.target_kind='subagent'
                  AND substr(o.target_id,1,length(?1)+1)!=?1||':')",
            generation,
            now,
        )
    }

    /// Drop running-agent captions that do not belong to the live generation,
    /// including leftovers after a crash skipped generation-end cleanup.
    pub fn clear_stale_coordinator_thread_agent_activity(
        &self,
        live_generation: &str,
        now: i64,
    ) -> Result<Vec<CoordinatorThreadSummary>> {
        // An agent of an ended session has no result left to report.
        self.connect()?.execute(
            "UPDATE coordinator_thread_requests SET agent_reported_at=agent_at
             WHERE agent_at>COALESCE(agent_reported_at,-1) AND NOT EXISTS(
                SELECT 1 FROM coordinator_thread_links l
                WHERE l.thread_id=coordinator_thread_requests.thread_id AND l.target_kind='subagent'
                  AND substr(l.target_id,1,length(?1)+1)=?1||':')",
            [live_generation],
        )?;
        self.clear_agent_activity_matching(
            "SELECT a.thread_id FROM coordinator_thread_agent_activity a
             WHERE NOT EXISTS(
                SELECT 1 FROM coordinator_thread_links l
                WHERE l.thread_id=a.thread_id AND l.target_kind='subagent'
                  AND substr(l.target_id,1,length(?1)+1)=?1||':')",
            live_generation,
            now,
        )
    }

    fn clear_agent_activity_matching(
        &self,
        select_sql: &str,
        generation: &str,
        now: i64,
    ) -> Result<Vec<CoordinatorThreadSummary>> {
        let conn = self.connect()?;
        let ids = conn
            .prepare(select_sql)?
            .query_map([generation], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        drop(conn);
        // Each refresh retires the running caption and recomputes the line.
        ids.iter()
            .map(|id| self.refresh_coordinator_thread_activity(id, Some(""), false, now))
            .collect()
    }
}
