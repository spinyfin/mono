//! Dispatch focus mode, DB half: persistence of the focus set, target
//! resolution, and the scope rule that decides whether a ready execution is
//! inside it. See `ExecutionCoordinator::drain_ready_queue` for where the
//! verdict is applied.
//!
//! Focus is an admission gate and nothing else. Nothing here writes to a
//! work item while resolving scope: scope is derived from project, product,
//! lineage and the durable explicit-launch flag. Clearing focus leaves every
//! row as it was.
//!
//! # The scope rule
//!
//! A work item is in scope when any of these holds:
//!
//! 1. its `project_id` is a focused project (a project's design seed task is
//!    an ordinary task with `project_id` set, so it counts as the project);
//! 2. its `product_id` is a focused product (any project, or none);
//! 3. it was explicitly started: `bossctl agents launch`, or its card moved
//!    to Doing on the board;
//! 4. its lineage roots in an in-scope item. A `revision` (including the
//!    review, CI-fix and merge-conflict revisions the engine mints) resolves
//!    through its parent chain; a `followup` (including a post-merge review
//!    followup) resolves through `origin_task_short_id` to the task it
//!    followed up. Both steps repeat, so a revision of a followup of an
//!    in-scope root is in scope.
//!
//! Executions whose `work_item_id` is not a task are attributed to the task
//! that owns them: a review-guide run to its series' root task, an
//! answer-agent run to the task owning the commented document or review guide, an automation triage run
//! to its product. A row that cannot be attributed to anything is out of
//! scope: focus mode admits only what it can prove is in scope.
//!
//! # Reviews of a revision's push
//!
//! A pre-merge review is keyed on the review-cycle root, the task that owns
//! the PR: the batch, its member `pr_review` executions and the review guide
//! all name that root, not the revision whose push they review. Rule 4 walks
//! up from an item, so a root reached that way never sees a launch recorded
//! on one of its revisions. The review is therefore also attributed to the
//! item that produced the reviewed head (`pr_review_batches.producing_work_item_id`):
//! it is in scope when either the root or that producing item is. Explicitly
//! launching a revision admits the review of what it pushes without admitting
//! the root or the root's other revisions.

use anyhow::Context;
use boss_protocol::{DispatchFocus, DispatchFocusTarget, DispatchFocusTargetKind, ExecutionKind, TaskKind};

use crate::feedback_target::resolve_feedback_target_on;
use crate::review_guide_sources::comparison_root_and_head_on;
use crate::*;

/// Metadata KV key holding the JSON-encoded [`DispatchFocus`].
const METADATA_KEY_DISPATCH_FOCUS: &str = "dispatch_focus";

/// Persist explicit launch intent inside the caller's admission transaction.
pub(crate) fn record_explicit_launch_on(conn: &Connection, work_item_id: &str) -> Result<()> {
    conn.execute("UPDATE tasks SET explicitly_launched = 1 WHERE id = ?1", [work_item_id])?;
    Ok(())
}

/// Resolves scope for a batch of work items against one focus set, memoising
/// per work item so a drain pass pays for each distinct item once.
struct ScopeResolver<'a> {
    conn: &'a Connection,
    focus: &'a DispatchFocus,
    memo: HashMap<String, bool>,
}

impl<'a> ScopeResolver<'a> {
    fn new(conn: &'a Connection, focus: &'a DispatchFocus) -> Self {
        Self {
            conn,
            focus,
            memo: HashMap::new(),
        }
    }

    fn in_scope(&mut self, work_item_id: &str) -> Result<bool> {
        if let Some(verdict) = self.memo.get(work_item_id) {
            return Ok(*verdict);
        }
        let verdict = self.resolve(work_item_id, 0)?;
        self.memo.insert(work_item_id.to_owned(), verdict);
        Ok(verdict)
    }

    /// Scope of one execution: its work item's, or, for a member of a
    /// pre-merge review batch, that of the item whose push the batch reviews.
    fn execution_in_scope(&mut self, execution: &WorkExecution) -> Result<bool> {
        if self.in_scope(&execution.work_item_id)? {
            return Ok(true);
        }
        if execution.kind != ExecutionKind::PrReview {
            return Ok(false);
        }
        let producing: Option<String> = self
            .conn
            .query_row(
                "SELECT b.producing_work_item_id
                 FROM pr_review_batch_members m
                 JOIN pr_review_batches b ON b.id = m.batch_id
                 WHERE m.execution_id = ?1 AND b.phase = 'pre_merge'
                   AND b.producing_work_item_id IS NOT NULL",
                [&execution.id],
                |row| row.get(0),
            )
            .optional()?;
        match producing {
            Some(producing) => self.in_scope(&producing),
            None => Ok(false),
        }
    }

    /// Scope of a pre-merge review of `cycle_root_id`'s PR at `head_sha`,
    /// through the items whose push a batch at that head reviews.
    fn reviewed_head_in_scope(&mut self, cycle_root_id: &str, head_sha: &str, depth: usize) -> Result<bool> {
        let producing: Vec<String> = {
            let mut statement = self.conn.prepare(
                "SELECT DISTINCT producing_work_item_id FROM pr_review_batches
                 WHERE cycle_root_id = ?1 AND phase = 'pre_merge' AND target_sha = ?2
                   AND producing_work_item_id IS NOT NULL",
            )?;
            statement
                .query_map(params![cycle_root_id, head_sha], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for producing in producing {
            if self.resolve(&producing, depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn resolve(&mut self, id: &str, depth: usize) -> Result<bool> {
        // Bounded like every other lineage walk: a cycle in corrupt data
        // resolves out of scope instead of looping.
        if depth > MAX_CHAIN_DEPTH {
            return Ok(false);
        }
        if id.starts_with("task_") {
            return self.task_in_scope(id, depth);
        }
        if id.starts_with("prod_") {
            return Ok(self.focus.product_ids.contains(id));
        }
        if id.starts_with("proj_") {
            return self.project_in_scope(id);
        }
        if id.starts_with("cmt_") {
            // An answer agent runs on a comment; attribute it to the task
            // that owns the commented artifact.
            return match comment_owner_on(self.conn, id)? {
                Some(owner_id) => self.resolve(&owner_id, depth + 1),
                None => Ok(false),
            };
        }
        if id.starts_with("prgc_") {
            let comparison = comparison_root_and_head_on(self.conn, id)?;
            return match comparison {
                // The guide describes one head of the root's PR, so it
                // follows the review of that head.
                Some(root) if !root.root_deleted => Ok(self.resolve(&root.root_task_id, depth + 1)?
                    || self.reviewed_head_in_scope(&root.root_task_id, &root.head_sha, depth)?),
                _ => Ok(false),
            };
        }
        // An automation triage run is keyed by the automation id.
        let automation = crate::automations::query_automation(self.conn, id)?;
        Ok(automation.is_some_and(|automation| self.focus.product_ids.contains(&automation.product_id)))
    }

    fn project_in_scope(&self, project_id: &str) -> Result<bool> {
        if self.focus.project_ids.contains(project_id) {
            return Ok(true);
        }
        let product_id: Option<String> = self
            .conn
            .query_row("SELECT product_id FROM projects WHERE id = ?1", [project_id], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(product_id.is_some_and(|product_id| self.focus.product_ids.contains(&product_id)))
    }

    fn task_in_scope(&mut self, task_id: &str, depth: usize) -> Result<bool> {
        // Point-read only the columns the scope rule uses: `resolve` recurses
        // through parents and origins, and mapping a full `Task` on each frame
        // costs several kilobytes of stack.
        let Some((product_id, project_id, kind, parent_task_id, origin_task_short_id, explicitly_launched)) = self
            .conn
            .query_row(
                "SELECT product_id, project_id, kind, parent_task_id, origin_task_short_id,
                        explicitly_launched
                 FROM tasks WHERE id = ?1",
                [task_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, bool>(5)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(false);
        };
        if explicitly_launched
            || self.focus.product_ids.contains(&product_id)
            || project_id
                .as_deref()
                .is_some_and(|project_id| self.focus.project_ids.contains(project_id))
        {
            return Ok(true);
        }
        // Walk each parent so an explicitly launched intermediate revision
        // also admits its descendants without admitting its unlaunched root.
        if kind == TaskKind::Revision.as_str()
            && let Some(parent) = parent_task_id.as_deref()
            && parent != task_id
            && self.resolve(parent, depth + 1)?
        {
            return Ok(true);
        }
        if let Some(origin_short_id) = origin_task_short_id {
            let origin: Option<String> = self
                .conn
                .query_row(
                    "SELECT id FROM tasks WHERE product_id = ?1 AND short_id = ?2
                     ORDER BY deleted_at IS NOT NULL, created_at LIMIT 1",
                    params![product_id, origin_short_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(origin_id) = origin
                && origin_id != task_id
                && self.resolve(&origin_id, depth + 1)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The task that owns the artifact a comment is on, through the same
/// feedback-target resolution the answer-agent spawn path uses. Answer agents
/// only spawn for design/investigation-owned `pr_doc` comments and
/// `pr_review_guide` comments; every other artifact has no owner. Shared by
/// focus scope resolution and the explicit answer-agent launch so both
/// attribute a comment to the same task.
pub(crate) fn comment_owner_on(conn: &Connection, comment_id: &str) -> Result<Option<String>> {
    let comment: Option<(String, String)> = conn
        .query_row(
            "SELECT artifact_kind, artifact_id FROM work_comments WHERE id = ?1",
            [comment_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((kind, artifact_id)) = comment else {
        return Ok(None);
    };
    Ok(resolve_feedback_target_on(conn, &kind, &artifact_id)?.map(|target| target.owner_task_id().to_owned()))
}

/// Display names of `focus`, projects first then products, in id order.
/// Missing rows are skipped so a stale id does not become a blank name in
/// the wait caption.
pub(crate) fn focus_target_names_for(conn: &Connection, focus: &DispatchFocus) -> Result<Vec<String>> {
    if !focus.is_active() {
        return Ok(Vec::new());
    }
    let project_ids = serde_json::to_string(&focus.project_ids.iter().collect::<Vec<_>>())?;
    let product_ids = serde_json::to_string(&focus.product_ids.iter().collect::<Vec<_>>())?;
    let mut stmt = conn.prepare(
        "SELECT name FROM (
             SELECT 0 AS ord, p.id AS sort_id, p.name AS name
             FROM projects p
             WHERE p.id IN (SELECT value FROM json_each(?1))
               AND TRIM(p.name) != ''
             UNION ALL
             SELECT 1, pr.id, COALESCE(NULLIF(TRIM(pr.name), ''), pr.slug)
             FROM products pr
             WHERE pr.id IN (SELECT value FROM json_each(?2))
         )
         WHERE name IS NOT NULL AND TRIM(name) != ''
         ORDER BY ord, sort_id",
    )?;
    let names = stmt
        .query_map(params![project_ids, product_ids], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(names)
}

/// The persisted focus set against an open connection or transaction.
pub(crate) fn load_dispatch_focus_on(conn: &Connection) -> Result<DispatchFocus> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [METADATA_KEY_DISPATCH_FOCUS],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(raw) if !raw.trim().is_empty() => {
            serde_json::from_str(&raw).with_context(|| format!("unreadable persisted dispatch focus: {raw}"))
        }
        _ => Ok(DispatchFocus::default()),
    }
}

/// Whether `work_item_id` is inside `focus` against an open connection.
/// An inactive focus contains everything.
pub(crate) fn work_item_in_dispatch_focus_on(
    conn: &Connection,
    work_item_id: &str,
    focus: &DispatchFocus,
) -> Result<bool> {
    if !focus.is_active() {
        return Ok(true);
    }
    ScopeResolver::new(conn, focus).in_scope(work_item_id)
}

/// Whether a pre-merge review of `cycle_root_id`'s PR is inside `focus`:
/// the root is, or the item whose push is being reviewed is (see the module
/// documentation). `producing_work_item_id` is `None` when the root itself
/// produced the head. An inactive focus contains everything.
pub(crate) fn pre_merge_review_in_dispatch_focus_on(
    conn: &Connection,
    cycle_root_id: &str,
    producing_work_item_id: Option<&str>,
    focus: &DispatchFocus,
) -> Result<bool> {
    if !focus.is_active() {
        return Ok(true);
    }
    let mut resolver = ScopeResolver::new(conn, focus);
    if resolver.in_scope(cycle_root_id)? {
        return Ok(true);
    }
    match producing_work_item_id {
        Some(producing) if producing != cycle_root_id => resolver.in_scope(producing),
        _ => Ok(false),
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The persisted focus set. Absent means no focus mode.
    pub fn load_dispatch_focus(&self) -> Result<DispatchFocus> {
        let conn = self.connect()?;
        load_dispatch_focus_on(&conn)
    }

    /// Explicitly launch the queued answer agent on `comment_id`: records
    /// launch intent on the task that owns the comment's artifact, which
    /// admits the answer agent through focus mode without touching the focus
    /// set, and returns the execution to force-dispatch. Refuses when the
    /// comment has no owning task or no queued answer agent.
    pub fn admit_answer_agent_launch(&self, comment_id: &str) -> Result<WorkExecution> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owner = comment_owner_on(&tx, comment_id)?
            .filter(|owner| owner.starts_with("task_"))
            .with_context(|| format!("{comment_id} has no owning task to launch the answer agent under"))?;
        let execution = tx
            .query_row(
                "SELECT id FROM work_executions
                 WHERE work_item_id = ?1 AND kind = ?2 AND status = 'ready'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                params![comment_id, boss_protocol::EXECUTION_KIND_ANSWER_AGENT],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .with_context(|| format!("{comment_id} has no queued answer agent to launch"))?;
        record_explicit_launch_on(&tx, &owner)?;
        let execution = query_execution(&tx, &execution).require("execution", &execution)?;
        tx.commit()?;
        Ok(execution)
    }

    /// Record that the owner explicitly started `work_item_id`, the durable
    /// fact scope rule 3 reads. `bossctl agents launch` writes it inside its
    /// request transaction; a card moved to Doing writes it here once the
    /// engine has admitted the start, so a refused move records nothing.
    pub fn record_explicit_launch(&self, work_item_id: &str) -> Result<()> {
        let conn = self.connect()?;
        record_explicit_launch_on(&conn, work_item_id)
    }

    /// Whether the owner explicitly launched `work_item_id` (a manual review
    /// start, a forced work start, ...). A missing item reads as not launched.
    pub fn is_explicitly_launched(&self, work_item_id: &str) -> Result<bool> {
        Ok(self
            .query_opt(
                "SELECT explicitly_launched FROM tasks WHERE id = ?1",
                [work_item_id],
                |row| row.get::<_, bool>(0),
            )?
            .unwrap_or(false))
    }

    /// Persist the focus set and invalidate retained board projections in the
    /// same transaction when the stored value changes. An inactive (empty) set
    /// is stored as such rather than deleted, so a clear is a durable write
    /// like any other.
    pub fn save_dispatch_focus(&self, focus: &DispatchFocus) -> Result<()> {
        let value = serde_json::to_string(focus)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value != excluded.value",
            [METADATA_KEY_DISPATCH_FOCUS, &value],
        )?;
        if changed != 0 {
            tx.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Resolve one `bossctl dispatch focus` target: a project or product id,
    /// a project short id (`P<n>`, `#<n>`, `<n>`, `<slug>/<n>`), or a product slug.
    /// Tasks and everything else are refused: focus scopes whole projects
    /// and products, and quietly accepting a task would scope nothing.
    pub fn resolve_dispatch_focus_target(&self, raw: &str) -> Result<(DispatchFocusTargetKind, String)> {
        let raw = raw.trim();
        if raw.is_empty() {
            bail!("empty focus target");
        }
        let conn = self.connect()?;
        let exists =
            |sql: &str, id: &str| -> Result<bool> { Ok(conn.query_row(sql, [id], |row| row.get::<_, i64>(0))? != 0) };
        if raw.starts_with("prod_") {
            if exists("SELECT EXISTS(SELECT 1 FROM products WHERE id = ?1)", raw)? {
                return Ok((DispatchFocusTargetKind::Product, raw.to_owned()));
            }
            bail!("could not resolve focus target {raw}: no such product");
        }
        if raw.starts_with("proj_") {
            if exists("SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)", raw)? {
                return Ok((DispatchFocusTargetKind::Project, raw.to_owned()));
            }
            bail!("could not resolve focus target {raw}: no such project");
        }
        let by_slug: Option<String> = conn
            .query_row("SELECT id FROM products WHERE slug = ?1", [raw], |row| row.get(0))
            .optional()?;
        if let Some(product_id) = by_slug {
            return Ok((DispatchFocusTargetKind::Product, product_id));
        }
        match resolve_friendly_work_item_id(&conn, raw)? {
            Some(id) if id.starts_with("proj_") => Ok((DispatchFocusTargetKind::Project, id)),
            Some(id) => bail!(
                "focus target {raw} is {id}, which is not a project or product — focus mode scopes \
                 whole projects and products"
            ),
            None => {
                bail!("could not resolve focus target {raw}: not a project or product id, short id, or product slug")
            }
        }
    }

    /// The focus set resolved for display, projects first, in id order.
    pub fn describe_dispatch_focus(&self, focus: &DispatchFocus) -> Result<Vec<DispatchFocusTarget>> {
        let conn = self.connect()?;
        let mut targets = Vec::new();
        for id in &focus.project_ids {
            let row: Option<(Option<i64>, String)> = conn
                .query_row("SELECT short_id, name FROM projects WHERE id = ?1", [id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            let (short_id, name) = row.unwrap_or((None, String::new()));
            targets.push(DispatchFocusTarget {
                kind: DispatchFocusTargetKind::Project,
                id: id.clone(),
                short_id,
                name,
            });
        }
        for id in &focus.product_ids {
            let slug: Option<String> = conn
                .query_row("SELECT slug FROM products WHERE id = ?1", [id], |row| row.get(0))
                .optional()?;
            targets.push(DispatchFocusTarget {
                kind: DispatchFocusTargetKind::Product,
                id: id.clone(),
                short_id: None,
                name: slug.unwrap_or_default(),
            });
        }
        Ok(targets)
    }

    /// Whether `work_item_id` is inside `focus`. An inactive focus contains
    /// everything.
    pub fn work_item_in_dispatch_focus(&self, work_item_id: &str, focus: &DispatchFocus) -> Result<bool> {
        let conn = self.connect()?;
        work_item_in_dispatch_focus_on(&conn, work_item_id, focus)
    }

    /// The ids of the executions in `executions` that lie outside `focus` —
    /// the ones focus mode holds. Empty while focus is inactive.
    ///
    /// A `pr_review` execution is attributed to the task it reviews
    /// (`work_item_id`), resolved through its chain root exactly like an
    /// implementation row, and, as a member of a pre-merge batch, to the
    /// item whose push that batch reviews; a review for an out-of-scope PR
    /// is held, never dropped.
    pub fn executions_outside_dispatch_focus(
        &self,
        executions: &[WorkExecution],
        focus: &DispatchFocus,
    ) -> Result<HashSet<String>> {
        if !focus.is_active() || executions.is_empty() {
            return Ok(HashSet::new());
        }
        let conn = self.connect()?;
        let mut resolver = ScopeResolver::new(&conn, focus);
        let mut outside = HashSet::new();
        for execution in executions {
            if !resolver.execution_in_scope(execution)? {
                outside.insert(execution.id.clone());
            }
        }
        Ok(outside)
    }
}
