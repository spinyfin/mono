//! Works out which cards a set of journalled writes affects.
//!
//! The answer is the changed cards, the cards that show something about them
//! (their revision family, the cards waiting on them, the cards whose origin
//! names them), and any waiting card whose wait turned out differently. A
//! waiting card whose wait is unchanged is checked but not read again.
use super::*;

/// Ceiling on the ids walked while collecting affected families. Folded and
/// finished revisions are walked but are not on the board, so they do not
/// count toward [`MAX_AFFECTED`], which bounds the cards actually read.
const MAX_WALKED: usize = 4096;

/// The journal rows written since the retained revision.
pub(super) struct Journal(Vec<(Option<String>, String)>);

impl Journal {
    pub(super) fn since(conn: &Connection, revision: u64) -> Result<Self> {
        let mut stmt =
            conn.prepare("SELECT item_id, source FROM board_changes WHERE sequence > ?1 ORDER BY sequence")?;
        let rows = stmt.query_map([revision], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(Self(collect_rows(rows)?))
    }

    /// True when some write could have changed any card.
    pub(super) fn is_broad(&self, scoped: bool) -> bool {
        self.0.iter().any(|(id, source)| {
            id.is_none()
                || (!scoped
                    && crate::board_journal_scope::SCOPED_SOURCES
                        .iter()
                        .any(|(table, _)| table == source))
        })
    }

    pub(super) fn ids(&self) -> BTreeSet<String> {
        self.0.iter().filter_map(|(id, _)| id.clone()).collect()
    }

    pub(super) fn ids_from(&self, table: &str) -> BTreeSet<&str> {
        self.0
            .iter()
            .filter(|(_, source)| source == table)
            .filter_map(|(id, _)| id.as_deref())
            .collect()
    }

    pub(super) fn touches(&self, tables: &[&str]) -> bool {
        self.0.iter().any(|(_, source)| tables.contains(&source.as_str()))
    }
}

pub(super) struct Affected {
    /// Cards to read again or remove, with their whole revision families.
    pub(super) cards: BTreeSet<String>,
    /// `cards` plus every other changed id: projects, items of other
    /// products, attention groups and so on.
    pub(super) changed: BTreeSet<String>,
    /// Fresh validity for waiting cards that were checked and left alone.
    pub(super) rechecked: HashMap<String, (bool, Option<i64>)>,
}

/// `None` means more cards are affected than an incremental refresh may read.
pub(super) fn affected_cards(
    conn: &Connection,
    cached: &CachedProjection,
    changed: BTreeSet<String>,
    project_cards: BTreeSet<String>,
    dependencies: &[WorkItemDependency],
    now: i64,
) -> Result<Option<Affected>> {
    let tree = cached.tree();
    let on_board: HashMap<&str, &Task> = tree
        .tasks
        .iter()
        .chain(&tree.chores)
        .map(|task| (task.id.as_str(), task))
        .collect();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in tree.dependencies.iter().chain(dependencies) {
        dependents
            .entry(&edge.prerequisite_id)
            .or_default()
            .push(&edge.dependent_id);
    }

    let mut cards = local_cards(conn, cached, &changed)?;
    cards.extend(project_cards);
    cards.extend(
        cached
            .validity
            .iter()
            .filter(|(_, (_, expires_at))| expires_at.is_some_and(|at| at <= now))
            .map(|(id, _)| id.clone()),
    );
    let mut changed = changed;
    let mut rechecked = None;
    // Union the old and new graphs to a fixed point. Both walks are bounded,
    // cycles included.
    loop {
        let previous = cards.clone();
        changed.extend(cards.iter().cloned());
        cards.extend(cards_with_changed_origin(cached, &changed));
        cards.extend(cards_naming_changed_wait(tree, &changed));
        let waiting = cards_waiting_on(&dependents, &on_board, &changed);
        cards.extend(local_cards(conn, cached, &waiting)?);
        let Ok(old) = cached.model.affected(cards, MAX_WALKED) else {
            return Ok(None);
        };
        let current = revision_families(conn, &old, MAX_WALKED)?;
        if current.len() > MAX_WALKED
            || current.iter().filter(|id| on_board.contains_key(id.as_str())).count() > MAX_AFFECTED
        {
            return Ok(None);
        }
        cards = current;
        if cards != previous {
            continue;
        }
        if rechecked.is_some() {
            break;
        }
        // A wait can depend on facts no single item owns, such as an order
        // among queued cards, so waits are always worked out again. Only a
        // wait with a different answer makes its card worth reading.
        let (unchanged, moved) = recheck_waits(conn, cached, &on_board, &cards, now)?;
        rechecked = Some(unchanged);
        if moved.is_empty() {
            break;
        }
        cards.extend(moved);
    }
    let mut rechecked = rechecked.unwrap_or_default();
    rechecked.retain(|id, _| !cards.contains(id));
    Ok(Some(Affected {
        cards,
        changed,
        rechecked,
    }))
}

/// The affected set before scoped refreshes existed: every waiting card is
/// read again on every refresh, and every id counts toward the limit.
pub(super) fn affected_cards_unscoped(
    conn: &Connection,
    cached: &CachedProjection,
    mut seeds: BTreeSet<String>,
    now: i64,
) -> Result<Option<Affected>> {
    for (id, (cacheable, expires_at)) in &cached.validity {
        if !cacheable || expires_at.is_some_and(|at| at <= now) {
            seeds.insert(id.clone());
        }
    }
    loop {
        let previous = seeds.clone();
        seeds.extend(cards_with_changed_origin(cached, &previous));
        let Ok(old) = cached.model.affected(seeds, MAX_AFFECTED) else {
            return Ok(None);
        };
        let current = revision_families(conn, &old, MAX_AFFECTED)?;
        if current.len() > MAX_AFFECTED {
            return Ok(None);
        }
        if current == previous {
            return Ok(Some(Affected {
                changed: current.clone(),
                cards: current,
                rechecked: HashMap::new(),
            }));
        }
        seeds = current;
    }
}

/// Every card of the given projects, with the rest of its revision family.
pub(super) fn cards_in_projects(cached: &CachedProjection, projects: &BTreeSet<&str>) -> BTreeSet<String> {
    if projects.is_empty() {
        return BTreeSet::new();
    }
    // The selective index also lists the cards folded into done sections,
    // whose section can depend on whether their project is parked.
    let rows: Vec<(&str, Option<&str>, Option<&str>)> = match &cached.selective_index {
        Some(index) => index
            .rows
            .iter()
            .map(|(id, row)| (id.as_str(), row.project_id.as_deref(), row.parent_task_id.as_deref()))
            .collect(),
        None => cached
            .tree()
            .tasks
            .iter()
            .chain(&cached.tree().chores)
            .map(|task| {
                (
                    task.id.as_str(),
                    task.project_id.as_deref(),
                    task.parent_task_id.as_deref(),
                )
            })
            .collect(),
    };
    let mut cards: BTreeSet<&str> = rows
        .iter()
        .filter(|(_, project, _)| project.is_some_and(|project| projects.contains(project)))
        .map(|(id, ..)| *id)
        .collect();
    loop {
        let before = cards.len();
        for (id, _, parent) in &rows {
            if let Some(parent) = parent
                && (cards.contains(id) || cards.contains(parent))
            {
                cards.extend([*id, *parent]);
            }
        }
        if cards.len() == before {
            return cards.into_iter().map(str::to_owned).collect();
        }
    }
}

/// The ids that are, or were, cards of this product.
fn local_cards(conn: &Connection, cached: &CachedProjection, ids: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    if ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut stmt =
        conn.prepare("SELECT t.id FROM json_each(?1) j CROSS JOIN tasks t ON t.id = j.value WHERE t.product_id = ?2")?;
    let mut local: BTreeSet<String> = collect_rows(
        stmt.query_map(params![serde_json::to_string(ids)?, cached.tree().product.id], |row| {
            row.get(0)
        })?,
    )?
    .into_iter()
    .collect();
    // A card that was hard-deleted or moved to another product still has to
    // leave the board.
    local.extend(
        ids.iter()
            .filter(|id| {
                cached.provenance.contains_key(*id)
                    || cached
                        .selective_index
                        .as_ref()
                        .is_some_and(|index| index.rows.contains_key(*id))
            })
            .cloned(),
    );
    Ok(local)
}

/// Retained origins also form dependency edges, including references outside
/// this product and sources that have since been deleted.
fn cards_with_changed_origin(cached: &CachedProjection, changed: &BTreeSet<String>) -> Vec<String> {
    cached
        .provenance
        .iter()
        .filter(|(_, provenance)| {
            provenance
                .as_ref()
                .is_some_and(|p| p.sources.iter().any(|source| references_changed_item(source, changed)))
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Cards whose retained wait names a changed item. This reaches a blocker the
/// product's own dependency edges do not, such as one two products away.
fn cards_naming_changed_wait(tree: &WorkTree, changed: &BTreeSet<String>) -> Vec<String> {
    let runtimes = tree.task_runtimes.iter().filter(|runtime| {
        runtime
            .dispatch_wait_blocker
            .as_ref()
            .is_some_and(|blocker| changed.contains(&blocker.work_item_id))
            || runtime.wait_chain.iter().any(|hop| changed.contains(&hop.work_item_id))
    });
    let summaries = tree.tasks.iter().chain(&tree.chores).filter(|task| {
        [&task.in_progress_revision_status, &task.blocked_status_summary]
            .into_iter()
            .flatten()
            .any(|summary| {
                summary
                    .blockers
                    .iter()
                    .chain(&summary.wait_chain)
                    .any(|hop| changed.contains(&hop.work_item_id))
            })
    });
    runtimes
        .map(|runtime| runtime.work_item_id.clone())
        .chain(summaries.map(|task| task.id.clone()))
        .collect()
}

/// Everything downstream of a changed item in the dependency graph. A card
/// shows the root of its wait, so the effect is transitive, but a finished
/// card waits for nothing and passes nothing on.
fn cards_waiting_on(
    dependents: &HashMap<&str, Vec<&str>>,
    on_board: &HashMap<&str, &Task>,
    changed: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut reached = BTreeSet::new();
    let mut pending: Vec<&str> = changed.iter().map(String::as_str).collect();
    while let Some(id) = pending.pop() {
        for &dependent in dependents.get(id).into_iter().flatten() {
            let finished = on_board
                .get(dependent)
                .is_some_and(|task| matches!(task.status, TaskStatus::Done | TaskStatus::Archived));
            if !finished && reached.insert(dependent) {
                pending.push(dependent);
            }
        }
    }
    reached.into_iter().map(str::to_owned).collect()
}

/// Revision families in the database, up and down from `ids`. Each step is an
/// index lookup: without the pinned order the planner may scan every task
/// once per walked id. Returns at most `limit + 1` ids.
fn revision_families(conn: &Connection, ids: &BTreeSet<String>, limit: usize) -> Result<BTreeSet<String>> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE affected(id) AS (
             SELECT value FROM json_each(?1)
             UNION SELECT t.parent_task_id FROM affected a CROSS JOIN tasks t ON t.id = a.id
                   WHERE t.parent_task_id IS NOT NULL
             UNION SELECT t.id FROM affected a CROSS JOIN tasks t ON t.parent_task_id = a.id
             UNION SELECT d.dependent_id
                   FROM affected a CROSS JOIN work_item_dependencies d ON d.prerequisite_id = a.id
                   JOIN tasks t ON t.id = d.dependent_id
                   WHERE d.relation = 'blocks' AND t.human_driven = 1
             LIMIT ?2
         ) SELECT id FROM affected",
    )?;
    let rows = stmt.query_map(params![serde_json::to_string(ids)?, limit + 1], |row| row.get(0))?;
    Ok(collect_rows(rows)?.into_iter().collect())
}

type Validity = HashMap<String, (bool, Option<i64>)>;

/// Works out again every wait that reads other items, except on cards already
/// due to be read. Returns fresh validity for all of them, and the cards
/// whose answer differs from the retained one.
fn recheck_waits(
    conn: &Connection,
    cached: &CachedProjection,
    on_board: &HashMap<&str, &Task>,
    due: &BTreeSet<String>,
    now: i64,
) -> Result<(Validity, Vec<String>)> {
    // The retained rows are current: a write to one of them would have put
    // its card in `due`.
    let waiting: Vec<Task> = cached
        .validity
        .iter()
        .filter(|(id, (cacheable, _))| !cacheable && !due.contains(*id))
        .filter_map(|(id, _)| on_board.get(id.as_str()).map(|task| (*task).clone()))
        .collect();
    let mut validity = Validity::new();
    if waiting.is_empty() {
        return Ok((validity, Vec::new()));
    }
    let (fresh, _) = crate::cached_task_runtimes::collect_task_runtimes_cached(
        conn,
        &cached.tree().product.id,
        &waiting,
        &[],
        &Default::default(),
        now,
        Some(&mut validity),
    )?;
    let retained: HashMap<&str, &TaskRuntime> = cached
        .tree()
        .task_runtimes
        .iter()
        .map(|runtime| (runtime.work_item_id.as_str(), runtime))
        .collect();
    let mut moved = Vec::new();
    for runtime in &fresh {
        let same = match retained.get(runtime.work_item_id.as_str()) {
            Some(old) => serde_json::to_vec(old)? == serde_json::to_vec(runtime)?,
            None => false,
        };
        if !same {
            moved.push(runtime.work_item_id.clone());
        }
    }
    Ok((validity, moved))
}
