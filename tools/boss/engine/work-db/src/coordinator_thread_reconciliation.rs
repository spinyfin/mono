//! Durable inputs and atomic mutations for automatic coordinator threads.
use super::*;
use rusqlite::OptionalExtension;

pub(crate) const MIGRATION_ID: &str = "20261216_2110_coordinator_thread_reconciliation";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_thread_rpc_observations (
            generation TEXT NOT NULL, turn_id TEXT NOT NULL, target_id TEXT NOT NULL,
            operation TEXT NOT NULL, started INTEGER NOT NULL,
            PRIMARY KEY(generation,turn_id,target_id,operation)
         );
         CREATE TABLE IF NOT EXISTS coordinator_thread_work_states (
            target_id TEXT PRIMARY KEY, state TEXT NOT NULL, revision INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS coordinator_thread_notices (
            id TEXT PRIMARY KEY, text TEXT NOT NULL, thread_ids TEXT NOT NULL,
            item_uid TEXT, created_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS coordinator_thread_agent_activity (
            thread_id TEXT PRIMARY KEY REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            status_line TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS coordinator_thread_notices_pending ON coordinator_thread_notices(created_at)
            WHERE item_uid IS NULL;
         CREATE INDEX IF NOT EXISTS coordinator_thread_notice_items ON coordinator_history_items(item_id) WHERE item_kind='notice';",
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorThreadRpc {
    pub turn_id: String,
    pub target_id: String,
    pub operation: String,
    pub started: bool,
}

#[derive(Debug, Clone)]
pub struct CoordinatorThreadNotice {
    pub id: String,
    pub text: String,
    pub thread_ids: Vec<String>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Persist one request's observations in one transaction.
    pub fn record_coordinator_thread_rpcs(&self, generation: &str, rpcs: &[CoordinatorThreadRpc]) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for rpc in rpcs {
            tx.execute(
                "INSERT INTO coordinator_thread_rpc_observations VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT DO NOTHING",
                params![generation, rpc.turn_id, rpc.target_id, rpc.operation, rpc.started],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// True when a work invalidation can change a thread or the notice outbox
    /// still has undelivered rows. Runtime-only updates of unlinked items skip
    /// the Immediate archive transaction.
    pub fn coordinator_work_reconciliation_needed(&self, ids: &[String]) -> Result<bool> {
        let conn = self.connect()?;
        let pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_thread_notices WHERE item_uid IS NULL)",
            [],
            |r| r.get(0),
        )?;
        if pending || ids.is_empty() {
            return Ok(pending);
        }
        let mut targets = ids.to_vec();
        for id in ids {
            if let Ok(root) = crate::chain_helpers::chain_root(&conn, id) {
                targets.push(root);
            }
            if let Ok(Some(task)) = query_task(&conn, id)
                && let Some(project) = task.project_id
            {
                targets.push(project);
            }
        }
        let targets = serde_json::to_string(&targets)?;
        // A latent filing has no link yet; an open human question promotes it.
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_thread_links WHERE target_id IN (SELECT value FROM json_each(?1)))
                OR (EXISTS(SELECT 1 FROM operator_questions WHERE status='open' AND work_item_id IN (SELECT value FROM json_each(?1)))
                    AND EXISTS(SELECT 1 FROM coordinator_history_turns t, json_each(t.latent_work_items_json) j
                               WHERE j.value IN (SELECT value FROM json_each(?1))))",
            [targets],
            |r| r.get(0),
        )
        .map_err(Into::into)
    }

    pub fn coordinator_thread_rpcs(&self, generation: &str) -> Result<Vec<CoordinatorThreadRpc>> {
        let conn = self.connect()?;
        conn.prepare(
            "SELECT turn_id,target_id,operation,started FROM coordinator_thread_rpc_observations
            WHERE generation=?1 ORDER BY turn_id,target_id,operation",
        )?
        .query_map([generation], |r| {
            Ok(CoordinatorThreadRpc {
                turn_id: r.get(0)?,
                target_id: r.get(1)?,
                operation: r.get(2)?,
                started: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
    }

    /// Merge latent anchors, preserving observations from earlier snapshots.
    pub fn record_coordinator_latent_work(&self, turn: &str, ids: &[String]) -> Result<()> {
        self.connect()?.execute(
            "UPDATE coordinator_history_turns SET latent_work_items_json=(
                SELECT json_group_array(value) FROM (
                    SELECT value FROM json_each(latent_work_items_json)
                    UNION SELECT value FROM json_each(?2))) WHERE turn_uid=?1",
            params![turn, serde_json::to_string(ids)?],
        )?;
        Ok(())
    }

    pub fn coordinator_latent_turns(&self, target: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        conn.prepare(
            "SELECT turn_uid FROM coordinator_history_turns
            WHERE EXISTS(SELECT 1 FROM json_each(latent_work_items_json) WHERE value=?1)
            ORDER BY started_at,turn_uid",
        )?
        .query_map([target], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
    }

    pub fn coordinator_turn_product(&self, turn: &str) -> Result<Option<(String, String)>> {
        self.connect()?
            .query_row(
                "SELECT primary_product_id,product_source FROM coordinator_history_turns
             WHERE turn_uid=?1 AND primary_product_id IS NOT NULL",
                [turn],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Include resolved threads for explicit follow-ups, but never revive a
    /// manually closed thread through background work invalidations.
    pub fn coordinator_thread_candidates(&self, link: &CoordinatorThreadLink) -> Result<Vec<CoordinatorThreadSummary>> {
        let conn = self.connect()?;
        let (link, project) = normalize_link(&conn, link)?;
        let ids = conn
            .prepare(
                "SELECT DISTINCT t.id FROM coordinator_threads t
            JOIN coordinator_thread_links l ON l.thread_id=t.id
            WHERE (l.target_kind=?1 AND l.target_id=?2) OR (l.target_kind='project' AND l.target_id=?3)
            ORDER BY t.created_at,t.id",
            )?
            .query_map(params![link.target_kind.as_str(), link.target_id, project], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .map(|id| read_thread(&conn, id)?.context("linked thread missing"))
            .collect()
    }

    /// Attach links and turns under one write transaction. Existing manual
    /// titles/lifecycle survive; an ambient product is replaced by real work
    /// membership as soon as a linked entity supplies it.
    pub fn reconcile_coordinator_thread(
        &self,
        seed: &CoordinatorThreadSummary,
        turns: &[String],
        tag_source: &str,
        reactivate: bool,
    ) -> Result<CoordinatorThreadSummary> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical: Option<String> = if let Some(project) = &seed.primary_project_id {
            tx.query_row(
                "SELECT id FROM coordinator_threads WHERE primary_project_id=?1
                AND status IN ('active','reported') AND creation_trigger!='manual'",
                [project],
                |r| r.get(0),
            )
            .optional()?
        } else {
            None
        };
        // Replayed stable ids of a merged thread must reach its survivor.
        let id = match canonical {
            Some(id) => id,
            None => canonical_id(&tx, &seed.id)?,
        };
        let mut thread = read_thread(&tx, &id)?.unwrap_or_else(|| seed.clone());
        let mut links = thread.links.clone();
        links.extend(seed.links.clone());
        let mut linked_products = BTreeSet::new();
        for link in &links {
            let (link, _) = normalize_link(&tx, link)?;
            if let Some(product) = link.product_id {
                linked_products.insert(product);
            }
        }
        if thread.product_source == "ambient_selection" && !linked_products.is_empty() {
            thread
                .product_ids
                .retain(|p| p != &thread.primary_product_id || linked_products.contains(p));
            thread.primary_product_id = linked_products.first().expect("nonempty products").clone();
            thread.product_source = "work_item".into();
        }
        thread.product_ids.extend(linked_products);
        thread.links = links;
        if thread.primary_project_id.is_none() {
            thread.primary_project_id = seed.primary_project_id.clone();
        }
        thread.last_activity_at = thread.last_activity_at.max(seed.last_activity_at);
        thread.updated_at = thread.updated_at.max(seed.updated_at);
        let newest_turn: Option<i64> = tx.query_row(
            "SELECT MAX(started_at) FROM coordinator_history_turns WHERE turn_uid IN (SELECT value FROM json_each(?1))
             AND NOT EXISTS(SELECT 1 FROM coordinator_thread_items WHERE thread_id=?2 AND turn_uid=coordinator_history_turns.turn_uid)",
            params![serde_json::to_string(turns)?,thread.id], |r| r.get(0),
        )?;
        if reactivate && newest_turn.is_some_and(|at| at > thread.closed_at.or(thread.reported_at).unwrap_or(0)) {
            thread.status = CoordinatorThreadStatus::Active;
            thread.closed_at = None;
            thread.close_reason = None;
            thread.reported_at = None;
            thread.unrelated_turns_since_report = 0;
        }
        // A link this conversation adds dates from the turn that added it, not
        // from when that turn was reconciled.
        let linked: BTreeSet<String> = tx
            .prepare("SELECT target_id FROM coordinator_thread_links WHERE thread_id=?1")?
            .query_map([&thread.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let turn_started: Option<i64> = tx.query_row(
            "SELECT MAX(started_at) FROM coordinator_history_turns WHERE turn_uid IN (SELECT value FROM json_each(?1))",
            [serde_json::to_string(turns)?],
            |r| r.get(0),
        )?;
        save_thread(&tx, &thread)?;
        if let Some(started) = turn_started {
            tx.execute(
                "UPDATE coordinator_thread_links SET created_at=?3 WHERE thread_id=?1
                 AND target_id NOT IN (SELECT value FROM json_each(?2))",
                params![thread.id, serde_json::to_string(&linked)?, started],
            )?;
        }
        for turn in turns {
            tx.execute(
                "INSERT INTO coordinator_thread_items (thread_id,item_uid,turn_uid,tag_source,created_at)
                SELECT ?1,item_uid,turn_uid,?3,?4 FROM coordinator_history_items WHERE turn_uid=?2
                ON CONFLICT DO NOTHING",
                params![thread.id, turn, tag_source, seed.updated_at],
            )?;
        }
        // A thread re-homed by real work must expose its earlier correspondence
        // in that product's filtered history as well as in its thread list.
        tx.execute(
            "INSERT INTO coordinator_history_turn_products (turn_uid,product_id)
            SELECT DISTINCT i.turn_uid,p.product_id FROM coordinator_thread_items i
            JOIN coordinator_thread_products p ON p.thread_id=i.thread_id WHERE i.thread_id=?1
            ON CONFLICT DO NOTHING",
            [&thread.id],
        )?;
        let saved = read_thread(&tx, &thread.id)?.context("reconciled thread missing")?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn coordinator_turn_threads(&self, turn: &str) -> Result<Vec<CoordinatorThreadSummary>> {
        let conn = self.connect()?;
        let ids = conn
            .prepare(
                // A notice's membership belongs to that item, not to its turn.
                "SELECT DISTINCT thread_id FROM coordinator_thread_items
                 WHERE turn_uid=?1 AND tag_source!='engine_notice' ORDER BY thread_id",
            )?
            .query_map([turn], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .map(|id| read_thread(&conn, id)?.context("tagged thread missing"))
            .collect()
    }

    /// Threads a turn's own work kickoffs tagged. A replay must not mistake
    /// them for threads that existed before those kickoffs.
    pub fn coordinator_turn_kickoff_thread_ids(&self, turn: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        conn.prepare(
            "SELECT DISTINCT thread_id FROM coordinator_thread_items
             WHERE turn_uid=?1 AND tag_source='engine_work_item' ORDER BY thread_id",
        )?
        .query_map([turn], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
    }

    pub fn coordinator_turn_item_ids(&self, turns: &[String]) -> Result<Vec<String>> {
        let conn = self.connect()?;
        conn.prepare("SELECT item_uid FROM coordinator_history_items WHERE turn_uid IN (SELECT value FROM json_each(?1)) ORDER BY item_uid")?
            .query_map([serde_json::to_string(turns)?], |r|r.get(0))?.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
}

/// Whether the thread still has work to wait for. An item that was only filed
/// (never started, not set to start by itself) is none: it must not keep a
/// finished agent's report from being shown. Without topic grouping every
/// non-terminal item counts.
pub(super) fn has_open_work(conn: &Connection, thread_id: &str) -> Result<bool> {
    let ongoing: bool = conn
        .query_row(
            "SELECT creation_trigger='ongoing_effort' FROM coordinator_threads WHERE id=?1",
            [thread_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false);
    if ongoing && super::ongoing::enabled(conn)? {
        return super::lifecycle::has_open_effort(conn, thread_id);
    }
    if per_request_enabled(conn)? && super::requests::is_tracked(conn, thread_id)? {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM coordinator_thread_links l JOIN tasks t ON t.id=l.target_id
            WHERE l.thread_id=?1 AND l.target_kind='work_item' AND t.status NOT IN ('done','archived')
              AND NOT (?2 AND t.status='todo' AND t.autostart=0) AND t.deleted_at IS NULL
            UNION ALL SELECT 1 FROM coordinator_thread_links l JOIN projects p ON p.id=l.target_id
            WHERE l.thread_id=?1 AND l.target_kind='project' AND p.status NOT IN ('done','archived'))",
        params![thread_id, topic_grouping(conn)?],
        |r| r.get(0),
    )
    .map_err(Into::into)
}

/// The `coordinator_thread_topic_grouping` kill switch, as the engine mirrors it
/// into `metadata`. On unless explicitly disabled.
fn topic_grouping(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// A thread reported by one agent or item is running again as soon as another
/// one is, and that one gets its own report.
pub(super) fn resume_if_running(conn: &Connection, thread_id: &str) -> Result<()> {
    if !topic_grouping(conn)? {
        return Ok(());
    }
    let per_request = per_request_enabled(conn)?;
    conn.execute(
        "UPDATE coordinator_threads SET status='active',reported_at=NULL,unrelated_turns_since_report=0
         WHERE id=?1 AND status='reported' AND (
            EXISTS(SELECT 1 FROM coordinator_thread_agent_activity WHERE thread_id=?1 AND status_line!='')
            OR ((NOT ?2 OR NOT EXISTS(SELECT 1 FROM coordinator_thread_requests WHERE thread_id=?1))
                AND EXISTS(SELECT 1 FROM coordinator_thread_links l JOIN tasks t ON t.id=l.target_id
                    WHERE l.thread_id=?1 AND l.target_kind='work_item' AND t.status='active'
                      AND t.deleted_at IS NULL)))",
        rusqlite::params![thread_id, per_request],
    )?;
    Ok(())
}

pub(super) fn per_request_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!matches!(value.as_deref().map(str::trim), Some("false" | "0" | "off")))
}

#[path = "coordinator_thread_notices.rs"]
mod notices;

#[path = "coordinator_thread_agents.rs"]
mod agents;
pub use agents::CoordinatorThreadAgentEvidence;
