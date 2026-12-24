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

#[derive(Debug, Clone)]
struct EffortTurn {
    session_id: String,
    started_at: i64,
    owner_excerpt: String,
    refs: BTreeSet<String>,
    targeted_projects: BTreeSet<String>,
}

#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
struct ProjectIndex {
    products: HashMap<String, String>,
    project_product: HashMap<String, String>,
    project_name: HashMap<String, String>,
    project_slug: HashMap<String, String>,
    project_doc: HashMap<String, String>,
    project_short_id: HashMap<String, i64>,
    task_project: HashMap<String, String>,
    tasks_by_project: HashMap<String, Vec<String>>,
    pr_project: HashMap<i64, String>,
}

impl ProjectIndex {
    fn load(conn: &Connection) -> Result<Self> {
        let mut index = Self::default();
        let mut products = conn.prepare("SELECT id, slug FROM products")?;
        for row in products.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, slug) = row?;
            index.products.insert(id, slug);
        }
        let mut projects =
            conn.prepare("SELECT id, product_id, name, slug, design_doc_path, short_id FROM projects")?;
        for row in projects.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        })? {
            let (id, product, name, slug, doc, short_id) = row?;
            index.project_product.insert(id.clone(), product);
            index.project_name.insert(id.clone(), name);
            index.project_slug.insert(id.clone(), slug);
            if let Some(doc) = doc.filter(|doc| !doc.is_empty()) {
                index.project_doc.insert(id.clone(), doc);
            }
            if let Some(short_id) = short_id {
                index.project_short_id.insert(id, short_id);
            }
        }
        let mut tasks = conn.prepare("SELECT id, project_id, parent_task_id, pr_url FROM tasks")?;
        let rows = tasks
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let parents: HashMap<String, Option<String>> = rows
            .iter()
            .map(|(id, _, parent, _)| (id.clone(), parent.clone()))
            .collect();
        let direct: HashMap<String, Option<String>> = rows
            .iter()
            .map(|(id, project, _, _)| (id.clone(), project.clone()))
            .collect();
        let mut resolved: HashMap<String, Option<String>> = HashMap::new();
        for (id, project, _, _) in &rows {
            let project = project
                .clone()
                .or_else(|| resolve_task_project(id, &parents, &direct, &mut resolved));
            if let Some(project) = project {
                index.task_project.insert(id.clone(), project);
            }
        }
        for (id, project) in &index.task_project {
            index
                .tasks_by_project
                .entry(project.clone())
                .or_default()
                .push(id.clone());
        }
        for (id, _, _, pr_url) in &rows {
            let Some(project) = index.task_project.get(id) else {
                continue;
            };
            if let Some(number) = pr_url.as_deref().and_then(crate::pr_state::stored_pr_number) {
                index.pr_project.insert(number, project.clone());
            }
        }
        Ok(index)
    }

    fn project_for_ref(&self, reference: &str) -> Option<String> {
        if let Some(id) = reference.strip_prefix("project:") {
            return self.project_product.contains_key(id).then(|| id.to_owned());
        }
        if let Some(id) = reference.strip_prefix("task:") {
            return self.task_project.get(id).cloned();
        }
        if let Some(doc) = reference.strip_prefix("doc:") {
            return self.project_for_doc(doc);
        }
        if let Some(number) = reference
            .strip_prefix("pr:")
            .and_then(|number| number.parse::<i64>().ok())
        {
            return self.pr_project.get(&number).cloned();
        }
        None
    }

    fn project_for_doc(&self, doc: &str) -> Option<String> {
        if let Some((id, _)) = self.project_doc.iter().find(|(_, stored)| stored.as_str() == doc) {
            return Some(id.clone());
        }
        self.project_doc
            .iter()
            .find(|(_, stored)| stored.ends_with(doc) || doc.ends_with(stored.as_str()))
            .map(|(id, _)| id.clone())
    }

    fn owner_mentions_project(&self, owner: &str, project_id: &str) -> bool {
        let owner = owner.to_lowercase();
        let mut aliases = vec![project_id.to_owned()];
        if let Some(name) = self.project_name.get(project_id) {
            aliases.push(name.clone());
        }
        if let Some(slug) = self.project_slug.get(project_id) {
            aliases.push(slug.clone());
        }
        if let Some(product_slug) = self
            .project_product
            .get(project_id)
            .and_then(|product| self.products.get(product))
        {
            if let Some(slug) = self.project_slug.get(project_id) {
                aliases.push(format!("{product_slug}/{slug}"));
            }
            if let Some(short_id) = self.project_short_id.get(project_id) {
                aliases.push(format!("{product_slug}/P{short_id}"));
            }
        }
        aliases
            .into_iter()
            .filter(|alias| !alias.trim().is_empty())
            .any(|alias| owner.contains(&alias.to_lowercase()))
    }

    fn projects_for_target(&self, target: &str) -> Option<String> {
        if self.project_product.contains_key(target) {
            return Some(target.to_owned());
        }
        self.task_project.get(target).cloned()
    }

    fn fts_terms(&self, project_id: &str) -> Vec<String> {
        let mut terms = Vec::new();
        if let Some(project_slug) = self.project_slug.get(project_id) {
            terms.push(project_slug.clone());
        }
        if let Some(product_slug) = self
            .project_product
            .get(project_id)
            .and_then(|product| self.products.get(product))
        {
            if let Some(project_slug) = self.project_slug.get(project_id) {
                terms.push(format!("{product_slug}/{project_slug}"));
            }
            if let Some(short_id) = self.project_short_id.get(project_id) {
                terms.push(format!("{product_slug}/P{short_id}"));
            }
        }
        if let Some(doc) = self.project_doc.get(project_id) {
            terms.push(doc.clone());
        }
        terms
    }
}

fn resolve_task_project(
    id: &str,
    parents: &HashMap<String, Option<String>>,
    direct: &HashMap<String, Option<String>>,
    resolved: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(project) = resolved.get(id) {
        return project.clone();
    }
    let mut seen = BTreeSet::new();
    let mut current = id.to_owned();
    let project = loop {
        if !seen.insert(current.clone()) {
            break None;
        }
        if let Some(project) = direct.get(&current).cloned().flatten() {
            break Some(project);
        }
        match parents.get(&current) {
            Some(Some(parent)) => current = parent.clone(),
            _ => break None,
        }
    };
    resolved.insert(id.to_owned(), project.clone());
    project
}

fn load_rpc_targets(conn: &Connection) -> Result<HashMap<String, BTreeSet<String>>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT t.turn_uid, r.target_id
         FROM coordinator_thread_rpc_observations r
         JOIN coordinator_history_sessions s ON s.generation_id = r.generation
         JOIN coordinator_history_turns t ON t.session_id = s.session_id
         WHERE t.turn_uid = r.turn_id OR EXISTS (
             SELECT 1 FROM coordinator_history_items i
             WHERE i.turn_uid = t.turn_uid AND i.item_id = r.turn_id
         )",
    )?;
    let mut targets: HashMap<String, BTreeSet<String>> = HashMap::new();
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (turn, target) = row?;
        targets.entry(turn).or_default().insert(target);
    }
    Ok(targets)
}

fn load_turns(conn: &Connection, only: Option<&BTreeSet<String>>) -> Result<Vec<EffortTurn>> {
    let index = ProjectIndex::load(conn)?;
    let rpc_targets = load_rpc_targets(conn)?;
    let mut stmt = conn.prepare(
        "SELECT turn_uid, session_id, started_at, owner_excerpt, referenced_entities_json
         FROM coordinator_history_turns",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut turns = Vec::new();
    for (turn_uid, session_id, started_at, owner_excerpt, refs_json) in rows {
        if let Some(only) = only
            && !only.contains(&turn_uid)
        {
            continue;
        }
        let refs: BTreeSet<String> = serde_json::from_str::<Vec<String>>(&refs_json)
            .unwrap_or_default()
            .into_iter()
            .filter(|reference| !reference.is_empty())
            .collect();
        let mut targeted_projects = BTreeSet::new();
        if let Some(targets) = rpc_targets.get(&turn_uid) {
            for target in targets {
                if let Some(project) = index.projects_for_target(target) {
                    targeted_projects.insert(project);
                }
            }
        }
        turns.push(EffortTurn {
            session_id,
            started_at,
            owner_excerpt,
            refs,
            targeted_projects,
        });
    }
    Ok(turns)
}

fn referenced_projects(turn: &EffortTurn, index: &ProjectIndex) -> BTreeSet<String> {
    turn.refs
        .iter()
        .filter_map(|reference| index.project_for_ref(reference))
        .collect()
}

fn substantive_for(turn: &EffortTurn, project: &str, index: &ProjectIndex) -> bool {
    if turn.owner_excerpt.trim().is_empty() {
        return false;
    }
    if turn.targeted_projects.contains(project) {
        return true;
    }
    let projects = referenced_projects(turn, index);
    if !projects.contains(project) {
        return false;
    }
    if projects.len() <= 2 {
        return true;
    }
    // A round-up names several projects at once. It is still a primary-prompt
    // hit when the owner's own words single out exactly one of them.
    let mentioned: Vec<&String> = projects
        .iter()
        .filter(|candidate| index.owner_mentions_project(&turn.owner_excerpt, candidate))
        .collect();
    mentioned.len() == 1 && mentioned[0] == project
}

fn entity_set(tx: &Connection, thread: &CoordinatorThreadSummary) -> Result<BTreeSet<String>> {
    let index = ProjectIndex::load(tx)?;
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
    let mut entities = BTreeSet::new();
    for project in projects {
        entities.insert(format!("project:{project}"));
        if let Some(doc) = index.project_doc.get(&project) {
            entities.insert(format!("doc:{doc}"));
        }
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
    for task in index.task_project.keys() {
        if let Some(project) = index.task_project.get(task)
            && entities.contains(&format!("project:{project}"))
            && let Some(number) = tx
                .query_row("SELECT pr_url FROM tasks WHERE id=?1", [task], |r| {
                    r.get::<_, Option<String>>(0)
                })
                .optional()?
                .flatten()
                .as_deref()
                .and_then(crate::pr_state::stored_pr_number)
        {
            entities.insert(format!("pr:{number}"));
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
    thread: &CoordinatorThreadSummary,
    extra_turn_uids: &[String],
) -> Result<Vec<String>> {
    let entities = entity_set(tx, thread)?;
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
    let index = ProjectIndex::load(tx)?;
    let mut terms = Vec::new();
    let mut projects = BTreeSet::new();
    if let Some(project) = &thread.primary_project_id {
        projects.insert(project.clone());
    }
    for link in &thread.links {
        if link.target_kind == CoordinatorThreadLinkKind::Project {
            projects.insert(link.target_id.clone());
        } else if link.target_kind == CoordinatorThreadLinkKind::WorkItem
            && let Some(project) = index.task_project.get(&link.target_id)
        {
            projects.insert(project.clone());
        }
    }
    for project in projects {
        terms.extend(index.fts_terms(&project));
    }
    turns.extend(fts_turns(tx, &terms)?);
    turns.extend(extra_turn_uids.iter().cloned());
    turns.retain(|turn| {
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_history_turns WHERE turn_uid=?1)",
            [turn],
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
             WHERE turn_uid=?2
             ON CONFLICT(thread_id,item_uid) DO NOTHING",
            params![thread_id, turn, now_ms],
        )?;
    }
    tx.execute(
        "INSERT INTO coordinator_history_turn_products (turn_uid,product_id)
         SELECT DISTINCT i.turn_uid,p.product_id FROM coordinator_thread_items i
         JOIN coordinator_thread_products p ON p.thread_id=i.thread_id
         WHERE i.thread_id=?1 ON CONFLICT DO NOTHING",
        [thread_id],
    )?;
    Ok(turns.to_vec())
}

fn promote_project(
    tx: &Connection,
    project_id: &str,
    turns: &[EffortTurn],
    now_ms: i64,
) -> Result<Option<CoordinatorOngoingEffortPromotion>> {
    let index = ProjectIndex::load(tx)?;
    let substantive: Vec<&EffortTurn> = turns
        .iter()
        .filter(|turn| substantive_for(turn, project_id, &index))
        .collect();
    if substantive.len() < 3 {
        return Ok(None);
    }
    let earliest = substantive.iter().map(|turn| turn.started_at).min().unwrap_or(now_ms);
    let latest = substantive.iter().map(|turn| turn.started_at).max().unwrap_or(now_ms);
    let sessions: BTreeSet<&str> = substantive.iter().map(|turn| turn.session_id.as_str()).collect();
    if latest.saturating_sub(earliest) < THIRTY_MINUTES_MS && sessions.len() < 2 {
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
    let existing = tx
        .query_row(
            "SELECT t.id FROM coordinator_threads t
             JOIN coordinator_thread_links l ON l.thread_id=t.id
             WHERE t.status IN ('active','reported') AND t.creation_trigger!='manual'
               AND l.target_kind='project' AND l.target_id=?1
               AND (t.primary_project_id=?1 OR t.primary_project_id IS NULL)
             ORDER BY (t.primary_project_id=?1) DESC, t.created_at, t.id LIMIT 1",
            [project_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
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
    let turns = backfill_turns(tx, &saved, &[])?;
    tag_backfill(tx, &saved.id, &turns, now_ms)?;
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
    /// Promote every project whose perpetual history has enough sustained
    /// coordination. Safe to run repeatedly.
    pub fn promote_ongoing_effort_threads(&self, now_ms: i64) -> Result<Vec<CoordinatorOngoingEffortPromotion>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let index = ProjectIndex::load(&tx)?;
        let projects: BTreeSet<String> = index.project_product.keys().cloned().collect();
        let turns = load_turns(&tx, None)?;
        let mut promotions = Vec::new();
        for project in projects {
            if let Some(promotion) = promote_project(&tx, &project, &turns, now_ms)? {
                promotions.push(promotion);
            }
        }
        tx.commit()?;
        Ok(promotions)
    }

    /// Promote only projects mentioned by `turn_uids`. The archiver calls this
    /// with the turns it just persisted, avoiding a whole-history promotion
    /// scan on every chat update.
    pub fn promote_ongoing_effort_turns(
        &self,
        turn_uids: &[String],
        now_ms: i64,
    ) -> Result<Vec<CoordinatorOngoingEffortPromotion>> {
        if turn_uids.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let only: BTreeSet<String> = turn_uids.iter().cloned().collect();
        let index = ProjectIndex::load(&tx)?;
        let candidates: BTreeSet<String> = load_turns(&tx, Some(&only))?
            .iter()
            .flat_map(|turn| {
                referenced_projects(turn, &index)
                    .into_iter()
                    .chain(turn.targeted_projects.iter().cloned())
                    .collect::<BTreeSet<_>>()
            })
            .collect();
        let turns = load_turns(&tx, None)?;
        let mut promotions = Vec::new();
        for project in candidates {
            if let Some(promotion) = promote_project(&tx, &project, &turns, now_ms)? {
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
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let thread_id = canonical_id(&tx, thread_id)?;
        let thread = read_thread(&tx, &thread_id)?.context("unknown thread")?;
        let turns = backfill_turns(&tx, &thread, extra_turn_uids)?;
        tag_backfill(&tx, &thread_id, &turns, now_ms)?;
        tx.commit()?;
        Ok(turns)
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
    ) -> Result<(CoordinatorThreadSummary, Option<String>)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = canonical_id(&tx, thread_id)?;
        let mut thread = read_thread(&tx, &id)?.context("unknown thread")?;
        if thread.creation_trigger == CoordinatorThreadCreationTrigger::Manual {
            return Ok((thread, None));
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
                thread = save_thread(&tx, &thread)?;
            }
            tx.commit()?;
            return Ok((thread, None));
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
                thread = save_thread(&tx, &thread)?;
            }
            tx.commit()?;
            return Ok((thread, None));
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
        tx.commit()?;
        drop(conn);
        if let Some(other) = other {
            if let Some(merge) = self.merge_coordinator_threads(&other, &id, now_ms)? {
                let mut survivor = merge.thread;
                survivor.creation_trigger = CoordinatorThreadCreationTrigger::OngoingEffort;
                let survivor = self.save_coordinator_thread(&survivor)?;
                return Ok((survivor, Some(merge.retired_id)));
            }
            let thread = self
                .get_coordinator_thread(&id)?
                .context("thread missing after merge attempt")?;
            return Ok((thread, None));
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut thread = read_thread(&tx, &id)?.context("unknown thread")?;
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
        let saved = save_thread(&tx, &thread)?;
        let line = super::status::project(&tx, &saved)?;
        tx.execute(
            "UPDATE coordinator_threads SET status_line=?2 WHERE id=?1",
            params![saved.id, line],
        )?;
        let saved = read_thread(&tx, &saved.id)?.context("adopted thread missing")?;
        tx.commit()?;
        Ok((saved, None))
    }

    /// Project ids referenced by these turns, including task/design-doc/PR
    /// lineage. Used by semantic promotion to attach project links.
    pub fn coordinator_turn_project_references(&self, turn_uids: &[String]) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let index = ProjectIndex::load(&conn)?;
        let only: BTreeSet<String> = turn_uids.iter().cloned().collect();
        let mut projects = BTreeSet::new();
        for turn in load_turns(&conn, Some(&only))? {
            projects.extend(referenced_projects(&turn, &index));
            projects.extend(turn.targeted_projects);
        }
        Ok(projects.into_iter().collect())
    }
}
