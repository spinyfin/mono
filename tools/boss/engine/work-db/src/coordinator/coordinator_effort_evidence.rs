//! Product-scoped evidence for sustained coordinator efforts.
use super::*;

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct EffortTurn {
    pub turn_uid: String,
    products: BTreeSet<String>,
    pub session_id: String,
    pub started_at: i64,
    pub owner_excerpt: String,
    pub refs: BTreeSet<String>,
    pub targeted_projects: BTreeSet<String>,
}

#[derive(Debug)]
pub(super) struct ProjectInfo {
    pub product_id: String,
    name: String,
    slug: String,
    doc: Option<String>,
    short_id: Option<i64>,
}

#[derive(Debug, Default, bon::Builder)]
pub(super) struct ProjectIndex {
    products: HashMap<String, String>,
    pub projects: HashMap<String, ProjectInfo>,
    pub task_project: HashMap<String, String>,
    pub tasks_by_project: HashMap<String, Vec<String>>,
    task_short_ids: HashMap<String, i64>,
    pr_project: HashMap<(String, i64), BTreeSet<String>>,
}

impl ProjectIndex {
    pub(super) fn load(conn: &Connection) -> Result<Self> {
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
            index.projects.insert(
                id,
                ProjectInfo {
                    product_id: product,
                    name,
                    slug,
                    doc: doc.filter(|doc| !doc.is_empty()),
                    short_id,
                },
            );
        }
        let mut short_ids = conn.prepare("SELECT id, short_id FROM tasks WHERE short_id IS NOT NULL")?;
        index.task_short_ids = short_ids
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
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
            if let Some(number) = pr_url.as_deref().and_then(crate::pr_state::stored_pr_number)
                && let Some(info) = index.projects.get(project)
            {
                index
                    .pr_project
                    .entry((info.product_id.clone(), number))
                    .or_default()
                    .insert(project.clone());
            }
        }
        Ok(index)
    }

    pub(super) fn project_for_ref(&self, reference: &str, products: &BTreeSet<String>) -> Option<String> {
        let project = if let Some(id) = reference.strip_prefix("project:") {
            self.projects.contains_key(id).then(|| id.to_owned())
        } else if let Some(id) = reference.strip_prefix("task:") {
            self.task_project.get(id).cloned()
        } else {
            let candidates: BTreeSet<String> = if let Some(doc) = reference.strip_prefix("doc:") {
                self.projects
                    .iter()
                    .filter(|(_, info)| info.doc.as_deref() == Some(doc) && products.contains(&info.product_id))
                    .map(|(id, _)| id.clone())
                    .collect()
            } else if let Some(number) = reference.strip_prefix("pr:").and_then(|n| n.parse::<i64>().ok()) {
                products
                    .iter()
                    .flat_map(|product| {
                        self.pr_project
                            .get(&(product.clone(), number))
                            .into_iter()
                            .flatten()
                            .cloned()
                    })
                    .collect()
            } else {
                BTreeSet::new()
            };
            (candidates.len() == 1).then(|| candidates.into_iter().next()).flatten()
        };
        project.filter(|id| self.projects.get(id).is_some_and(|p| products.contains(&p.product_id)))
    }

    pub(super) fn owner_mentions_project(&self, owner: &str, project_id: &str) -> bool {
        let Some(info) = self.projects.get(project_id) else {
            return false;
        };
        let owner = owner.to_lowercase();
        let mut aliases = vec![project_id.to_owned(), info.name.clone(), info.slug.clone()];
        if let Some(short_id) = info.short_id {
            aliases.push(format!("P{short_id}"));
        }
        if let Some(product_slug) = self.products.get(&info.product_id) {
            aliases.push(format!("{product_slug}/{}", info.slug));
            if let Some(short_id) = info.short_id {
                aliases.push(format!("{product_slug}/P{short_id}"));
            }
        }
        aliases
            .into_iter()
            .filter(|alias| !alias.trim().is_empty())
            .any(|alias| token_match(&owner, &alias.to_lowercase()))
    }

    fn owner_mentions_ref(&self, owner: &str, reference: &str) -> bool {
        let owner = owner.to_lowercase();
        let Some((kind, value)) = reference.split_once(':') else {
            return false;
        };
        if token_match(&owner, &value.to_lowercase()) {
            return true;
        }
        kind == "task"
            && self
                .task_short_ids
                .get(value)
                .is_some_and(|id| token_match(&owner, &format!("t{id}")))
    }

    pub(super) fn projects_for_target(&self, target: &str) -> Option<String> {
        if self.projects.contains_key(target) {
            return Some(target.to_owned());
        }
        self.task_project.get(target).cloned()
    }

    pub(super) fn fts_terms(&self, project_id: &str) -> Vec<String> {
        let Some(info) = self.projects.get(project_id) else {
            return Vec::new();
        };
        let mut terms = Vec::new();
        if let Some(product_slug) = self.products.get(&info.product_id) {
            terms.push(format!("{product_slug}/{}", info.slug));
            if let Some(short_id) = info.short_id {
                terms.push(format!("{product_slug}/P{short_id}"));
            }
        }
        if let Some(doc) = &info.doc
            && self
                .projects
                .values()
                .filter(|other| other.product_id == info.product_id && other.doc.as_ref() == Some(doc))
                .count()
                == 1
        {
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

pub(super) fn load_turns(conn: &Connection, index: &ProjectIndex, only: &BTreeSet<String>) -> Result<Vec<EffortTurn>> {
    let mut stmt = conn.prepare(
        "SELECT h.turn_uid, h.session_id, h.started_at, h.owner_excerpt, h.referenced_entities_json,
            (SELECT json_group_array(product_id) FROM coordinator_history_turn_products p WHERE p.turn_uid=h.turn_uid)
         FROM coordinator_history_turns h WHERE h.turn_uid IN (SELECT value FROM json_each(?1))",
    )?;
    let mut turns = Vec::new();
    for row in stmt.query_map([serde_json::to_string(only)?], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })? {
        let (turn_uid, session_id, started_at, owner_excerpt, refs_json, products_json) = row?;
        let mut rpc = conn.prepare(
            "SELECT DISTINCT r.target_id FROM coordinator_thread_rpc_observations r
             JOIN coordinator_history_sessions s ON s.generation_id=r.generation
             JOIN coordinator_history_turns t ON t.session_id=s.session_id
             WHERE t.turn_uid=?1 AND (t.turn_uid=r.turn_id OR EXISTS(
                 SELECT 1 FROM coordinator_history_items i WHERE i.turn_uid=t.turn_uid AND i.item_id=r.turn_id))",
        )?;
        let targets = rpc
            .query_map([&turn_uid], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        turns.push(
            EffortTurn::builder()
                .turn_uid(turn_uid)
                .session_id(session_id)
                .started_at(started_at)
                .owner_excerpt(owner_excerpt)
                .refs(serde_json::from_str(&refs_json)?)
                .products(serde_json::from_str(&products_json)?)
                .targeted_projects(targets.iter().filter_map(|t| index.projects_for_target(t)).collect())
                .build(),
        );
    }
    Ok(turns)
}

/// Resolve explicit entities in SQL before loading excerpts. Product-scoped
/// document and PR references are rechecked by `referenced_projects`.
pub(super) fn project_turns(conn: &Connection, index: &ProjectIndex, project: &str) -> Result<BTreeSet<String>> {
    let mut entities = BTreeSet::from([format!("project:{project}")]);
    for task in index.tasks_by_project.get(project).into_iter().flatten() {
        entities.insert(format!("task:{task}"));
    }
    if let Some(doc) = index.projects.get(project).and_then(|info| info.doc.as_ref()) {
        entities.insert(format!("doc:{doc}"));
    }
    for ((_, number), projects) in &index.pr_project {
        if projects.contains(project) {
            entities.insert(format!("pr:{number}"));
        }
    }
    let mut stmt = conn.prepare(
        "SELECT DISTINCT h.turn_uid FROM coordinator_history_turn_products p
         JOIN coordinator_history_turns h ON h.turn_uid=p.turn_uid
         WHERE p.product_id=?1 AND (EXISTS(SELECT 1 FROM json_each(h.referenced_entities_json) j
            WHERE j.value IN (SELECT value FROM json_each(?2)))
         OR EXISTS(SELECT 1 FROM coordinator_thread_rpc_observations r
            JOIN coordinator_history_sessions s ON s.generation_id=r.generation
            WHERE s.session_id=h.session_id AND r.target_id IN (SELECT value FROM json_each(?3))
            AND (r.turn_id=h.turn_uid OR EXISTS(SELECT 1 FROM coordinator_history_items i
                WHERE i.turn_uid=h.turn_uid AND i.item_id=r.turn_id))))",
    )?;
    let mut targets = index.tasks_by_project.get(project).cloned().unwrap_or_default();
    targets.push(project.to_owned());
    stmt.query_map(
        params![
            index.projects.get(project).map(|info| &info.product_id),
            serde_json::to_string(&entities)?,
            serde_json::to_string(&targets)?
        ],
        |r| r.get(0),
    )?
    .collect::<rusqlite::Result<_>>()
    .map_err(Into::into)
}

pub(super) fn token_match(text: &str, alias: &str) -> bool {
    let boundary = |c: char| !c.is_alphanumeric() && c != '_';
    text.match_indices(alias).any(|(start, _)| {
        text[..start].chars().next_back().is_none_or(boundary)
            && text[start + alias.len()..].chars().next().is_none_or(boundary)
    })
}

pub(super) fn referenced_projects(turn: &EffortTurn, index: &ProjectIndex) -> BTreeSet<String> {
    turn.refs
        .iter()
        .filter_map(|reference| index.project_for_ref(reference, &turn.products))
        .collect()
}

pub(super) fn substantive_for(turn: &EffortTurn, project: &str, index: &ProjectIndex) -> bool {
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
    if !index.owner_mentions_project(&turn.owner_excerpt, project) {
        // A task/PR/doc reference must be present in the owner's own prompt.
        if !turn.refs.iter().any(|reference| {
            index.project_for_ref(reference, &turn.products).as_deref() == Some(project)
                && index.owner_mentions_ref(&turn.owner_excerpt, reference)
        }) {
            return false;
        }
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
