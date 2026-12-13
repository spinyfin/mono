use super::*;

pub(crate) fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut last_was_dash = false;

    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash && !slug.is_empty() {
            slug.push('-');
            last_was_dash = true;
        }
    }

    slug.trim_matches('-').to_owned()
}

pub enum ItemKind {
    Product,
    Project,
    Task,
    /// A `work_comments` row id (`cmt_…`). Answer-agent executions bind the
    /// comment they answer into `work_executions.work_item_id`; reconciliation
    /// must classify that id rather than fail with "unknown work item id
    /// format". Comments are not product/project/task work items — callers
    /// that need the row use [`WorkDb::get_comment`]; closedness for recon
    /// uses [`WorkDb::is_bound_work_item_closed`].
    Comment,
    /// A `pr_review_guide_source_comparisons` row id (`prgc_…`). A
    /// `PrReviewGuide` execution binds the comparison it was generated from
    /// into `work_executions.work_item_id` (see
    /// `WorkDb::create_pr_review_guide_execution`), not a task, so
    /// reconciliation must classify that id too rather than fail with
    /// "unknown work item id format". Comparisons are not product/project/
    /// task work items and have no independent closedness lifecycle —
    /// callers that need the row use
    /// [`WorkDb::get_pr_review_guide_comparison_by_id`], and the owning task
    /// via [`WorkDb::root_task_id_for_review_guide_series`].
    Comparison,
}

/// Owning product metadata for a [`ShortIdCandidate`]. Kept as a small nested
/// struct so [`ShortIdCandidate`] stays within the 5-field threshold while
/// preserving the product slug needed by CLI remediation messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortIdCandidateProduct {
    pub id: String,
    pub slug: String,
    pub name: String,
}

impl ShortIdCandidateProduct {
    /// Human-facing label for chat pickers: the product's name, falling back
    /// to its slug if the name is blank.
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() { &self.slug } else { &self.name }
    }
}

/// One candidate from a short-id lookup. Listed in full when a short id
/// is ambiguous across products so the caller can disambiguate.
/// Keep field count ≤5 (repo giant-struct rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortIdCandidate {
    pub id: String,
    pub product: ShortIdCandidateProduct,
    pub name: String,
    pub status: String,
}

impl ShortIdCandidate {
    fn display_line(&self) -> String {
        format!(
            "  - {id}  product={slug} ({product_name}, {product_id})  name={name:?}  status={status}",
            id = self.id,
            slug = self.product.slug,
            product_name = self.product.name,
            product_id = self.product.id,
            name = self.name,
            status = self.status,
        )
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self.status.as_str(), "done" | "archived")
    }
}

/// Result of resolving a bare short id with chat/UI context. CLI
/// surfaces keep [`resolve_friendly_work_item_id`]'s hard error;
/// user-facing surfaces use this so a person-meant click can resolve
/// a unique or conversation-scoped item, or show a picker rather than
/// a flag list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextualShortIdResolution {
    Resolved(String),
    Ambiguous {
        selector: String,
        candidates: Vec<ShortIdCandidate>,
    },
    NotFound {
        selector: String,
    },
}

/// Resolve a bare short id when it is globally unique or uniquely matches
/// the product a conversation is about. Remaining ties stay ambiguous so
/// the caller can offer a picker, with non-terminal candidates ordered
/// ahead of terminal ones. The app's currently viewed product is not a
/// signal: short ids are only unique within a product, and using the
/// chooser as a fallback opens the wrong card.
pub fn resolve_short_id_in_context(
    selector: &str,
    mut candidates: Vec<ShortIdCandidate>,
    conversation_product_id: Option<&str>,
) -> ContextualShortIdResolution {
    match candidates.len() {
        0 => ContextualShortIdResolution::NotFound {
            selector: selector.to_owned(),
        },
        1 => ContextualShortIdResolution::Resolved(candidates[0].id.clone()),
        _ => {
            if let Some(id) = unique_candidate_for_product(&candidates, conversation_product_id) {
                return ContextualShortIdResolution::Resolved(id);
            }
            candidates.sort_by_key(ShortIdCandidate::is_terminal);
            ContextualShortIdResolution::Ambiguous {
                selector: selector.to_owned(),
                candidates,
            }
        }
    }
}

fn unique_candidate_for_product(candidates: &[ShortIdCandidate], product_id: Option<&str>) -> Option<String> {
    let product_id = product_id?;
    let matches: Vec<&ShortIdCandidate> = candidates.iter().filter(|c| c.product.id == product_id).collect();
    (matches.len() == 1).then(|| matches[0].id.clone())
}

/// Plain-language ambiguity prompt for chat and other user-facing
/// surfaces. Product names only; no flags, primary ids, or "Friendly ID".
pub fn format_short_id_ambiguous_user_message(selector: &str, candidates: &[ShortIdCandidate]) -> String {
    let names: Vec<&str> = candidates.iter().map(|c| c.product.display_name()).collect();
    match names.as_slice() {
        [] => format!("{selector} matches more than one item — which one?"),
        [one] => format!("{selector} exists in {one} — which one?"),
        [a, b] => format!("{selector} exists in {a} and {b} — which one?"),
        names => {
            let last = names[names.len() - 1];
            let head = names[..names.len() - 1].join(", ");
            format!("{selector} exists in {head} and {last} — which one?")
        }
    }
}

/// Format an ambiguity error that lists every candidate (long id, product,
/// name, status). Never pick one — callers must disambiguate.
///
/// Guidance covers both surfaces that take `--product` and those that
/// do not (`create-revision`, `bossctl dispatch diagnose`, `work
/// executions`, `review show`): `slug/n` and the primary `task_…` /
/// `proj_…` id work everywhere.
pub fn format_short_id_ambiguous(input: &str, candidates: &[ShortIdCandidate]) -> String {
    let mut lines = vec![format!(
        "could not resolve id {input}: {} across {} products; \
         pass --product <slug>, use the product-scoped `slug/n` form, \
         or a primary id (`task_…` / `proj_…`). candidates:",
        boss_protocol::WORK_ITEM_ID_AMBIGUOUS_MARKER,
        candidates.len()
    )];
    for c in candidates {
        lines.push(c.display_line());
    }
    lines.join("\n")
}

/// If `id` looks like a friendly work-item selector (letter prefix plus
/// digits, `#` plus digits, a bare number, or `slug/` plus digits), query
/// the DB by short_id and return the matching primary id.
///
/// Returns:
/// - `Ok(Some(primary))` when exactly one live row matches
/// - `Ok(None)` when `id` is not a friendly-id form, or when no row
///   matches (callers that want a hard not-found should check
///   [`boss_protocol::is_friendly_work_item_selector`] and error)
/// - `Err` when the short id matches more than one product — the error
///   message lists every candidate (long id, product, name, status).
///   Never silently picks one.
pub(crate) fn resolve_friendly_work_item_id(conn: &Connection, id: &str) -> Result<Option<String>> {
    resolve_friendly_work_item_id_inner(conn, id, false)
}

/// Variant of [`resolve_friendly_work_item_id`] that, when
/// `include_deleted` is true, resolves a `T<n>` short id even if its
/// task row carries a `deleted_at` tombstone. Only `restore` needs
/// this — every other resolution path wants the live-only view and
/// calls through the plain wrapper above.
pub(crate) fn resolve_friendly_work_item_id_inner(
    conn: &Connection,
    id: &str,
    include_deleted: bool,
) -> Result<Option<String>> {
    let selector = boss_protocol::parse_work_item_selector(id);
    let (short_id, product_scope) = match selector {
        boss_protocol::WorkItemSelector::ShortId(n) => (n, None),
        boss_protocol::WorkItemSelector::ProductShortId { product_slug, n } => {
            // Resolve slug → product_id first; unknown slug is not a match.
            let product_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM products WHERE slug = ?1 OR id = ?1",
                    params![product_slug],
                    |row| row.get(0),
                )
                .optional()?;
            match product_id {
                Some(pid) => (n, Some(pid)),
                None => return Ok(None),
            }
        }
        boss_protocol::WorkItemSelector::PrimaryId(_) | boss_protocol::WorkItemSelector::Other(_) => {
            return Ok(None);
        }
    };
    let candidates = lookup_short_id_candidates(conn, short_id, product_scope.as_deref(), include_deleted)?;
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(Some(candidates.into_iter().next().unwrap().id)),
        _ => bail!("{}", format_short_id_ambiguous(id, &candidates)),
    }
}

/// Look up work-item rows with the given short_id, optionally scoped to
/// one product. Live rows always match. When `include_deleted` is false,
/// archived-and-tombstoned rows also match so the friendly short-id
/// form agrees with primary-id retrieval; other soft-deleted rows stay
/// hidden. When
/// `include_deleted` is true (restore), every tombstone matches.
pub(crate) fn lookup_short_id_candidates(
    conn: &Connection,
    short_id: i64,
    product_id: Option<&str>,
    include_deleted: bool,
) -> Result<Vec<ShortIdCandidate>> {
    let mut out = Vec::new();

    let task_sql = match (product_id.is_some(), include_deleted) {
        (true, true) => {
            "SELECT t.id, t.product_id, p.slug, p.name, t.name, t.status
             FROM tasks t JOIN products p ON p.id = t.product_id
             WHERE t.short_id = ?1 AND t.product_id = ?2"
        }
        (true, false) => {
            "SELECT t.id, t.product_id, p.slug, p.name, t.name, t.status
             FROM tasks t JOIN products p ON p.id = t.product_id
             WHERE t.short_id = ?1 AND t.product_id = ?2
              AND (t.deleted_at IS NULL OR t.status = 'archived')"
        }
        (false, true) => {
            "SELECT t.id, t.product_id, p.slug, p.name, t.name, t.status
             FROM tasks t JOIN products p ON p.id = t.product_id
             WHERE t.short_id = ?1"
        }
        (false, false) => {
            "SELECT t.id, t.product_id, p.slug, p.name, t.name, t.status
             FROM tasks t JOIN products p ON p.id = t.product_id
             WHERE t.short_id = ?1
               AND (t.deleted_at IS NULL OR t.status = 'archived')"
        }
    };
    {
        let mut stmt = conn.prepare(task_sql)?;
        let rows = match product_id {
            Some(pid) => stmt.query_map(params![short_id, pid], map_short_id_candidate)?,
            None => stmt.query_map(params![short_id], map_short_id_candidate)?,
        };
        for row in rows {
            out.push(row?);
        }
    }

    let project_sql = if product_id.is_some() {
        "SELECT pr.id, pr.product_id, p.slug, p.name, pr.name, pr.status
         FROM projects pr JOIN products p ON p.id = pr.product_id
         WHERE pr.short_id = ?1 AND pr.product_id = ?2"
    } else {
        "SELECT pr.id, pr.product_id, p.slug, p.name, pr.name, pr.status
         FROM projects pr JOIN products p ON p.id = pr.product_id
         WHERE pr.short_id = ?1"
    };
    {
        let mut stmt = conn.prepare(project_sql)?;
        let rows = match product_id {
            Some(pid) => stmt.query_map(params![short_id, pid], map_short_id_candidate)?,
            None => stmt.query_map(params![short_id], map_short_id_candidate)?,
        };
        for row in rows {
            out.push(row?);
        }
    }

    Ok(out)
}

fn map_short_id_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<ShortIdCandidate> {
    Ok(ShortIdCandidate {
        id: row.get(0)?,
        product: ShortIdCandidateProduct {
            id: row.get(1)?,
            slug: row.get(2)?,
            name: row.get(3)?,
        },
        name: row.get(4)?,
        status: row.get(5)?,
    })
}

pub fn classify_id(id: &str) -> Result<ItemKind> {
    if id.starts_with("prod_") {
        return Ok(ItemKind::Product);
    }
    if id.starts_with("proj_") {
        return Ok(ItemKind::Project);
    }
    if id.starts_with("task_") {
        return Ok(ItemKind::Task);
    }
    if id.starts_with("cmt_") {
        return Ok(ItemKind::Comment);
    }
    if id.starts_with("prgc_") {
        return Ok(ItemKind::Comparison);
    }
    bail!("unknown work item id format: {id}")
}

/// Cheap existence check for a typed primary id (`task_` / `proj_` /
/// `prod_`). Used by the shared resolver so verifying a primary id does
/// not pay for a full row read + doc-link attach (GetWorkItem fetches
/// once after resolve).
pub(crate) fn typed_work_item_exists(conn: &Connection, id: &str) -> Result<bool> {
    match classify_id(id)? {
        ItemKind::Task => Ok(conn
            .query_row(
                // Same inspectable-archive predicate as `get_work_item`:
                // live rows, plus archived rows even when tombstoned.
                "SELECT 1 FROM tasks
                 WHERE id = ?1 AND (deleted_at IS NULL OR status = 'archived')",
                params![id],
                |_| Ok(()),
            )
            .optional()?
            .is_some()),
        ItemKind::Project => Ok(conn
            .query_row("SELECT 1 FROM projects WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some()),
        ItemKind::Product => Ok(conn
            .query_row("SELECT 1 FROM products WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some()),
        ItemKind::Comment => Ok(conn
            .query_row("SELECT 1 FROM work_comments WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some()),
        ItemKind::Comparison => Ok(conn
            .query_row(
                "SELECT 1 FROM pr_review_guide_source_comparisons WHERE id = ?1",
                params![id],
                |_| Ok(()),
            )
            .optional()?
            .is_some()),
    }
}

/// Like [`typed_work_item_exists`], but a tombstoned task row still counts
/// as existing. Used by resolvers that must see archived work items
/// (restore, the dependency verbs) so a typo'd id is still reported as
/// "no matching work item" instead of a silent no-op downstream.
pub(crate) fn typed_work_item_exists_including_deleted(conn: &Connection, id: &str) -> Result<bool> {
    match classify_id(id)? {
        ItemKind::Task => Ok(conn
            .query_row("SELECT 1 FROM tasks WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some()),
        ItemKind::Project => Ok(conn
            .query_row("SELECT 1 FROM projects WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some()),
        ItemKind::Product => Ok(conn
            .query_row("SELECT 1 FROM products WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some()),
        ItemKind::Comment => Ok(conn
            .query_row("SELECT 1 FROM work_comments WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some()),
        ItemKind::Comparison => Ok(conn
            .query_row(
                "SELECT 1 FROM pr_review_guide_source_comparisons WHERE id = ?1",
                params![id],
                |_| Ok(()),
            )
            .optional()?
            .is_some()),
    }
}

/// Resolve a single edge endpoint into its [`DependencyEdge`] view.
/// `peer_id` is the *other* end of the edge (the prerequisite when
/// the edge sits in the prerequisites list, the dependent when it
/// sits in the dependents list). Looks up the row's status / name /
/// kind so the view is fully self-contained. A peer that no longer
/// resolves (soft-deleted task; concurrent delete) renders as
/// `kind = "unknown"` with empty name and `status = "missing"` —
/// the human renderer surfaces it instead of dropping the row, so
/// the user can spot dangling edges and clean them up.
pub(crate) fn resolve_dependency_edge(conn: &Connection, peer_id: &str, relation: &str) -> Result<DependencyEdge> {
    if peer_id.starts_with("proj_") {
        if let Some(project) = query_project(conn, peer_id)? {
            return Ok(DependencyEdge {
                short_id: project.short_id,
                product_slug: Some(conn.query_row(
                    "SELECT slug FROM products WHERE id = ?1",
                    params![project.product_id],
                    |row| row.get(0),
                )?),
                id: project.id,
                relation: relation.to_owned(),
                kind: "project".to_owned(),
                name: project.name,
                status: project.status.to_string(),
                archived_by: None,
                archived_at: None,
                archived_reason: None,
            });
        }
    } else if peer_id.starts_with("task_")
        && let Some(task) = query_task(conn, peer_id)?
    {
        let kind = match task.kind {
            TaskKind::Chore | TaskKind::Followup => "chore",
            _ => "task",
        };
        return Ok(DependencyEdge {
            short_id: task.short_id,
            product_slug: Some(conn.query_row(
                "SELECT slug FROM products WHERE id = ?1",
                params![task.product_id],
                |row| row.get(0),
            )?),
            id: task.id,
            relation: relation.to_owned(),
            kind: kind.to_owned(),
            name: task.name,
            status: task.status.to_string(),
            archived_by: task.archived_by,
            archived_at: task.archived_at,
            archived_reason: task.archived_reason,
        });
    }
    Ok(DependencyEdge {
        short_id: None,
        product_slug: None,
        id: peer_id.to_owned(),
        relation: relation.to_owned(),
        kind: "unknown".to_owned(),
        name: String::new(),
        status: "missing".to_owned(),
        archived_by: None,
        archived_at: None,
        archived_reason: None,
    })
}

/// Mutate `items` in place to retain only the rows that match
/// `filter`. The closure pair lets the same helper drive task,
/// chore, and project lists — they all key on `id` and `status`,
/// just on different row types.
///
/// `Unblocked` and `BlockedByDeps` need the full set of gated ids
/// for the open product, computed once via a pair of joins (see
/// [`compute_gated_work_item_ids`]). `PrerequisitesOf` and
/// `DependentsOf` need only the edge listing for the named row, so
/// they walk the existing dep helpers directly.
pub(crate) fn apply_dep_filter<T, F, G>(
    conn: &Connection,
    filter: &DependencyFilter,
    id_of: F,
    status_of: G,
    items: &mut Vec<T>,
) -> Result<()>
where
    F: Fn(&T) -> &str,
    G: Fn(&T) -> &str,
{
    match filter {
        DependencyFilter::PrerequisitesOf { id } => {
            let edges = deps::prerequisites_of(conn, id, None)?;
            let allowed: HashSet<String> = edges.into_iter().map(|edge| edge.prerequisite_id).collect();
            items.retain(|item| allowed.contains(id_of(item)));
        }
        DependencyFilter::DependentsOf { id } => {
            let edges = deps::dependents_of(conn, id, None)?;
            let allowed: HashSet<String> = edges.into_iter().map(|edge| edge.dependent_id).collect();
            items.retain(|item| allowed.contains(id_of(item)));
        }
        DependencyFilter::Unblocked => {
            let gated = compute_gated_work_item_ids(conn)?;
            items.retain(|item| status_of(item) == "todo" && !gated.contains(id_of(item)));
        }
        DependencyFilter::BlockedByDeps => {
            let gated = compute_gated_work_item_ids(conn)?;
            items.retain(|item| gated.contains(id_of(item)));
        }
    }
    Ok(())
}

/// Set of work item ids that have at least one `blocks` edge to a
/// prerequisite that has not reached a satisfied status. `done` and
/// `archived` satisfy for every work item (Q4 / Q10); revision dependents
/// additionally evaluate same-chain `in_review`, dead-writer, and conflict
/// ordering rules through [`deps::gating_prereqs_for`].
pub fn compute_gated_work_item_ids(conn: &Connection) -> Result<HashSet<String>> {
    let mut ids: HashSet<String> = HashSet::new();
    let mut stmt = conn.prepare(
        "SELECT DISTINCT d.dependent_id, dep.kind
         FROM work_item_dependencies d
         JOIN tasks t ON t.id = d.prerequisite_id
         LEFT JOIN tasks dep ON dep.id = d.dependent_id
         WHERE d.relation = 'blocks'
           AND t.deleted_at IS NULL
           AND t.status NOT IN ('done', 'archived')",
    )?;
    let task_candidates: Vec<(String, Option<String>)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    for (dependent_id, dependent_kind) in task_candidates {
        if dependent_kind.as_deref() == Some("revision") {
            if !deps::gating_prereqs_for(conn, &dependent_id)?.is_empty() {
                ids.insert(dependent_id);
            }
        } else {
            ids.insert(dependent_id);
        }
    }
    let mut stmt = conn.prepare(
        "SELECT DISTINCT d.dependent_id
         FROM work_item_dependencies d
         JOIN projects p ON p.id = d.prerequisite_id
         WHERE d.relation = 'blocks'
           AND p.status NOT IN ('done', 'archived')",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        ids.insert(row?);
    }
    Ok(ids)
}

/// Stamp a dependent's status to `blocked` and `last_status_actor`
/// to `'engine'` if (a) the dependent is currently in a status
/// other than `blocked`, `done`, `archived`, and (b) it has at least
/// one unmet gating prereq. No-op otherwise.
///
/// Used at edge-creation time (`add_dependency`): a brand-new edge
/// that introduces a gating prereq must move its dependent to
/// `blocked` so the kanban and dispatcher reflect the new gate.
/// The reverse (cascade-on-prereq-regression) deliberately does NOT
/// call this — see the comment on
/// [`cascade_dependents_after_prereq_status_change`].
pub fn maybe_engine_block_dependent(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent_id: &str,
    now_epoch: &str,
) -> Result<Option<WorkExecution>> {
    maybe_engine_block_dependent_as_actor(pending, conn, dependent_id, now_epoch, "engine")
}

pub(crate) fn maybe_engine_block_dependent_as_actor(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent_id: &str,
    now_epoch: &str,
    actor: &str,
) -> Result<Option<WorkExecution>> {
    let gating = deps::gating_prereqs_for(conn, dependent_id)?;
    if gating.is_empty() {
        return Ok(None);
    }
    let current_status = deps::lookup_work_item_status(conn, dependent_id)?;
    let Some(current) = current_status else {
        return Ok(None);
    };
    // A fresh gate invalidates any answered-waiting marker naming earlier ones.
    // An answered question stays answered: restamp the marker once the row is
    // blocked so it names the current gates.
    let was_answered_waiting =
        dependent_id.starts_with("task_") && super::prerequisite_question::clear_answered_waiting(conn, dependent_id)?;
    if matches!(current.as_str(), "blocked" | "done" | "archived") {
        if was_answered_waiting {
            super::prerequisite_question::stamp_answered_waiting(conn, dependent_id)?;
        }
        return Ok(None);
    }
    if dependent_id.starts_with("proj_") {
        write_engine_project_status(conn, dependent_id, ProjectStatus::Blocked, now_epoch)?;
    } else if dependent_id.starts_with("task_") {
        write_task_status_as_actor(
            conn,
            dependent_id,
            TaskStatus::Blocked,
            now_epoch,
            "maybe_engine_block_dependent",
            actor,
        )?;
    }
    // Stamp blocked_reason so the user-override path in
    // request_execution_in_tx_with_live_check can identify and clear
    // stale dependency blocks consistently (the backfill migration
    // covered pre-existing rows; this covers new auto-blocks).
    if dependent_id.starts_with("task_") {
        crate::task_status_audit::execute(
            conn,
            "maybe_engine_block_dependent",
            actor,
            "UPDATE tasks SET blocked_reason = 'dependency'
             WHERE id = ?1 AND status = 'blocked' AND deleted_at IS NULL",
            [dependent_id],
        )?;
        if was_answered_waiting {
            super::prerequisite_question::stamp_answered_waiting(conn, dependent_id)?;
        }
        stage_task_board_change(pending, conn, dependent_id)?;
        // Invariant: a `blocked` work item must never have a live
        // execution. If a worker is actively running this dependent —
        // i.e. a `blocks` edge just landed on an already-`active`
        // task — cancel that execution in the *same transaction* as
        // the status flip so the DB can never expose the "blocked but
        // executing" state the operator caught. The caller releases
        // the worker's pane + cube lease out-of-band (async side
        // effects that cannot live inside a DB transaction);
        // returning the cancelled row tells it which execution to
        // reap. Projects (`proj_…`) have no executions, so this only
        // applies to tasks.
        return cancel_live_execution_for_block_in_tx(pending, conn, dependent_id, now_epoch);
    }
    Ok(None)
}

/// Cancel the live (`running` / `waiting_human`) execution attached to
/// `work_item_id` as part of an engine block, returning the cancelled
/// row (or `None` when no worker was attached).
///
/// Unlike [`WorkDb::cancel_execution`], this deliberately does NOT
/// reset the task to `todo`: the caller has just set it to `blocked`
/// and that status must stick. It only marks the execution `cancelled`
/// and stamps `finished_at`. Releasing the pane / cube lease is the
/// caller's job (it needs the engine app's completion handler, which
/// the DB layer can't reach).
fn cancel_live_execution_for_block_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
    now_epoch: &str,
) -> Result<Option<WorkExecution>> {
    let Some(live) = query_live_execution_for_work_item(conn, work_item_id)? else {
        return Ok(None);
    };
    exec_tail::preserve_execution_workspace_preference(conn, &live.id)?;
    conn.execute(
        "UPDATE work_executions
         SET status = 'cancelled',
             finished_at = ?2,
             cancel_reason = 'dependency blocked'
         WHERE id = ?1",
        params![live.id, now_epoch],
    )?;
    let updated = query_execution(conn, &live.id)?
        .with_context(|| format!("execution vanished after block-cancel: {}", live.id))?;
    stage_execution_terminal(pending, conn, &live.id, work_item_id)?;
    if matches!(
        live.kind,
        ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::InvestigationImplementation
            | ExecutionKind::RevisionImplementation
    ) && let Some(task) = query_task(conn, work_item_id)?.filter(crate::prerequisite_wait::can_wait)
    {
        crate::task_status_audit::execute(
            conn,
            "cancel_live_execution_for_block_in_tx",
            "engine",
            "UPDATE tasks SET autostart = 1 WHERE id = ?1",
            [&task.id],
        )?;
        crate::prerequisite_question::queue_continuation_for_execution(
            conn,
            &task,
            &live.id,
            ExecutionStatus::WaitingDependency,
        )?;
    }
    tracing::info!(
        work_item_id,
        execution_id = %live.id,
        "engine: cancelled live execution because its dependent transitioned to blocked",
    );
    // Canonical terminalization trace — see `WorkDb::mark_execution_orphaned`
    // in executions_runs.rs. This cancels a genuinely *live* execution, so
    // it is exactly the shape of transition the ack-timeout / stale-reap
    // contradiction needs traced to be attributable.
    tracing::warn!(
        execution_id = %live.id,
        work_item_id = %work_item_id,
        from_status = %live.status,
        to_status = %updated.status,
        reason = "dependent transitioned to blocked",
        "execution terminalized: block cancel",
    );
    Ok(Some(updated))
}

/// Declare a single `relation` edge from `dependent_id` to
/// `prerequisite_id` **inside an existing transaction**, applying the
/// same validation [`WorkDb::add_dependency`] does (same-product, no
/// self-edge, no cycle) plus the engine auto-block. Returns the new
/// edge and any execution that had to be cancelled because the new
/// gate pushed an actively-running dependent into `blocked`.
///
/// Shared by the public `add_dependency` method and the create-time
/// `--depends-on` path (`insert_task_in_tx` / `insert_chore_in_tx`),
/// so a dependency declared atomically at create time gates dispatch
/// identically to one added afterwards.
pub fn add_dependency_edge_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    relation: &str,
    now_epoch: &str,
) -> Result<(WorkItemDependency, Option<WorkExecution>)> {
    add_dependency_edge_in_tx_as_actor(
        pending,
        conn,
        dependent_id,
        prerequisite_id,
        relation,
        now_epoch,
        "engine",
    )
}

/// Run a dependency-table mutation with `task_status_audit_context` populated
/// so triggers on `work_item_dependencies` (such as gatekeeper operator-edit
/// supersession) distinguish human/boss writes from engine-internal ones.
/// Clears the context before returning so subsequent `task_status_audit::execute`
/// calls in the same transaction do not collide on the singleton row.
pub(crate) fn with_dependency_audit_context<T>(
    conn: &Connection,
    basis: &str,
    actor: &str,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    conn.execute(
        "INSERT INTO task_status_audit_context (basis, actor) VALUES (?1, ?2)",
        params![basis, actor],
    )?;
    let outcome = f();
    let clear = conn.execute("DELETE FROM task_status_audit_context", []);
    match (outcome, clear) {
        (Ok(value), Ok(_)) => Ok(value),
        (Err(err), _) => Err(err),
        (Ok(_), Err(err)) => Err(err.into()),
    }
}

pub(crate) fn insert_validated_dependency_edge(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    relation: &str,
    now_epoch: &str,
) -> Result<WorkItemDependency> {
    // All of the validation below — the archived-prerequisite rejection,
    // the same-product check, and the cycle check — only makes sense for a
    // genuinely NEW edge. `WorkDb::add_dependency` documents idempotent
    // re-add of an existing edge, and the materializer re-applies a design
    // proposal's full edge set (including ones a deduped handle already
    // established) on every populate; running e.g. `product_id_for_work_item`
    // against a prerequisite that has since been archived (tombstoned) would
    // itself fail with "unknown task" even though the edge needs no new
    // validation at all. Skipping validation entirely for a pre-existing
    // edge keeps both call sites a clean no-op.
    let edge_already_exists = deps::query_edge(conn, dependent_id, prerequisite_id, relation)?.is_some();
    if !edge_already_exists {
        if matches!(
            deps::lookup_work_item_status_for_gating(conn, prerequisite_id)?.as_deref(),
            Some("archived")
        ) {
            bail!(
                "cannot add dependency on archived work item {prerequisite_id}: archived work items cannot be prerequisites"
            );
        }
        // Both ids must resolve and live in the same product. Cross-
        // product edges are tracked separately (see proj_18a2bbe20fc03718_8).
        let dependent_product = product_id_for_work_item(conn, dependent_id)?;
        let prerequisite_product = product_id_for_work_item(conn, prerequisite_id)?;
        if dependent_product != prerequisite_product {
            bail!(
                "dependency edges must stay within a single product; cross-product edges are tracked in proj_18a2bbe20fc03718_8"
            );
        }
    }
    let (edge, _outcome): (WorkItemDependency, EdgeInsertOutcome) =
        deps::insert_edge(conn, dependent_id, prerequisite_id, relation, now_epoch)?;
    Ok(edge)
}

/// Actor attribution for the two status writes performed by
/// [`apply_new_edge_effects`].
pub(crate) struct EdgeEffectActors<'a> {
    /// Actor recorded when resolving a matching open link-prerequisite question.
    pub(crate) resolve: &'a str,
    /// Actor recorded when auto-blocking the dependent on an unfinished prerequisite.
    pub(crate) block: &'a str,
}

/// Apply the post-insert side effects of a new dependency edge in the required
/// order: resolve any matching open link-prerequisite question before the
/// engine auto-block (which skips an already-blocked dependent), then queue
/// the continuation and stamp the answered-waiting marker after any live
/// worker is reaped.
pub(crate) fn apply_new_edge_effects(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    relation: &str,
    now_epoch: &str,
    actors: EdgeEffectActors<'_>,
) -> Result<Option<WorkExecution>> {
    // A worker that asked "wait for <prerequisite>?" is answered by this edge.
    // Resolve it first: the auto-block below skips an already-blocked dependent.
    let resolved_link_question = if relation == RELATION_BLOCKS {
        crate::prerequisite_edge_resolution::resolve_matching_link_question(
            conn,
            dependent_id,
            prerequisite_id,
            now_epoch,
            actors.resolve,
        )?
    } else {
        None
    };
    // Auto-block (Q4): if the new edge introduces a gating prereq, flip
    // the dependent to `blocked` and (defect #2) reap any live worker.
    let reaped = maybe_engine_block_dependent_as_actor(pending, conn, dependent_id, now_epoch, actors.block)?;
    if let Some(question) = resolved_link_question {
        crate::prerequisite_edge_resolution::queue_after_edge(conn, dependent_id, &question)?;
        crate::prerequisite_question::stamp_answered_waiting(conn, dependent_id)?;
    }
    Ok(reaped)
}

/// Return the unfinished chain-root id a follow-up must wait for, or an empty
/// list when the originating work item (walking up to its chain root if
/// `origin_id` is a revision) is already satisfied (`done`, `archived`,
/// deleted, or missing).
///
/// Unlike `attentions::resolve_unfinished_source`, this helper checks only
/// local DB status and does not probe live GitHub PR state: its callers
/// (`create_task_from_deferred_scope_attention` and
/// `materialize_held_scope_findings`) run inside a DB transaction without a
/// `PrStateChecker`, and the engine's normal `done` transition will unblock
/// the follow-up once the origin merges. Attention-group approval probes live
/// PR state because an attention item can sit open after the PR merges on
/// GitHub before the local row flips to `done` (or while an `archived` origin
/// still has an open PR that needs a cross-product hold note).
pub(crate) fn unfinished_origin_dependency(conn: &Connection, origin_id: &str) -> Result<Vec<String>> {
    let root_id = chain_root(conn, origin_id)?;
    Ok(query_task(conn, &root_id)?
        .filter(|root| root.deleted_at.is_none() && !matches!(root.status, TaskStatus::Done | TaskStatus::Archived))
        .map(|root| vec![root.id])
        .unwrap_or_default())
}

pub(crate) fn add_dependency_edge_in_tx_as_actor(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    relation: &str,
    now_epoch: &str,
    actor: &str,
) -> Result<(WorkItemDependency, Option<WorkExecution>)> {
    let edge = insert_validated_dependency_edge(conn, dependent_id, prerequisite_id, relation, now_epoch)?;
    let reaped = apply_new_edge_effects(
        pending,
        conn,
        dependent_id,
        prerequisite_id,
        relation,
        now_epoch,
        EdgeEffectActors {
            resolve: actor,
            block: actor,
        },
    )?;
    Ok((edge, reaped))
}

/// Outcome of evaluating a dependent for dependency unblock and prerequisite
/// decision reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyUnblockOutcome {
    /// No change was made (not blocked, still gated, or not engine-owned).
    Nothing,
    /// An obsolete prerequisite decision card was reconciled (withdrawn or
    /// answered), but the dependent itself was not unblocked for dispatch
    /// (e.g. another hold, another prerequisite, or a queued decision remains).
    DecisionReconciled,
    /// The dependent was unblocked (all gating prerequisites satisfied).
    Unblocked,
}

impl DependencyUnblockOutcome {
    pub fn is_unblocked(self) -> bool {
        self == Self::Unblocked
    }
}

/// Flip a dependent off `blocked` if (a) its current status is
/// `blocked`, (b) the block was engine-owned — either
/// `blocked_reason = 'dependency'` (the authoritative signal set by
/// [`maybe_engine_block_dependent`]) or, for items that pre-date that
/// column, `blocked_reason IS NULL AND last_status_actor = 'engine'`
/// — and (c) no gating prereqs remain. Items blocked for other reasons
/// (merge_conflict, ci_failure) or manually by a human are left alone.
/// Restores `in_review` when the item already belongs there (a delivered
/// primary PR, or a revision whose implementation has completed); otherwise
/// `todo`.
///
/// Returns [`DependencyUnblockOutcome::Unblocked`] when an unblock was
/// written, [`DependencyUnblockOutcome::DecisionReconciled`] when an obsolete
/// prerequisite decision card was withdrawn/resolved while another hold or
/// gate kept the item from unblocking, or [`DependencyUnblockOutcome::Nothing`]
/// when the item was skipped. This lets callers (and the periodic dep-unblock
/// sweep) distinguish a real unblock from a card-only reconciliation or a
/// no-op without scanning the DB a second time.
///
/// Emits a `tracing::info!` line on each successful unblock so the
/// chain `prereq → done → dependent unblocked` is visible after the
/// fact in the engine log — without it, an auto-unblock that races
/// past a sleeping observer is invisible and the next bug report
/// degenerates into "did the cascade fire or not?".
pub fn maybe_engine_unblock_dependent(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent_id: &str,
    now_epoch: &str,
) -> Result<DependencyUnblockOutcome> {
    maybe_engine_unblock_dependent_as_actor(pending, conn, dependent_id, now_epoch, "engine")
}

pub(crate) fn maybe_engine_unblock_dependent_as_actor(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent_id: &str,
    now_epoch: &str,
    actor: &str,
) -> Result<DependencyUnblockOutcome> {
    let reconcile_outcome = crate::prerequisite_decisions::reconcile(pending, conn, dependent_id, now_epoch)?;
    if dependent_id.starts_with("task_")
        && deps::clear_satisfied_same_chain_revision_edges_for_dependent(conn, dependent_id)? > 0
    {
        stage_task_board_change(pending, conn, dependent_id)?;
    }
    let current = match deps::lookup_work_item_status(conn, dependent_id)? {
        Some(s) => s,
        None => return Ok(DependencyUnblockOutcome::Nothing),
    };
    if current != "blocked" {
        return Ok(reconcile_outcome);
    }
    // Guard: only auto-unblock if the engine was responsible for the block.
    // For tasks, `blocked_reason = 'dependency'` is the canonical signal —
    // it is set atomically by `maybe_engine_block_dependent` and never set
    // by any human-facing update path.  Accept `blocked_reason IS NULL AND
    // last_status_actor = 'engine'` as a fallback for rows that were
    // auto-blocked before the blocked_reason column existed.
    // For projects (no blocked_reason column), fall back to the actor check.
    //
    // A canonical dependency block is owned by this cascade even when a
    // progression verb installed it. For legacy blocks with no reason, only
    // an engine actor permits automatic release; other reasons stay untouched.
    let previous_actor = lookup_last_status_actor(conn, dependent_id)?;
    let engine_owned = previous_actor
        .as_deref()
        .and_then(|a| a.parse::<StatusActor>().ok())
        .is_some_and(StatusActor::is_engine_cascade);
    let eligible = if dependent_id.starts_with("task_") {
        match lookup_blocked_reason(conn, dependent_id)?.as_deref() {
            Some("dependency") => true,
            None => engine_owned,
            _ => false, // merge_conflict, ci_failure, etc. — different cascade owners
        }
    } else {
        engine_owned
    };
    if !eligible {
        return Ok(reconcile_outcome);
    }
    let gating = deps::gating_prereqs_for(conn, dependent_id)?;
    if !gating.is_empty() {
        return Ok(reconcile_outcome);
    }
    if dependent_id.starts_with("proj_") {
        write_engine_project_status(conn, dependent_id, ProjectStatus::Planned, now_epoch)?;
    } else if dependent_id.starts_with("task_") {
        write_task_status_as_actor(
            conn,
            dependent_id,
            if crate::dispatch_admission::delivered_or_completed(conn, dependent_id)? {
                TaskStatus::InReview
            } else {
                TaskStatus::Todo
            },
            now_epoch,
            "maybe_engine_unblock_dependent",
            actor,
        )?;
    }
    // Clear blocked_reason so it doesn't linger on a todo row.
    if dependent_id.starts_with("task_") {
        crate::task_status_audit::execute(
            conn,
            "maybe_engine_unblock_dependent",
            actor,
            "UPDATE tasks SET blocked_reason = NULL
             WHERE id = ?1 AND deleted_at IS NULL",
            [dependent_id],
        )?;
        super::prerequisite_question::clear_answered_waiting(conn, dependent_id)?;
        stage_task_board_change(pending, conn, dependent_id)?;
    }
    tracing::info!(
        dependent_id,
        "engine: auto-unblocked dependent — all gating prereqs satisfied",
    );
    // Atomically create or promote the execution to `ready` so the
    // coordinator can dispatch this task on the next kick. Without
    // this, the `waiting_dependency` execution that was created when
    // the chore was first blocked would never be promoted to `ready`
    // unless an external event (frontend request, reconciler kick)
    // happened to trigger `reconcile_product_executions`. Only applies
    // to task_ ids; projects don't have `work_executions` rows.
    //
    // Guard: if a live execution (running/waiting_human) is already
    // attached to this work item — possible when a worker was dispatched
    // during the gated window via a timing race — skip the reconcile.
    // Creating or promoting a `ready` execution on top of a live one
    // would let the dispatcher spawn a second worker for the same row.
    if dependent_id.starts_with("task_") && !crate::dispatch_admission::delivered_or_completed(conn, dependent_id)? {
        let live = query_live_execution_for_work_item(conn, dependent_id)?;
        if live.is_none() {
            let kind = execution_kind_for_work_item(conn, dependent_id)?;
            let mut reconcile_result = ExecutionReconcileResult::default();
            if kind == ExecutionKind::RevisionImplementation {
                // Route through the revision-aware reconciler instead of
                // blindly minting a `ready` row: a revision whose chain
                // root's PR already merged/closed while this dependency
                // gate was still blocking it is moot, and
                // `reconcile_revision_execution`'s dispatch-time catch-up
                // gate is what catches that and archives the revision
                // (with a stray-execution cleanup of its own) instead of
                // leaving a `ready` execution stranded on a row that's
                // about to be archived out from under it.
                if let Some(task) = query_task(conn, dependent_id)? {
                    reconcile_revision_execution(pending, conn, &mut reconcile_result, &task)?;
                }
            } else {
                reconcile_work_item_execution(conn, &mut reconcile_result, dependent_id, kind, ExecutionStatus::Ready)?;
            }
            if reconcile_result
                .created
                .iter()
                .chain(reconcile_result.updated.iter())
                .any(|e| e.status == ExecutionStatus::Ready)
            {
                pending.push(Event::DispatchReady);
            }
        } else {
            tracing::info!(
                dependent_id,
                live_execution_id = %live.as_ref().map(|e| e.id.as_str()).unwrap_or(""),
                "gate-clear: skipping ready-promotion — live execution already attached",
            );
        }
    }
    Ok(DependencyUnblockOutcome::Unblocked)
}

/// Walk every `blocks` dependent of `prereq_id` and run the
/// auto-unblock check when the prereq has just reached a satisfied
/// status. Non-satisfying transitions (e.g. a prereq dragged from
/// `done` back to `backlog`) intentionally do *not* re-block the
/// dependent: a row that has already been unblocked may be running
/// or in `in_review`, and yanking it back to `blocked` from under
/// a worker would lose state. The dispatcher's `gating_prereqs_for`
/// check is the safety net — a regressed prereq immediately re-gates
/// any future dispatch of its dependents — so the cascade can stay
/// purely additive.
pub fn cascade_dependents_after_prereq_status_change(
    pending: &mut PendingEvents,
    conn: &Connection,
    prereq_id: &str,
    new_prereq_status: &str,
    now_epoch: &str,
) -> Result<()> {
    // A conflict fix parks same-chain writers whose tasks are not `blocked`
    // (restarted `in_review`, released `active`), so the dependents walk below
    // never visits them; wake them directly.
    super::revision_sequencing::wake_writers_after_conflict_change(pending, conn, prereq_id)?;
    // Fire the cascade when the prereq reaches any status that *might*
    // satisfy at least one class of dependent:
    //   - `done` / `archived` satisfy all dependents (standard rule).
    //   - `in_review` satisfies revision dependents specifically
    //     (the PR is open; the revision can push to it).
    //   - `blocked` does not satisfy by status, but a same-chain
    //     revision that has dead-halted is no longer a live writer
    //     (`gating_prereqs_for` / `live_chain_writer_sql`). Re-evaluate
    //     so a persisted `blocked: dependency` edge unblocks when its
    //     writer dies. Still-live blocked writers keep gating.
    //
    // `maybe_engine_unblock_dependent` re-evaluates each dependent's
    // full gating list via `gating_prereqs_for`, which is revision-
    // aware, so non-revision dependents are not inadvertently unblocked
    // by an `in_review` or `blocked` transition.
    let might_satisfy =
        deps::status_satisfies(new_prereq_status) || new_prereq_status == "in_review" || new_prereq_status == "blocked";
    if !might_satisfy {
        return Ok(());
    }
    let dependents = deps::dependents_of(conn, prereq_id, Some("blocks"))?;
    let parked_items = waiting_work_items_blocked_on(conn, prereq_id)?;
    for cleared_dependent_id in deps::clear_satisfied_same_chain_revision_edges_for_prereq(conn, prereq_id)? {
        stage_task_board_change(pending, conn, &cleared_dependent_id)?;
    }
    if deps::status_satisfies(new_prereq_status) {
        deps::drop_stale_blocks_edges(conn, prereq_id)?;
    }
    let mut visited = std::collections::HashSet::new();
    for edge in dependents {
        if visited.insert(edge.dependent_id.clone()) {
            repair_stale_dependency_graph(pending, conn, &edge.dependent_id, now_epoch)?;
        }
    }
    for work_item_id in parked_items {
        if visited.insert(work_item_id.clone()) {
            repair_stale_dependency_graph(pending, conn, &work_item_id, now_epoch)?;
        }
    }
    Ok(())
}

/// Distinct work items that currently have a `waiting_dependency` execution
/// parked with `dispatch_wait_blocker_id = prereq_id`. Capturing these
/// alongside `work_item_dependencies` dependents ensures an execution rejected
/// at host selection for `prereq_id` is always revisited when `prereq_id`
/// settles, even if the edge was already cleared.
fn waiting_work_items_blocked_on(conn: &Connection, prereq_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT work_item_id FROM work_executions
         WHERE status = 'waiting_dependency'
           AND kind <> 'progression'
           AND dispatch_wait_blocker_id = ?1
         ORDER BY work_item_id ASC",
    )?;
    let rows = stmt
        .query_map([prereq_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Re-queue every eligible `waiting_dependency` execution on `work_item_id`
/// once all of its gating prerequisites are satisfied, and emit
/// `Event::DispatchReady` so the next drain pass picks them up immediately.
///
/// Covers every execution kind — including pre-merge / post-merge review-batch
/// members (`pr_review`, `pr_review_guide`) on `in_review` or `done` tasks
/// whose single-shot `autostart` flag was already consumed by implementation —
/// and parked writers on `active` / `in_review` / `todo` tasks.
///
/// When another prerequisite still gates `work_item_id`, refreshes any stale
/// `dispatch_wait_blocker_id` that pointed at a now-satisfied prerequisite so
/// diagnose, CLI, and cards keep naming a live blocker.
pub(crate) fn wake_waiting_executions_for_unblocked_item(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
) -> Result<usize> {
    let waiting: Vec<WorkExecution> = {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {} FROM work_executions we
             WHERE we.work_item_id = ?1
               AND we.status = 'waiting_dependency'
               AND we.kind <> 'progression'
             ORDER BY we.created_at ASC, we.id ASC",
            crate::executions_runs::EXECUTION_COLUMNS
        ))?;
        let rows = stmt.query_map([work_item_id], map_execution)?;
        collect_rows(rows)?
    };
    if waiting.is_empty() {
        return Ok(0);
    }

    let gating = deps::gating_prereqs_for(conn, work_item_id)?;
    if !gating.is_empty() {
        let next_blocker = gating[0].as_str();
        let now = now_string();
        let reason = boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_WAITING_DEPENDENCY;
        for exec in &waiting {
            let needs_refresh = exec.dispatch_wait_reason.as_deref() == Some(reason)
                && exec
                    .dispatch_wait_blocker_id
                    .as_deref()
                    .is_none_or(|id| !gating.iter().any(|g| g == id));
            if needs_refresh {
                conn.execute(
                    "UPDATE work_executions
                     SET dispatch_wait_blocker_id = ?2,
                         dispatch_wait_since = ?3
                     WHERE id = ?1 AND status = 'waiting_dependency'",
                    params![exec.id, next_blocker, now],
                )?;
            }
        }
        return Ok(0);
    }

    let Some(task) = query_task(conn, work_item_id)? else {
        return Ok(0);
    };
    if task.status == TaskStatus::Archived
        || parking::is_parked(conn, work_item_id)?
        || !parking::upkeep_eligible(conn, work_item_id)?
    {
        return Ok(0);
    }

    let non_auto_work = work_item_is_human_driven(conn, work_item_id)? || work_item_is_deferred(conn, work_item_id)?;
    let mut has_live_or_ready_writer: Option<bool> = None;
    let mut project_order_blocked: Option<bool> = None;
    let mut promoted = 0usize;
    let mut promoted_ready = false;

    for exec in &waiting {
        if matches!(exec.kind, ExecutionKind::PrReview | ExecutionKind::PrReviewGuide) {
            let batch_status: Option<String> = conn
                .query_row(
                    "SELECT b.status FROM pr_review_batch_members m
                     JOIN pr_review_batches b ON b.id = m.batch_id
                     WHERE m.execution_id = ?1",
                    [&exec.id],
                    |row| row.get(0),
                )
                .optional()?;
            if matches!(batch_status.as_deref(), Some("completed" | "failed")) {
                continue;
            }
            if let Some(ready) = update_execution_status(conn, &exec.id, ExecutionStatus::Ready)? {
                stage_execution_status_changed(pending, &ready);
                promoted += 1;
                promoted_ready = true;
            }
            continue;
        }

        if non_auto_work {
            continue;
        }
        let parked_by_dispatch_gate = exec.dispatch_wait_blocker_id.is_some();
        match task.status {
            TaskStatus::Done | TaskStatus::Archived | TaskStatus::Blocked => continue,
            TaskStatus::Todo => {
                if !task.autostart && !parked_by_dispatch_gate {
                    continue;
                }
                let blocked_by_order = match project_order_blocked {
                    Some(v) => v,
                    None => {
                        let v = super::queued_wait::project_order_head(conn, &task)?.is_some();
                        project_order_blocked = Some(v);
                        v
                    }
                };
                if blocked_by_order {
                    continue;
                }
            }
            TaskStatus::Active => {}
            TaskStatus::InReview => {
                if exec.kind != ExecutionKind::RevisionImplementation && !parked_by_dispatch_gate {
                    continue;
                }
            }
        }

        let writer_occupied = match has_live_or_ready_writer {
            Some(v) => v,
            None => {
                let v: bool = conn.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM work_executions
                         WHERE work_item_id = ?1
                           AND kind NOT IN ('progression', 'pr_review', 'pr_review_guide')
                           AND status IN ('ready', 'claimed', 'running', 'waiting_human')
                     )",
                    [work_item_id],
                    |row| row.get(0),
                )?;
                has_live_or_ready_writer = Some(v);
                v
            }
        };
        if writer_occupied {
            continue;
        }

        let target_status = if task.status == TaskStatus::Todo && !parked_by_dispatch_gate {
            if crate::dispatch_admission::automatic_ready_admission_available(conn, work_item_id, &exec.kind, None)? {
                ExecutionStatus::Ready
            } else {
                ExecutionStatus::Queued
            }
        } else {
            ExecutionStatus::Ready
        };

        if let Some(updated) = update_execution_status(conn, &exec.id, target_status)? {
            let updated = if updated.status == ExecutionStatus::Queued {
                crate::dispatch_admission::apply_admission_wait(conn, updated)?
            } else {
                crate::dispatch_admission::note_main_pool_occupancy_delta(1);
                promoted_ready = true;
                updated
            };
            stage_execution_status_changed(pending, &updated);
            promoted += 1;
            has_live_or_ready_writer = Some(true);
        }
    }

    if promoted > 0 {
        stage_task_board_change(pending, conn, work_item_id)?;
        if promoted_ready {
            pending.push(Event::DispatchReady);
        }
        tracing::info!(
            work_item_id,
            promoted,
            "engine: re-queued waiting_dependency execution(s) after gating prerequisite satisfied",
        );
    }
    Ok(promoted)
}

/// Drop finished waits and same-chain owner↔revision cycles on `work_item_id`,
/// unblock when gating is now empty, re-queue any eligible parked executions,
/// and cancel a leftover waiting execution the item will not auto-start. Also
/// repairs the other end of each dropped edge.
pub(crate) fn repair_stale_dependency_graph(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
    now_epoch: &str,
) -> Result<DependencyUnblockOutcome> {
    Ok(repair_stale_dependency_graph_with_wakes(pending, conn, work_item_id, now_epoch)?.0)
}

/// Like [`repair_stale_dependency_graph`], also returning the number of
/// `waiting_dependency` executions re-queued on `work_item_id` (and any
/// repaired peers).
pub(crate) fn repair_stale_dependency_graph_with_wakes(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
    now_epoch: &str,
) -> Result<(DependencyUnblockOutcome, usize)> {
    let mut peers = Vec::new();
    for edge in deps::list_edges_touching(conn, work_item_id)? {
        if edge.relation != deps::RELATION_BLOCKS {
            continue;
        }
        if !deps::edge_is_stale(conn, &edge.dependent_id, &edge.prerequisite_id)? {
            continue;
        }
        let peer = if edge.dependent_id == work_item_id {
            edge.prerequisite_id
        } else {
            edge.dependent_id
        };
        if !peers.contains(&peer) {
            peers.push(peer);
        }
    }
    let _dropped = deps::drop_stale_blocks_edges(conn, work_item_id)?;
    let outcome = maybe_engine_unblock_dependent(pending, conn, work_item_id, now_epoch)?;
    let mut woke = wake_waiting_executions_for_unblocked_item(pending, conn, work_item_id)?;
    cancel_ineligible_waiting_occupancy(pending, conn, work_item_id)?;
    for peer in peers {
        maybe_engine_unblock_dependent(pending, conn, &peer, now_epoch)?;
        woke += wake_waiting_executions_for_unblocked_item(pending, conn, &peer)?;
        cancel_ineligible_waiting_occupancy(pending, conn, &peer)?;
    }
    Ok((outcome, woke))
}

fn waiting_occupancy_should_promote(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let Some(task) = query_task(conn, work_item_id)? else {
        return Ok(false);
    };
    if work_item_is_human_driven(conn, work_item_id)?
        || work_item_is_deferred(conn, work_item_id)?
        || !parking::upkeep_eligible(conn, work_item_id)?
    {
        return Ok(false);
    }
    Ok(task.autostart
        && matches!(
            task.status,
            TaskStatus::Todo | TaskStatus::Active | TaskStatus::Blocked | TaskStatus::InReview
        ))
}

/// Cancel a leftover never-started wait once gating is empty and the item
/// will not auto-start. Eligible todo/autostart rows keep the wait so the
/// promote sweep can turn it into a ready worker.
fn cancel_ineligible_waiting_occupancy(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
) -> Result<bool> {
    // Parking owns the waiting execution of a parked item and un-park
    // reconciliation promotes it; cancelling it here would leave nothing to
    // promote.
    if !deps::gating_prereqs_for(conn, work_item_id)?.is_empty() || parking::is_parked(conn, work_item_id)? {
        return Ok(false);
    }
    let Some(exec) = query_latest_execution_for_work_item(conn, work_item_id)? else {
        return Ok(false);
    };
    if exec.status != ExecutionStatus::WaitingDependency {
        return Ok(false);
    }
    if waiting_occupancy_should_promote(conn, work_item_id)? {
        return Ok(false);
    }
    crate::executions_runs::cancel_execution_in_tx(
        conn,
        pending,
        &exec.id,
        crate::executions_runs::CancelExecutionOpts {
            reason: Some("leftover wait after finished dependencies were dropped".into()),
            queued_only: true,
            record_failure_reason: false,
        },
    )?;
    tracing::info!(
        work_item_id,
        execution_id = %exec.id,
        "engine: cancelled leftover waiting execution after dependency repair"
    );
    Ok(true)
}

/// Merge-time hook for the non-blocking `merge_order` relation: when a PR
/// merges, order the pair for every in-flight `merge_order` sibling of the
/// just-merged item. Those siblings become the "later" PRs of their pairing
/// and, when they next forward-port onto the moved base, must do so
/// preservingly — the forward-port brief stamps a sibling-specific
/// preservation clause (see `boss_engine::runner`) and the both-parents deletion
/// tripwire (`boss_engine::merge_parent_deletion`) verifies it.
///
/// This is observability-only (no status change, never gates dispatch): the
/// durable "contract" is the `merge_order` edge itself plus the merged
/// sibling's `done` status. Emitting the ordering decision at merge time
/// makes it visible after the fact in the engine log. Returns the count of
/// in-flight siblings that now owe a preserving forward-port.
pub(crate) fn record_merge_order_on_merge(conn: &Connection, merged_id: &str) -> Result<usize> {
    let mut later_count = 0usize;
    for sibling in deps::merge_order_siblings(conn, merged_id)? {
        let status = deps::lookup_work_item_status(conn, &sibling.sibling_id)?;
        let in_flight = matches!(status.as_deref(), Some(s) if s != "done" && s != "archived");
        if in_flight {
            later_count += 1;
            tracing::info!(
                merged_first = merged_id,
                later_sibling = %sibling.sibling_id,
                "merge_order: overlap partner merged; sibling PR is now the later side and must forward-port preservingly",
            );
        }
    }
    Ok(later_count)
}

/// Internal write used by project auto-block / unblock paths. It stamps the
/// current actor/basis and appends the matching status audit in the caller's
/// transaction. `done` is deliberately outside this writer's authority.
///
/// Takes a typed [`ProjectStatus`] rather than a bare `&str` — the
/// engine previously routed both task and project auto-block/unblock
/// writes through one shared `&str`-typed function keyed off id
/// prefix, and nothing stopped a `TaskStatus` literal (`"todo"`) from
/// being handed to the `proj_` branch. That produced a real incident:
/// `maybe_engine_unblock_dependent` wrote `"todo"` into
/// `projects.status`, which isn't a valid [`ProjectStatus`], and every
/// read of that product's projects thereafter hard-failed. Splitting
/// the writer by table means the *type* passed in is constrained to
/// the target table's vocabulary at the call site, not just validated
/// after the fact.
pub(crate) fn write_engine_project_status(
    conn: &Connection,
    project_id: &str,
    new_status: ProjectStatus,
    now_epoch: &str,
) -> Result<()> {
    if new_status == ProjectStatus::Done {
        bail!(
            "engine dependency cascades cannot mark projects done; completion requires an explicit operator or audited agent action"
        );
    }
    let Some(project) = query_project(conn, project_id)? else {
        return Ok(());
    };
    if project.status == new_status {
        return Ok(());
    }
    let basis = match new_status {
        ProjectStatus::Blocked => "dependency cascade found an unmet prerequisite",
        ProjectStatus::Planned => "dependency cascade found every prerequisite satisfied",
        ProjectStatus::Active | ProjectStatus::Archived => "engine dependency cascade status transition",
        ProjectStatus::Done => unreachable!("done rejected above"),
    };
    conn.execute(
        "UPDATE projects
         SET status = ?2, last_status_actor = 'engine', updated_at = ?3, status_basis = ?4
         WHERE id = ?1",
        params![project_id, new_status.as_str(), now_epoch, basis],
    )?;
    record_project_status_audit(
        conn,
        project_id,
        project.status,
        new_status,
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        basis,
        now_epoch,
    )?;
    Ok(())
}

/// Task-table counterpart of [`write_engine_project_status`]. See that
/// function's doc comment for why this is split by table and typed by
/// [`TaskStatus`] rather than a bare `&str`.
pub(crate) fn write_task_status_as_actor(
    conn: &Connection,
    task_id: &str,
    new_status: TaskStatus,
    now_epoch: &str,
    basis: &str,
    actor: &str,
) -> Result<()> {
    crate::task_status_audit::execute(
        conn,
        basis,
        actor,
        "UPDATE tasks
         SET status = ?2, last_status_actor = ?4, updated_at = ?3
         WHERE id = ?1 AND deleted_at IS NULL",
        params![task_id, new_status.as_str(), now_epoch, actor],
    )?;
    Ok(())
}

/// Q4 case 1: refuse a manual move from `blocked` to anything else
/// while the row still has at least one unmet `blocks` prereq. The
/// alternative — letting the user override and run anyway —
/// recreates the original ambiguous "blocked" flag, which the design
/// explicitly rejects.
///
/// Manual moves *into* `blocked`, and any move when no edges gate
/// the row, are allowed.
pub(crate) fn refuse_manual_move_off_blocked_while_gated(
    conn: &Connection,
    work_item_id: &str,
    previous_status: &str,
    new_status: &str,
) -> Result<()> {
    if previous_status != "blocked" || new_status == "blocked" || new_status == "archived" {
        return Ok(());
    }
    let gating = deps::gating_prereqs_for(conn, work_item_id)?;
    if gating.is_empty() {
        return Ok(());
    }
    Err(GatedByPrerequisites {
        work_item_id: work_item_id.to_owned(),
        new_status: new_status.to_owned(),
        prerequisites: gating,
    }
    .into())
}

/// Typed marker for "this item is gated behind unmet prerequisites, so it
/// cannot leave `blocked`". A distinct type lets board gestures phrase the
/// refusal for the user by downcasting instead of matching message text; the
/// `Display` text is what CLI and log output show.
#[derive(Debug)]
pub struct GatedByPrerequisites {
    pub work_item_id: String,
    pub new_status: String,
    /// Ids of the unmet prerequisites.
    pub prerequisites: Vec<String>,
}

impl std::fmt::Display for GatedByPrerequisites {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot move {} to {}: gated by [{}] (use `boss <kind> depend rm` to remove)",
            self.work_item_id,
            self.new_status,
            self.prerequisites.join(", ")
        )
    }
}

impl std::error::Error for GatedByPrerequisites {}

pub(crate) fn lookup_blocked_reason(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    if work_item_id.starts_with("task_") {
        return conn
            .query_row(
                "SELECT blocked_reason FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(Into::into)
            .map(|opt| opt.flatten());
    }
    Ok(None)
}

pub(crate) fn lookup_last_status_actor(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    if work_item_id.starts_with("proj_") {
        return conn
            .query_row(
                "SELECT last_status_actor FROM projects WHERE id = ?1",
                params![work_item_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into);
    }
    if work_item_id.starts_with("task_") {
        return conn
            .query_row(
                "SELECT last_status_actor FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── slugify ─────────────────────────────────────────────────────────────

    #[test]
    fn slugify_lowercases_and_collapses_separators() {
        assert_eq!(slugify("  Hello,  World!! "), "hello-world");
    }

    #[test]
    fn slugify_simple_word_passes_through_lowercased() {
        assert_eq!(slugify("Dispatcher"), "dispatcher");
    }

    #[test]
    fn slugify_collapses_runs_of_non_alphanumerics_to_single_dash() {
        assert_eq!(slugify("a___b---c   d"), "a-b-c-d");
    }

    #[test]
    fn slugify_trims_leading_and_trailing_dashes() {
        assert_eq!(slugify("--foo--"), "foo");
        assert_eq!(slugify("!!!bar???"), "bar");
    }

    #[test]
    fn slugify_keeps_internal_digits() {
        assert_eq!(slugify("Boss Engine v2"), "boss-engine-v2");
    }

    #[test]
    fn slugify_all_punctuation_yields_empty_string() {
        assert_eq!(slugify("!!! ??? ..."), "");
    }

    // ── classify_id ─────────────────────────────────────────────────────────

    #[test]
    fn classify_id_recognises_each_prefix() {
        assert!(matches!(classify_id("prod_abc").unwrap(), ItemKind::Product));
        assert!(matches!(classify_id("proj_abc").unwrap(), ItemKind::Project));
        assert!(matches!(classify_id("task_abc").unwrap(), ItemKind::Task));
        assert!(matches!(classify_id("cmt_abc").unwrap(), ItemKind::Comment));
        assert!(matches!(classify_id("prgc_abc").unwrap(), ItemKind::Comparison));
    }

    #[test]
    fn classify_id_rejects_unknown_prefix() {
        // `ItemKind` has no `Debug`, so match rather than `unwrap_err()`.
        match classify_id("exec_abc") {
            Ok(_) => panic!("expected an error for an unknown prefix"),
            Err(err) => assert!(
                err.to_string().contains("unknown work item id format"),
                "unexpected error: {err}"
            ),
        }
        assert!(classify_id("").is_err());
    }
}
