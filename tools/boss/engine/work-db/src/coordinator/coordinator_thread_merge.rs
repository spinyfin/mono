//! Combining open threads that turned out to be one topic. The policy that
//! decides which threads belong together lives in the thread reconciler; this
//! module supplies its structural evidence and performs the merge atomically.
use super::*;
use std::collections::BTreeMap;

pub(crate) const MIGRATION_ID: &str = "20261223_1049_coordinator_thread_aliases";

/// A retired id keeps resolving to the thread that absorbed it, so replayed
/// history and clients holding the old id cannot bring the duplicate back.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_thread_aliases (
            retired_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS idx_coord_thread_aliases_thread
            ON coordinator_thread_aliases(thread_id);",
    )?;
    Ok(())
}

/// The surviving id of a merged thread, or `id` itself.
pub(super) fn canonical_id(conn: &Connection, id: &str) -> Result<String> {
    let survivor = conn
        .query_row(
            "SELECT thread_id FROM coordinator_thread_aliases WHERE retired_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(survivor.unwrap_or_else(|| id.to_owned()))
}

/// One turn's membership in a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorThreadTurn {
    pub turn_uid: String,
    pub tag_sources: BTreeSet<String>,
    /// The turn's own background agent or work kickoff opened the thread.
    pub opened: bool,
}

/// Recorded facts about an open thread that can show it duplicates another.
#[derive(Debug, Clone)]
pub struct CoordinatorThreadEvidence {
    pub thread: CoordinatorThreadSummary,
    /// The single work item the thread was opened with. Items a conversation
    /// picked up later are not its main subject.
    pub main_work_item: Option<String>,
    /// Subagent link ids the thread was opened for.
    pub opening_agents: BTreeSet<String>,
    /// Only turns that at least one other open thread also holds.
    pub shared_turns: Vec<CoordinatorThreadTurn>,
}

#[derive(Debug, Clone)]
pub struct CoordinatorThreadMerge {
    pub thread: CoordinatorThreadSummary,
    pub retired_id: String,
    /// Every history item whose thread tags changed.
    pub item_uids: Vec<String>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn coordinator_thread_evidence(&self) -> Result<Vec<CoordinatorThreadEvidence>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let ids = tx
            .prepare("SELECT id FROM coordinator_threads WHERE status IN ('active','reported') ORDER BY created_at,id")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut shared = std::collections::HashMap::<String, Vec<CoordinatorThreadTurn>>::new();
        {
            let mut stmt = tx.prepare(
                "WITH membership AS (
                    SELECT DISTINCT i.thread_id,i.turn_uid,i.tag_source FROM coordinator_thread_items i
                    JOIN coordinator_threads t ON t.id=i.thread_id
                    WHERE t.status IN ('active','reported') AND i.tag_source!='engine_notice'
                 ), shared AS (
                    SELECT turn_uid FROM membership GROUP BY turn_uid HAVING COUNT(DISTINCT thread_id)>1
                 )
                 SELECT m.thread_id,m.turn_uid,m.tag_source,
                    COALESCE(h.started_at=t.created_at AND (
                        (t.creation_trigger='subagent' AND m.tag_source='engine_subagent') OR
                        (t.creation_trigger='work_item' AND m.tag_source='engine_work_item')),0)
                 FROM membership m JOIN shared s USING(turn_uid)
                 JOIN coordinator_threads t ON t.id=m.thread_id
                 JOIN coordinator_history_turns h ON h.turn_uid=m.turn_uid
                 ORDER BY m.thread_id,m.turn_uid,m.tag_source",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let (turn_uid, source, opened) = (row.get::<_, String>(1)?, row.get(2)?, row.get::<_, bool>(3)?);
                let turns = shared.entry(row.get(0)?).or_default();
                if let Some(turn) = turns.last_mut().filter(|turn| turn.turn_uid == turn_uid) {
                    turn.tag_sources.insert(source);
                    turn.opened |= opened;
                } else {
                    turns.push(CoordinatorThreadTurn {
                        turn_uid,
                        tag_sources: BTreeSet::from([source]),
                        opened,
                    });
                }
            }
        }
        ids.iter()
            .map(|id| {
                let thread = read_thread(&tx, id)?.context("open thread missing")?;
                Ok(CoordinatorThreadEvidence {
                    main_work_item: main_work_item(&tx, &thread)?,
                    opening_agents: opening_agents(&tx, &thread)?,
                    shared_turns: shared.remove(id).unwrap_or_default(),
                    thread,
                })
            })
            .collect()
    }

    /// Threads this turn's own agent or work kickoff opened, open ones only.
    pub fn coordinator_threads_opened_by_turn(&self, turn: &str) -> Result<Vec<CoordinatorThreadSummary>> {
        let conn = self.connect()?;
        let ids = conn
            .prepare(
                "SELECT DISTINCT t.id FROM coordinator_thread_items i
                 JOIN coordinator_threads t ON t.id=i.thread_id
                 JOIN coordinator_history_turns h ON h.turn_uid=i.turn_uid
                 WHERE i.turn_uid=?1 AND h.started_at=t.created_at
                    AND (t.status IN ('active','reported') OR (t.status='resolved' AND t.creation_trigger='work_item')) AND (
                    (t.creation_trigger='subagent' AND i.tag_source='engine_subagent') OR
                    (t.creation_trigger='work_item' AND i.tag_source='engine_work_item'))
                 ORDER BY t.id",
            )?
            .query_map([turn], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .map(|id| read_thread(&conn, id)?.context("opened thread missing"))
            .collect()
    }

    /// Open threads the turn belongs to as conversation or through its own
    /// agents. A thread that only claimed the turn because one of the items it
    /// filed was named later says nothing about the turn's other items.
    pub fn coordinator_turn_topic_threads(&self, turn: &str) -> Result<Vec<CoordinatorThreadSummary>> {
        let conn = self.connect()?;
        let ids = conn
            .prepare(
                "SELECT DISTINCT t.id FROM coordinator_thread_items i JOIN coordinator_threads t ON t.id=i.thread_id
                 WHERE i.turn_uid=?1 AND t.status IN ('active','reported')
                 AND i.tag_source IN ('utility_followup','active_filter','engine_subagent') ORDER BY t.id",
            )?
            .query_map([turn], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .map(|id| read_thread(&conn, id)?.context("topic thread missing"))
            .collect()
    }

    /// Work items the turn filed that opened no thread of their own.
    pub fn coordinator_turn_latent_work(&self, turn: &str) -> Result<Vec<String>> {
        self.connect()?
            .prepare(
                "SELECT j.value FROM coordinator_history_turns h, json_each(h.latent_work_items_json) j
                 WHERE h.turn_uid=?1 ORDER BY j.key",
            )?
            .query_map([turn], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()
            .map_err(Into::into)
    }

    /// The thread each merged-away id now resolves to. Ids that were never
    /// merged are left out.
    pub fn coordinator_thread_survivors(&self, retired: &[String]) -> Result<BTreeMap<String, String>> {
        let conn = self.connect()?;
        let mut survivors = BTreeMap::new();
        for id in retired {
            let survivor = canonical_id(&conn, id)?;
            if &survivor != id {
                survivors.insert(id.clone(), survivor);
            }
        }
        Ok(survivors)
    }

    /// Fold `retired` into `survivor`. Messages, links, products, notices and
    /// unread state all carry over. `None` when the pair may not be combined:
    /// either is no longer open, they share no product, they are the homes of
    /// different projects, or the retired one was created by hand.
    pub fn merge_coordinator_threads(
        &self,
        survivor: &str,
        retired: &str,
        now_ms: i64,
    ) -> Result<Option<CoordinatorThreadMerge>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let merged = merge_threads(&tx, survivor, retired, now_ms)?;
        tx.commit()?;
        Ok(merged)
    }
}

pub(super) fn merge_threads(
    tx: &Connection,
    survivor: &str,
    retired: &str,
    now_ms: i64,
) -> Result<Option<CoordinatorThreadMerge>> {
    let (survivor, retired) = (canonical_id(tx, survivor)?, canonical_id(tx, retired)?);
    let (Some(keep), Some(gone)) = (read_thread(tx, &survivor)?, read_thread(tx, &retired)?) else {
        return Ok(None);
    };
    let open = |t: &CoordinatorThreadSummary| {
        matches!(
            t.status,
            CoordinatorThreadStatus::Active | CoordinatorThreadStatus::Reported
        )
    };
    let separate_projects = matches!(
        (&keep.primary_project_id, &gone.primary_project_id),
        (Some(a), Some(b)) if a != b
    );
    if survivor == retired
            || !open(&keep)
            // A turn's own filing thread is resolved at birth; it may still
            // turn out to be part of this conversation.
            || !(open(&gone)
                || (gone.status == CoordinatorThreadStatus::Resolved
                    && gone.creation_trigger == CoordinatorThreadCreationTrigger::WorkItem))
            || separate_projects
            || gone.creation_trigger == CoordinatorThreadCreationTrigger::Manual
            || !keep.product_ids.iter().any(|p| gone.product_ids.contains(p))
    {
        return Ok(None);
    }

    let item_uids = tx
        .prepare("SELECT item_uid FROM coordinator_thread_items WHERE thread_id=?1 ORDER BY item_uid")?
        .query_map([&retired], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let ids = params![survivor, retired];
    tx.execute(
        "INSERT INTO coordinator_thread_items (thread_id,item_uid,turn_uid,tag_source,created_at)
             SELECT ?1,item_uid,turn_uid,tag_source,created_at FROM coordinator_thread_items WHERE thread_id=?2
             ON CONFLICT DO NOTHING",
        ids,
    )?;
    tx.execute(
        "INSERT INTO coordinator_thread_links (thread_id,target_kind,target_id,product_id,created_at,derived)
             SELECT ?1,target_kind,target_id,product_id,created_at,derived FROM coordinator_thread_links
             WHERE thread_id=?2
             ON CONFLICT(thread_id,target_kind,target_id) DO UPDATE SET
                created_at=MIN(created_at,excluded.created_at), derived=MIN(derived,excluded.derived)",
        ids,
    )?;
    tx.execute(
        "INSERT INTO coordinator_thread_products (thread_id,product_id,added_at)
             SELECT ?1,product_id,added_at FROM coordinator_thread_products WHERE thread_id=?2
             ON CONFLICT DO NOTHING",
        ids,
    )?;
    // Two captions cannot be added up here; the next chat pass recounts.
    tx.execute(
        "INSERT INTO coordinator_thread_agent_activity (thread_id,status_line)
             SELECT ?1,status_line FROM coordinator_thread_agent_activity WHERE thread_id=?2
             ON CONFLICT(thread_id) DO UPDATE SET status_line=CASE
                WHEN status_line='' THEN excluded.status_line
                WHEN excluded.status_line='' THEN status_line ELSE 'Several agents running' END",
        ids,
    )?;
    tx.execute(
        "UPDATE coordinator_thread_notices SET thread_ids=(
                SELECT json_group_array(member) FROM (
                    SELECT CASE WHEN value=?2 THEN ?1 ELSE value END AS member, MIN(key) AS position
                    FROM json_each(thread_ids) GROUP BY member ORDER BY position))
             WHERE EXISTS(SELECT 1 FROM json_each(thread_ids) WHERE value=?2)",
        ids,
    )?;
    tx.execute(
        "UPDATE coordinator_thread_aliases SET thread_id=?1 WHERE thread_id=?2",
        ids,
    )?;
    // A status set by hand carries over; the survivor's own one wins.
    tx.execute(
        "UPDATE coordinator_threads
             SET manual_status_line=(SELECT manual_status_line FROM coordinator_threads WHERE id=?2)
             WHERE id=?1 AND manual_status_line IS NULL",
        ids,
    )?;
    tx.execute(
        "UPDATE coordinator_threads SET reopened_at=NULLIF(MAX(COALESCE(reopened_at,0),
                 COALESCE((SELECT reopened_at FROM coordinator_threads WHERE id=?2),0)),0)
             WHERE id=?1",
        ids,
    )?;
    requests::merge_requests(tx, &survivor, &retired, open(&gone))?;
    tx.execute(
        "INSERT INTO coordinator_effort_removals(thread_id,kind,target_id)
            SELECT ?1,kind,target_id FROM coordinator_effort_removals WHERE thread_id=?2 ON CONFLICT DO NOTHING",
        ids,
    )?;
    tx.execute(
        "INSERT INTO coordinator_effort_backfilled_links(thread_id,target_kind,target_id)
            SELECT ?1,target_kind,target_id FROM coordinator_effort_backfilled_links WHERE thread_id=?2
            ON CONFLICT DO NOTHING",
        ids,
    )?;
    // Before the survivor takes over the project: only one open thread may own it.
    tx.execute("DELETE FROM coordinator_threads WHERE id=?1", [&retired])?;
    tx.execute(
        "INSERT INTO coordinator_thread_aliases (retired_id,thread_id) VALUES (?2,?1)",
        ids,
    )?;

    let mut thread = combined(&keep, &gone, now_ms);
    thread.pending_notice_text = tx
        .query_row(
            "SELECT text FROM coordinator_thread_notices n WHERE n.item_uid IS NULL
                 AND EXISTS(SELECT 1 FROM json_each(n.thread_ids) WHERE value=?1) ORDER BY created_at,id LIMIT 1",
            [&survivor],
            |r| r.get(0),
        )
        .optional()?;
    let live: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_thread_agent_activity WHERE thread_id=?1 AND status_line!='')",
        [&survivor],
        |r| r.get(0),
    )?;
    if live || reconciliation::has_open_work(tx, &survivor)? {
        thread.status = CoordinatorThreadStatus::Active;
    }
    if thread.status == CoordinatorThreadStatus::Active {
        thread.reported_at = None;
        thread.unrelated_turns_since_report = 0;
    }
    let stored = read_thread(tx, &survivor)?.context("surviving thread missing")?;
    thread.product_ids = stored.product_ids;
    thread.links = stored.links;
    tx.execute(
        "UPDATE coordinator_threads SET created_at=?2 WHERE id=?1",
        params![survivor, thread.created_at],
    )?;
    let thread = save_thread(tx, &thread)?;
    // Written directly: `save_thread` keeps the stored line under a manual
    // override, which would hide the override just carried over.
    tx.execute(
        "UPDATE coordinator_threads SET status_line=?2 WHERE id=?1",
        params![survivor, status::project(tx, &thread)?],
    )?;
    let thread = read_thread(tx, &survivor)?.context("surviving thread missing")?;
    tx.execute(
        "INSERT INTO coordinator_history_turn_products (turn_uid,product_id)
             SELECT DISTINCT i.turn_uid,p.product_id FROM coordinator_thread_items i
             JOIN coordinator_thread_products p ON p.thread_id=i.thread_id WHERE i.thread_id=?1
             ON CONFLICT DO NOTHING",
        [&survivor],
    )?;
    Ok(Some(CoordinatorThreadMerge {
        thread,
        retired_id: retired,
        item_uids,
    }))
}

pub(super) fn is_unread(thread: &CoordinatorThreadSummary) -> bool {
    thread.status == CoordinatorThreadStatus::Reported
        && match (thread.last_seen_at, thread.reported_at) {
            (Some(seen), Some(reported)) => seen < reported,
            (seen, _) => seen.is_none(),
        }
}

/// Scalar fields of the combined thread. The caller still turns it active when
/// any of its work is unfinished.
fn combined(keep: &CoordinatorThreadSummary, gone: &CoordinatorThreadSummary, now_ms: i64) -> CoordinatorThreadSummary {
    let mut thread = keep.clone();
    // A thread keeps the name it was already shown with. A retired manual name
    // overrides a non-manual survivor, and a retired settled name replaces an
    // unsettled `seed` survivor so merging never hides a shown conversation or
    // later renames it.
    if (gone.title_source == "manual" && keep.title_source != "manual")
        || (keep.title_source == "seed" && gone.title_source != "seed")
    {
        thread.title = gone.title.clone();
        thread.title_source = gone.title_source.clone();
    }
    if keep.product_source == "ambient_selection" && gone.product_source != "ambient_selection" {
        thread.primary_product_id = gone.primary_product_id.clone();
        thread.product_source = gone.product_source.clone();
    }
    if thread.primary_project_id.is_none() {
        thread.primary_project_id = gone.primary_project_id.clone();
    }
    thread.created_at = keep.created_at.min(gone.created_at);
    thread.updated_at = keep.updated_at.max(gone.updated_at).max(now_ms);
    thread.last_activity_at = keep.last_activity_at.max(gone.last_activity_at);

    let pair = [keep, gone];
    let reported = |t: &&CoordinatorThreadSummary| t.status == CoordinatorThreadStatus::Reported;
    let unread = pair.into_iter().filter(|t| is_unread(t)).collect::<Vec<_>>();
    let reported_at = pair.into_iter().filter(reported).filter_map(|t| t.reported_at).max();
    let active_since = pair
        .into_iter()
        .filter(|t| !reported(t))
        .map(|t| t.last_activity_at)
        .max();
    // An older report that was already read does not finish a conversation that
    // has moved on since; an unread one must stay visible.
    let is_report =
        reported_at.is_some_and(|at| !unread.is_empty() || active_since.is_none_or(|activity| activity <= at));
    thread.status = if is_report {
        CoordinatorThreadStatus::Reported
    } else {
        CoordinatorThreadStatus::Active
    };
    thread.reported_at = reported_at;
    thread.unrelated_turns_since_report = pair
        .into_iter()
        .filter(reported)
        .map(|t| t.unrelated_turns_since_report)
        .min()
        .unwrap_or(0);
    thread.last_seen_at = if unread.is_empty() {
        keep.last_seen_at.max(gone.last_seen_at)
    } else {
        // `None` sorts first, so a never-opened report stays never opened.
        unread.iter().map(|t| t.last_seen_at).min().flatten()
    };
    thread
}

fn main_work_item(conn: &Connection, thread: &CoordinatorThreadSummary) -> Result<Option<String>> {
    let items = conn
        .prepare(
            "SELECT target_id,created_at FROM coordinator_thread_links
             WHERE thread_id=?1 AND target_kind='work_item' ORDER BY created_at,target_id LIMIT 2",
        )?
        .query_map([&thread.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (item, linked_at) = match items.as_slice() {
        [only] => only,
        [first, second] if first.1 < second.1 => first,
        _ => return Ok(None),
    };
    let opened_with = match thread.creation_trigger {
        CoordinatorThreadCreationTrigger::WorkItem => true,
        CoordinatorThreadCreationTrigger::Followup => {
            let opener = thread.id.strip_prefix("thr_followup_").unwrap_or_default();
            opener == item
                || conn
                    .query_row(
                        "SELECT started_at FROM coordinator_history_turns WHERE turn_uid=?1",
                        [opener],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                    .is_some_and(|started| *linked_at <= started)
        }
        _ => false,
    };
    Ok(opened_with.then(|| item.clone()))
}

fn opening_agents(conn: &Connection, thread: &CoordinatorThreadSummary) -> Result<BTreeSet<String>> {
    if thread.creation_trigger != CoordinatorThreadCreationTrigger::Subagent {
        return Ok(BTreeSet::new());
    }
    conn.prepare(
        "SELECT target_id FROM coordinator_thread_links
         WHERE thread_id=?1 AND target_kind='subagent' AND created_at<=?2",
    )?
    .query_map(params![thread.id, thread.created_at], |r| r.get(0))?
    .collect::<rusqlite::Result<_>>()
    .map_err(Into::into)
}
