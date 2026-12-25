//! Trigger 3: sustained coordination on an ongoing project or technical
//! effort. Deterministic promotion scans perpetual history for the project
//! lineage; the semantic classifier handles pre-project topics separately.
//!
//! Everything here is idempotent. Promotion reuses the canonical open thread
//! for a primary project, and backfill inserts `engine_backfill` tags without
//! replacing membership a turn already had.

use super::*;
use std::collections::{BTreeSet, HashMap};

const THIRTY_MINUTES_MS: i64 = 30 * 60 * 1000;

/// One thread created or upgraded by deterministic promotion, together with
/// the history rows that now carry it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorOngoingEffortPromotion {
    pub thread: CoordinatorThreadSummary,
    pub turn_uids: Vec<String>,
    pub item_uids: Vec<String>,
}

#[path = "coordinator_effort_evidence.rs"]
mod evidence;
use evidence::{EffortTurn, ProjectIndex, load_turns, project_turns, referenced_projects, substantive_for};

pub(super) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [boss_feature_flags::COORDINATOR_ONGOING_EFFORT_THREADS_FLAG],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_effort_removals (
        thread_id TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
        kind TEXT NOT NULL, target_id TEXT NOT NULL, PRIMARY KEY(thread_id,kind,target_id));
        CREATE TABLE IF NOT EXISTS coordinator_effort_backfilled_links (
        thread_id TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
        target_kind TEXT NOT NULL, target_id TEXT NOT NULL, PRIMARY KEY(thread_id,target_kind,target_id))",
    )?;
    Ok(())
}

pub(super) fn record_removal(conn: &Connection, thread: &str, kind: &str, target: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO coordinator_effort_removals(thread_id,kind,target_id) VALUES (?1,?2,?3)
        ON CONFLICT DO NOTHING",
        params![thread, kind, target],
    )?;
    Ok(())
}

fn effort_projects(
    tx: &Connection,
    index: &ProjectIndex,
    thread: &CoordinatorThreadSummary,
) -> Result<BTreeSet<String>> {
    let mut projects = BTreeSet::new();
    if let Some(project) = &thread.primary_project_id {
        projects.insert(project.clone());
    }
    for link in &thread.links {
        match link.target_kind {
            CoordinatorThreadLinkKind::Project => {
                projects.insert(link.target_id.clone());
            }
            CoordinatorThreadLinkKind::WorkItem => {
                if let Some(project) = index.task_project.get(&link.target_id) {
                    projects.insert(project.clone());
                }
            }
            CoordinatorThreadLinkKind::Subagent => {}
        }
    }
    let mut removed =
        tx.prepare("SELECT target_id FROM coordinator_effort_removals WHERE thread_id=?1 AND kind='project'")?;
    for id in removed.query_map([&thread.id], |r| r.get::<_, String>(0))? {
        projects.remove(&id?);
    }
    Ok(projects)
}

fn entity_set(tx: &Connection, index: &ProjectIndex, thread: &CoordinatorThreadSummary) -> Result<BTreeSet<String>> {
    let projects = effort_projects(tx, index, thread)?;
    let mut entities = BTreeSet::new();
    for project in projects {
        entities.insert(format!("project:{project}"));
        for task in index.tasks_by_project.get(&project).into_iter().flatten() {
            entities.insert(format!("task:{task}"));
        }
    }
    for link in &thread.links {
        if link.target_kind != CoordinatorThreadLinkKind::WorkItem {
            continue;
        }
        entities.insert(format!("task:{}", link.target_id));
        for revision in crate::chain_helpers::collect_chain_revision_ids(tx, &link.target_id)? {
            entities.insert(format!("task:{revision}"));
        }
    }
    Ok(entities)
}

fn fts_turns(tx: &Connection, terms: &[String]) -> Result<BTreeSet<String>> {
    let mut turns = BTreeSet::new();
    for term in terms {
        if term.trim().is_empty() {
            continue;
        }
        let escaped = term.replace('"', "\"\"");
        let query = format!("\"{escaped}\"");
        let mut stmt =
            tx.prepare("SELECT DISTINCT turn_uid FROM coordinator_history_fts WHERE coordinator_history_fts MATCH ?1")?;
        for row in stmt.query_map([query], |r| r.get::<_, String>(0))? {
            turns.insert(row?);
        }
    }
    Ok(turns)
}

fn backfill_turns(
    tx: &Connection,
    index: &ProjectIndex,
    thread: &CoordinatorThreadSummary,
    extra_turn_uids: &[String],
) -> Result<Vec<String>> {
    let entities = entity_set(tx, index, thread)?;
    let mut turns = BTreeSet::new();
    if !entities.is_empty() {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT h.turn_uid FROM coordinator_history_turns h
             WHERE EXISTS (
                 SELECT 1 FROM json_each(h.referenced_entities_json) j
                 WHERE j.value IN (SELECT value FROM json_each(?1))
             )",
        )?;
        for row in stmt.query_map([serde_json::to_string(&entities)?], |r| r.get::<_, String>(0))? {
            turns.insert(row?);
        }
    }
    let projects = effort_projects(tx, index, thread)?;
    for project in projects {
        let scoped = project_turns(tx, index, &project)?;
        for turn in load_turns(tx, index, &scoped)? {
            if referenced_projects(&turn, index).contains(&project) || turn.targeted_projects.contains(&project) {
                turns.insert(turn.turn_uid);
            }
        }
        let fts = fts_turns(tx, &index.fts_terms(&project))?;
        let mut stmt = tx.prepare(
            "SELECT turn_uid FROM coordinator_history_turn_products
            WHERE product_id=?1 AND turn_uid IN (SELECT value FROM json_each(?2))",
        )?;
        for row in stmt.query_map(
            params![
                index.projects.get(&project).map(|info| &info.product_id),
                serde_json::to_string(&fts)?
            ],
            |r| r.get::<_, String>(0),
        )? {
            turns.insert(row?);
        }
    }
    turns.extend(extra_turn_uids.iter().cloned());
    // Topic anchors are exact owner phrases, never bare keywords or themes.
    // Search perpetual history as well as the classifier's bounded lookback.
    for anchor in load_turns(tx, index, &extra_turn_uids.iter().cloned().collect())? {
        let phrase = anchor.owner_excerpt.trim();
        let words: BTreeSet<String> = phrase
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| word.chars().count() >= 4)
            .map(str::to_lowercase)
            .filter(|word| {
                !matches!(
                    word.as_str(),
                    "please"
                        | "what"
                        | "status"
                        | "ahead"
                        | "thanks"
                        | "thank"
                        | "this"
                        | "that"
                        | "with"
                        | "have"
                        | "more"
                        | "continue"
                        | "going"
                )
            })
            .collect();
        if phrase.chars().count() < 16 || words.len() < 3 {
            continue;
        }
        let mut stmt = tx.prepare(
            "SELECT h.turn_uid FROM coordinator_history_turns h
             WHERE trim(h.owner_excerpt)=?1 AND EXISTS (
                 SELECT 1 FROM coordinator_history_turn_products p WHERE p.turn_uid=h.turn_uid
                 AND p.product_id IN (SELECT value FROM json_each(?2))) LIMIT 6",
        )?;
        let matches = stmt
            .query_map(params![phrase, serde_json::to_string(&thread.product_ids)?], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if matches.len() <= 5 {
            turns.extend(matches);
        }
    }
    turns.retain(|turn| {
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_history_turn_products p
                WHERE p.turn_uid=?1 AND p.product_id IN (SELECT value FROM json_each(?2)))",
            params![turn, serde_json::to_string(&thread.product_ids).unwrap_or_default()],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
    });
    Ok(turns.into_iter().collect())
}

fn tag_backfill(tx: &Connection, thread_id: &str, turns: &[String], now_ms: i64) -> Result<Vec<String>> {
    for turn in turns {
        tx.execute(
            "INSERT INTO coordinator_thread_items (thread_id,item_uid,turn_uid,tag_source,created_at)
             SELECT ?1,item_uid,turn_uid,'engine_backfill',?3 FROM coordinator_history_items
             WHERE turn_uid=?2 AND NOT EXISTS(SELECT 1 FROM coordinator_effort_removals r
                 WHERE r.thread_id=?1 AND ((r.kind='turn' AND r.target_id=?2)
                    OR (r.kind='item' AND r.target_id=coordinator_history_items.item_uid)))
             ON CONFLICT(thread_id,item_uid) DO NOTHING",
            params![thread_id, turn, now_ms],
        )?;
    }
    Ok(turns.to_vec())
}

/// A terminal effort or explicit primary unlink is a durable owner decision.
fn project_promotion_suppressed(tx: &Connection, project_id: &str) -> Result<bool> {
    Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_threads t WHERE t.creation_trigger='ongoing_effort'
            AND t.status IN ('closed','resolved','expired') AND (t.primary_project_id=?1 OR (t.primary_project_id IS NULL AND EXISTS(
                SELECT 1 FROM coordinator_thread_links l WHERE l.thread_id=t.id
                AND l.target_kind='project' AND l.target_id=?1 AND l.derived=0)
                AND (SELECT COUNT(*) FROM coordinator_thread_links l WHERE l.thread_id=t.id AND l.target_kind='project')=1))
         UNION ALL SELECT 1 FROM coordinator_effort_removals WHERE kind='primary_project' AND target_id=?1)",
            [project_id],
            |r| r.get::<_, bool>(0),
        )?)
}

fn promote_project(
    tx: &Connection,
    project_id: &str,
    index: &ProjectIndex,
    turns: &[EffortTurn],
    backfill: &[String],
    now_ms: i64,
) -> Result<Option<CoordinatorOngoingEffortPromotion>> {
    if !enabled(tx)? {
        return Ok(None);
    }
    let existing = tx
        .query_row(
            "SELECT t.id FROM coordinator_threads t
             JOIN coordinator_thread_links l ON l.thread_id=t.id
             WHERE t.status IN ('active','reported') AND t.creation_trigger!='manual'
               AND l.target_kind='project' AND l.target_id=?1
               AND (t.primary_project_id=?1 OR (t.primary_project_id IS NULL AND l.derived=0
                    AND (t.creation_trigger!='ongoing_effort' OR (SELECT COUNT(*)
                        FROM coordinator_thread_links p WHERE p.thread_id=t.id AND p.target_kind='project')=1)))
             ORDER BY (t.primary_project_id=?1) DESC, t.created_at, t.id LIMIT 1",
            [project_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let ongoing = existing
        .as_deref()
        .map(|id| read_thread(tx, id))
        .transpose()?
        .flatten()
        .is_some_and(|thread| thread.creation_trigger == CoordinatorThreadCreationTrigger::OngoingEffort);
    if !ongoing && project_promotion_suppressed(tx, project_id)? {
        return Ok(None);
    }
    let substantive: Vec<&EffortTurn> = turns
        .iter()
        .filter(|turn| substantive_for(turn, project_id, index))
        .collect();
    if substantive.is_empty() || (!ongoing && substantive.len() < 3) {
        return Ok(None);
    }
    let earliest = substantive.iter().map(|turn| turn.started_at).min().unwrap_or(now_ms);
    let latest = substantive.iter().map(|turn| turn.started_at).max().unwrap_or(now_ms);
    let sessions: BTreeSet<&str> = substantive.iter().map(|turn| turn.session_id.as_str()).collect();
    if !ongoing && latest.saturating_sub(earliest) < THIRTY_MINUTES_MS && sessions.len() < 2 {
        return Ok(None);
    }
    let Some((product_id, project_name)) = tx
        .query_row("SELECT product_id, name FROM projects WHERE id=?1", [project_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let id = match existing {
        Some(id) => id,
        None => {
            let base = format!("thr_ongoing_{project_id}");
            if read_thread(tx, &base)?.is_some() {
                format!("{base}_{earliest}")
            } else {
                base
            }
        }
    };
    let mut thread = read_thread(tx, &id)?.unwrap_or_else(|| {
        CoordinatorThreadSummary::builder()
            .id(&id)
            .primary_product_id(&product_id)
            .product_source("work_item")
            .title(if project_name.trim().is_empty() {
                "Ongoing effort".to_owned()
            } else {
                project_name.clone()
            })
            .title_source("work_item")
            .creation_trigger(CoordinatorThreadCreationTrigger::OngoingEffort)
            .created_at(earliest)
            .updated_at(now_ms)
            .last_activity_at(latest)
            .build()
    });
    let already_ongoing = thread.creation_trigger == CoordinatorThreadCreationTrigger::OngoingEffort
        && thread.primary_project_id.is_some();
    let previous_activity = thread.last_activity_at;
    if already_ongoing && latest <= previous_activity {
        return Ok(None);
    }
    thread.creation_trigger = CoordinatorThreadCreationTrigger::OngoingEffort;
    thread.primary_project_id = Some(project_id.to_owned());
    thread.created_at = thread.created_at.min(earliest);
    thread.updated_at = now_ms;
    thread.last_activity_at = thread.last_activity_at.max(latest);
    if !thread
        .links
        .iter()
        .any(|link| link.target_kind == CoordinatorThreadLinkKind::Project && link.target_id == project_id)
    {
        thread.links.push(CoordinatorThreadLink {
            target_kind: CoordinatorThreadLinkKind::Project,
            target_id: project_id.to_owned(),
            product_id: Some(product_id),
        });
    }
    let mut saved = save_thread(tx, &thread)?;
    let line = super::status::project(tx, &saved)?;
    tx.execute(
        "UPDATE coordinator_threads SET status_line=?2 WHERE id=?1",
        params![saved.id, line],
    )?;
    saved = read_thread(tx, &saved.id)?.context("promoted thread missing")?;
    let turns = if already_ongoing {
        substantive
            .iter()
            .filter(|turn| turn.started_at > previous_activity)
            .map(|turn| turn.turn_uid.clone())
            .collect()
    } else {
        backfill.to_vec()
    };
    tag_backfill(tx, &saved.id, &turns, now_ms)?;
    remember_backfilled_links(tx, &saved.id)?;
    let item_uids = tx
        .prepare(
            "SELECT item_uid FROM coordinator_history_items
             WHERE turn_uid IN (SELECT value FROM json_each(?1)) ORDER BY item_uid",
        )?
        .query_map([serde_json::to_string(&turns)?], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(CoordinatorOngoingEffortPromotion {
        thread: saved,
        turn_uids: turns,
        item_uids,
    }))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Reconcile all projects for maintenance and tests. The live archive path
    /// uses `promote_ongoing_effort_turns` with changed turns only.
    pub fn promote_ongoing_effort_threads(&self, now_ms: i64) -> Result<Vec<CoordinatorOngoingEffortPromotion>> {
        let conn = self.connect()?;
        let ids = conn
            .prepare("SELECT turn_uid FROM coordinator_history_turns")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        drop(conn);
        self.promote_ongoing_effort_turns(&ids, now_ms)
    }

    /// Read only the changed turns and their candidate projects' lineage before
    /// beginning the write transaction. Promotion rechecks ownership at apply.
    pub fn promote_ongoing_effort_turns(
        &self,
        turn_uids: &[String],
        now_ms: i64,
    ) -> Result<Vec<CoordinatorOngoingEffortPromotion>> {
        if turn_uids.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.connect()?;
        if !enabled(&conn)? {
            return Ok(Vec::new());
        }
        let index = ProjectIndex::load(&conn)?;
        let only = turn_uids.iter().cloned().collect();
        let candidates: BTreeSet<String> = load_turns(&conn, &index, &only)?
            .iter()
            .flat_map(|turn| {
                referenced_projects(turn, &index)
                    .into_iter()
                    .chain(turn.targeted_projects.iter().cloned())
            })
            .collect();
        let mut evidence = Vec::new();
        for project in candidates {
            let promoted: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM coordinator_threads
                WHERE primary_project_id=?1 AND creation_trigger='ongoing_effort')",
                [&project],
                |r| r.get(0),
            )?;
            let ids = if promoted {
                only.clone()
            } else {
                project_turns(&conn, &index, &project)?
            };
            let turns = load_turns(&conn, &index, &ids)?;
            let seed = CoordinatorThreadSummary::builder()
                .id("effort_evidence")
                .creation_trigger(CoordinatorThreadCreationTrigger::OngoingEffort)
                .primary_product_id(&index.projects[&project].product_id)
                .product_ids(vec![index.projects[&project].product_id.clone()])
                .product_source("work_item")
                .title("Effort")
                .title_source("work_item")
                .primary_project_id(&project)
                .created_at(now_ms)
                .updated_at(now_ms)
                .last_activity_at(now_ms)
                .build();
            let backfill = if promoted {
                Vec::new()
            } else {
                backfill_turns(&conn, &index, &seed, &[])?
            };
            evidence.push((project, turns, backfill));
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut promotions = Vec::new();
        for (project, turns, backfill) in evidence {
            if let Some(promotion) = promote_project(&tx, &project, &index, &turns, &backfill, now_ms)? {
                promotions.push(promotion);
            }
        }
        tx.commit()?;
        Ok(promotions)
    }

    /// Attach every earlier turn that references the thread's projects,
    /// child tasks, PRs, or design doc (plus FTS-only legacy transcript
    /// matches and any classifier-selected `extra_turn_uids`). Returns all
    /// matched turns. Existing tags and their sources are preserved.
    pub fn backfill_coordinator_thread_effort(
        &self,
        thread_id: &str,
        extra_turn_uids: &[String],
        now_ms: i64,
    ) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let thread_id = canonical_id(&conn, thread_id)?;
        let thread = read_thread(&conn, &thread_id)?.context("unknown thread")?;
        if !enabled(&conn)?
            || !matches!(
                thread.status,
                CoordinatorThreadStatus::Active | CoordinatorThreadStatus::Reported
            )
        {
            return Ok(Vec::new());
        }
        let index = ProjectIndex::load(&conn)?;
        let turns = backfill_turns(&conn, &index, &thread, extra_turn_uids)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tag_backfill(&tx, &thread_id, &turns, now_ms)?;
        remember_backfilled_links(&tx, &thread_id)?;
        tx.commit()?;
        Ok(turns)
    }

    /// Backfill once when an effort gains a project or work-item link.
    pub fn backfill_new_coordinator_effort_links(&self, thread_id: &str, now_ms: i64) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let items = backfill_linked(&tx, thread_id, now_ms)?;
        tx.commit()?;
        Ok(items)
    }

    /// Give an ongoing thread its canonical project. If another open
    /// auto-managed thread already owns the project, the two merge onto that
    /// thread and it becomes the ongoing effort. Returns the surviving thread
    /// and the retired id, when a merge happened.
    pub fn adopt_ongoing_effort_project(
        &self,
        thread_id: &str,
        project_id: &str,
        now_ms: i64,
    ) -> Result<(CoordinatorThreadSummary, Option<String>, Vec<String>)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let adopted = adopt_project(&tx, thread_id, project_id, now_ms)?;
        tx.commit()?;
        Ok(adopted)
    }

    /// Whether automatic promotion would replace a terminal or unlinked effort.
    pub fn coordinator_project_effort_promotion_suppressed(&self, project_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        project_promotion_suppressed(&conn, project_id)
    }

    /// Project ids referenced by these turns, including task/design-doc/PR
    /// lineage. Used by semantic promotion to attach project links.
    pub fn coordinator_turn_project_references(&self, turn_uids: &[String]) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let index = ProjectIndex::load(&conn)?;
        let only: BTreeSet<String> = turn_uids.iter().cloned().collect();
        let mut projects = BTreeSet::new();
        for turn in load_turns(&conn, &index, &only)? {
            projects.extend(
                referenced_projects(&turn, &index)
                    .into_iter()
                    .filter(|project| substantive_for(&turn, project, &index)),
            );
            projects.extend(turn.targeted_projects);
        }
        Ok(projects.into_iter().collect())
    }
}

/// Adoption and coalescing share their caller's transaction.
pub(super) fn adopt_project(
    tx: &Connection,
    thread_id: &str,
    project_id: &str,
    now_ms: i64,
) -> Result<(CoordinatorThreadSummary, Option<String>, Vec<String>)> {
    let id = canonical_id(tx, thread_id)?;
    let mut thread = read_thread(tx, &id)?.context("unknown thread")?;
    let removed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_effort_removals
            WHERE thread_id=?1 AND kind='project' AND target_id=?2)",
        params![id, project_id],
        |r| r.get(0),
    )?;
    if removed
        || !enabled(tx)?
        || thread.creation_trigger == CoordinatorThreadCreationTrigger::Manual
        || !matches!(
            thread.status,
            CoordinatorThreadStatus::Active | CoordinatorThreadStatus::Reported
        )
    {
        return Ok((thread, None, Vec::new()));
    }
    if thread.primary_project_id.as_deref() == Some(project_id) {
        if !thread
            .links
            .iter()
            .any(|link| link.target_kind == CoordinatorThreadLinkKind::Project && link.target_id == project_id)
        {
            thread.links.push(CoordinatorThreadLink {
                target_kind: CoordinatorThreadLinkKind::Project,
                target_id: project_id.to_owned(),
                product_id: None,
            });
            thread = save_thread(tx, &thread)?;
        }
        return Ok((thread, None, Vec::new()));
    }
    if thread.primary_project_id.is_some() {
        if !thread
            .links
            .iter()
            .any(|link| link.target_kind == CoordinatorThreadLinkKind::Project && link.target_id == project_id)
        {
            thread.links.push(CoordinatorThreadLink {
                target_kind: CoordinatorThreadLinkKind::Project,
                target_id: project_id.to_owned(),
                product_id: None,
            });
            thread = save_thread(tx, &thread)?;
        }
        return Ok((thread, None, Vec::new()));
    }
    let other: Option<String> = tx
        .query_row(
            "SELECT id FROM coordinator_threads
                 WHERE primary_project_id=?1 AND id!=?2 AND status IN ('active','reported')
                   AND creation_trigger!='manual' LIMIT 1",
            params![project_id, id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(other) = other {
        if let Some(merge) = merge::merge_threads(tx, &other, &id, now_ms)? {
            let mut survivor = merge.thread;
            survivor.creation_trigger = CoordinatorThreadCreationTrigger::OngoingEffort;
            let survivor = save_thread(tx, &survivor)?;
            return Ok((survivor, Some(merge.retired_id), merge.item_uids));
        }
        let thread = read_thread(tx, &id)?.context("thread missing after merge attempt")?;
        return Ok((thread, None, Vec::new()));
    }
    let mut thread = read_thread(tx, &id)?.context("unknown thread")?;
    thread.primary_project_id = Some(project_id.to_owned());
    thread.creation_trigger = CoordinatorThreadCreationTrigger::OngoingEffort;
    if !thread
        .links
        .iter()
        .any(|link| link.target_kind == CoordinatorThreadLinkKind::Project && link.target_id == project_id)
    {
        thread.links.push(CoordinatorThreadLink {
            target_kind: CoordinatorThreadLinkKind::Project,
            target_id: project_id.to_owned(),
            product_id: None,
        });
    }
    thread.updated_at = now_ms;
    let saved = save_thread(tx, &thread)?;
    let line = super::status::project(tx, &saved)?;
    tx.execute(
        "UPDATE coordinator_threads SET status_line=?2 WHERE id=?1",
        params![saved.id, line],
    )?;
    let saved = read_thread(tx, &saved.id)?.context("adopted thread missing")?;
    Ok((saved, None, Vec::new()))
}

pub(super) fn backfill_linked(conn: &Connection, id: &str, now_ms: i64) -> Result<Vec<String>> {
    let thread = read_thread(conn, id)?.context("unknown thread")?;
    if !enabled(conn)?
        || !matches!(
            thread.status,
            CoordinatorThreadStatus::Active | CoordinatorThreadStatus::Reported
        )
    {
        return Ok(Vec::new());
    }
    let new_links: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_thread_links l
        WHERE l.thread_id=?1 AND l.target_kind IN ('project','work_item') AND NOT EXISTS(
            SELECT 1 FROM coordinator_effort_backfilled_links b WHERE b.thread_id=l.thread_id
            AND b.target_kind=l.target_kind AND b.target_id=l.target_id))",
        [id],
        |r| r.get(0),
    )?;
    if !new_links {
        return Ok(Vec::new());
    }
    let index = ProjectIndex::load(conn)?;
    let turns = backfill_turns(conn, &index, &thread, &[])?;
    tag_backfill(conn, id, &turns, now_ms)?;
    remember_backfilled_links(conn, id)?;
    let mut stmt = conn.prepare(
        "SELECT item_uid FROM coordinator_history_items WHERE turn_uid IN
        (SELECT value FROM json_each(?1))",
    )?;
    stmt.query_map([serde_json::to_string(&turns)?], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
}

fn remember_backfilled_links(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO coordinator_effort_backfilled_links(thread_id,target_kind,target_id)
        SELECT thread_id,target_kind,target_id FROM coordinator_thread_links WHERE thread_id=?1
        AND target_kind IN ('project','work_item') ON CONFLICT DO NOTHING",
        [id],
    )?;
    Ok(())
}
