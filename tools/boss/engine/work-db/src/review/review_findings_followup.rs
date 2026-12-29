//! Shared constructor for review-findings follow-up work.
//!
//! Two producers need the same row shape:
//!
//! - [`crate::chain_helpers::resolve_revision_on_parent_close`] converts an
//!   already-minted `revision` in place when the origin PR merges.
//! - The review-verdict applier inserts a new follow-up when the origin is
//!   already merged at apply time (including the merge-during-apply race),
//!   without manufacturing a temporary revision that would violate
//!   "revision implies an open parent PR."
//!
//! Both paths must agree on origin provenance, kind (`followup` vs `chore`),
//! and the description rewrite, or a merged-origin finding would look
//! different depending on when the merge landed.

use crate::*;

/// Re-exported under this module's existing name so call sites need no
/// change — see `boss_pr_review::REVISION_CLOSE_SENTENCE`'s doc comment for
/// why this (not a second literal) is the single source of truth for the
/// sentence `render_revision_instructions` writes.
pub use boss_pr_review::REVISION_CLOSE_SENTENCE as REVIEW_FINDINGS_REVISION_CLOSE_SENTENCE;
pub const REVIEW_FINDINGS_FOLLOWUP_CLOSE_SENTENCE: &str = "Address ALL findings before closing this follow-up.";

/// Field values the two producers write onto a review-findings follow-up.
#[derive(Debug, Clone)]
pub struct ReviewFindingsFollowupPlan {
    pub kind: TaskKind,
    pub project_id: Option<String>,
    pub origin_task_short_id: Option<i64>,
    pub origin_pr_number: Option<i64>,
    pub description: String,
}

/// Derive follow-up kind, origin provenance, and rewritten description from
/// the chain root and the revision-style instructions.
pub(crate) fn plan_review_findings_followup(
    conn: &Connection,
    chain_root_id: &str,
    description: &str,
) -> Result<ReviewFindingsFollowupPlan> {
    // Emit a `followup` with provenance when the chain root still has a
    // parseable origin PR. Only tag `Followup` when that number is
    // present — `followup_pr_backlink` treats the kind as a hard
    // origin-PR contract and bails at dispatch otherwise, so minting a
    // Followup with `origin_pr_number = None` (missing/soft-deleted root
    // or unparseable `pr_url`) would permanently wedge the task. Fall
    // back to the historical `chore` in that case, matching the
    // deferred-scope creation site.
    let root = query_task(conn, chain_root_id)?;
    let origin_task_short_id = root.as_ref().and_then(|r| r.short_id);
    let origin_pr_number = root
        .as_ref()
        .and_then(|r| r.pr_url.as_deref().and_then(stored_pr_number));
    let kind = if origin_pr_number.is_some() {
        TaskKind::Followup
    } else {
        TaskKind::Chore
    };
    let description = description.replace(
        REVIEW_FINDINGS_REVISION_CLOSE_SENTENCE,
        REVIEW_FINDINGS_FOLLOWUP_CLOSE_SENTENCE,
    );
    Ok(ReviewFindingsFollowupPlan {
        kind,
        project_id: root.and_then(|r| r.project_id),
        origin_task_short_id,
        origin_pr_number,
        description,
    })
}

/// `created_via` prefix of the follow-up for out-of-remediation findings when
/// the same verdict also files an in-PR revision under `pr_review:<proposal>`.
pub(crate) const CREATED_VIA_OUT_OF_DIFF_PREFIX: &str = "pr_review:out-of-diff:";

/// The one work item already materialised for this `pr_review:` created_via
/// key, if any. Includes tombstoned and converted-to-followup rows so a
/// retry remains a no-op after parent-close conversion or a merged-origin
/// insert.
///
/// A `pr_review:post_merge:<proposal_id>` lookup also matches a row still
/// keyed as `pr_review:<proposal_id>`. PostMerge follow-ups minted before
/// [`CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX`] used that PreMerge-shaped
/// key; `materialize_review_findings` commits in its own transaction before
/// `commit_applied_review_verdict`, so a crash between those two leaves the
/// proposal `proposed` for retry with the follow-up already on disk. Exact
/// match on the new key would miss that row and mint a duplicate.
pub(crate) fn existing_review_findings_work_item(conn: &Connection, created_via: &str) -> Result<Option<Task>> {
    if !created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX) {
        return Ok(None);
    }
    if let Some(task) = task_for_created_via(conn, created_via)? {
        return Ok(Some(task));
    }
    if let Some(proposal_id) = created_via.strip_prefix(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX) {
        let legacy = format!("{CREATED_VIA_PR_REVIEW_PREFIX}{proposal_id}");
        return task_for_created_via(conn, &legacy);
    }
    Ok(None)
}

fn task_for_created_via(conn: &Connection, created_via: &str) -> Result<Option<Task>> {
    let existing_id: Option<String> = conn
        .query_row(
            "SELECT id
             FROM tasks
             WHERE created_via = ?1
             ORDER BY (deleted_at IS NULL) DESC, created_at ASC, id ASC
             LIMIT 1",
            params![created_via],
            |row| row.get(0),
        )
        .optional()?;
    match existing_id {
        Some(existing_id) => query_task(conn, &existing_id)?
            .ok_or_else(|| anyhow::anyhow!("pr_review materialisation {existing_id} disappeared during dedup"))
            .map(Some),
        None => Ok(None),
    }
}

/// Convert a pending review-findings revision in place to a follow-up/chore.
/// Returns the number of rows changed (0 if the row was already resolved)
/// alongside the plan's `kind` — the caller logs this rather than re-querying
/// the row afterward, since on the zero-rows-changed path there is no
/// guarantee the row reflects this plan at all (it may already have been
/// converted, with a different kind, by a concurrent pass).
pub fn convert_revision_to_review_findings_followup(
    conn: &Connection,
    rev: &Task,
    chain_root_id: &str,
    now: &str,
    autostart: bool,
) -> Result<(usize, TaskKind)> {
    let plan = plan_review_findings_followup(conn, chain_root_id, &rev.description)?;
    if plan.description != rev.description {
        crate::description_guard::validate_description_update(&rev.description, &plan.description, false)?;
    }
    let rows_changed = crate::task_status_audit::execute(
        conn,
        "convert_revision_to_review_findings_followup",
        "engine",
        "UPDATE tasks
         SET project_id           = NULL,
             kind                 = ?2,
             description          = ?3,
             status               = 'todo',
             ordinal              = NULL,
             pr_url               = NULL,
             deleted_at           = NULL,
             updated_at           = ?4,
             autostart             = ?5,
             created_via          = ?6,
             parent_task_id       = NULL,
             origin_task_short_id = ?7,
             origin_pr_number     = ?8,
             blocked_reason       = NULL,
             blocked_detail       = NULL,
             blocked_attempt_id   = NULL,
             archived_by          = NULL,
             archived_at          = NULL,
             archived_reason      = NULL,
             merge_queue_state    = NULL,
             merge_queue_detail   = NULL,
             completed_at         = NULL,
             last_status_actor    = 'engine'
         WHERE id = ?1
           AND kind = 'revision'
           AND deleted_at IS NULL",
        params![
            rev.id,
            plan.kind.as_str(),
            plan.description,
            now,
            i64::from(autostart),
            rev.created_via,
            plan.origin_task_short_id,
            plan.origin_pr_number,
        ],
    )?;
    // Removing the revision-parent link also changes projected root edges.
    // Recompute in the caller's transaction so readers see the repaired graph.
    if rows_changed > 0 {
        crate::resolve_attention_kind_in_tx(conn, &rev.id, crate::WORKSPACE_POSITIONING_REFUSED)?;
        crate::work_dependencies::drop_stale_blocks_edges(conn, &rev.id)?;
        if crate::work_dependencies::cycle::any_member(conn, &[rev.id.as_str()])? {
            crate::work_dependencies::cycle::rebuild_members(conn)?;
        }
    }
    Ok((rows_changed, plan.kind))
}

/// Inputs for inserting a new review-findings follow-up. Bundled so the
/// constructor stays under clippy's argument limit while remaining the
/// single insert path the verdict applier and tests share.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewFindingsFollowupInsert {
    pub product_id: String,
    pub name: String,
    pub created_via: String,
    pub description: String,
    pub chain_root_id: String,
    #[builder(default = true)]
    pub autostart: bool,
    pub reasoning: Option<boss_protocol::ReasoningMode>,
    /// `blocks` prerequisites declared atomically with the insert. Empty for a
    /// follow-up whose origin is already merged or closed.
    #[builder(default)]
    pub depends_on: Vec<String>,
}

/// Insert a new review-findings follow-up (or return the existing one keyed
/// on `created_via`). Used when the origin PR is already merged at apply
/// time, so no revision row is ever created.
pub(crate) fn insert_review_findings_followup(conn: &Connection, input: ReviewFindingsFollowupInsert) -> Result<Task> {
    if let Some(existing) = existing_review_findings_work_item(conn, &input.created_via)? {
        tracing::warn!(
            created_via = input.created_via.as_str(),
            existing_task_id = %existing.id,
            existing_kind = %existing.kind,
            existing_status = %existing.status,
            existing_deleted = existing.deleted_at.is_some(),
            "pr_review findings materialisation already exists; duplicate mint is a no-op",
        );
        return Ok(existing);
    }
    let plan = plan_review_findings_followup(conn, &input.chain_root_id, &input.description)?;
    let trigger = review_findings_trigger(conn, &input.created_via, &input.chain_root_id)?;
    crate::insert_helpers::insert_chore_with_project_in_tx(
        conn,
        CreateChoreInput::builder()
            .product_id(input.product_id)
            .name(input.name)
            .maybe_description(Some(plan.description))
            .created_via(input.created_via)
            .force_duplicate(true)
            .autostart(input.autostart)
            .maybe_kind_override(Some(plan.kind))
            .maybe_origin_task_short_id(plan.origin_task_short_id)
            .maybe_origin_pr_number(plan.origin_pr_number)
            .maybe_reasoning(input.reasoning)
            .depends_on(input.depends_on)
            .build(),
        plan.project_id.as_deref(),
        trigger,
    )
}

/// The review run that filed a worker proposal, and that run's review batch.
pub(crate) fn proposal_review_source(conn: &Connection, proposal_id: &str) -> Result<Option<(String, Option<String>)>> {
    use rusqlite::OptionalExtension as _;

    Ok(conn
        .query_row(
            "SELECT p.execution_id, b.id FROM worker_proposals p
             LEFT JOIN pr_review_batch_members m ON m.execution_id = p.execution_id
             LEFT JOIN pr_review_batches b ON b.id = m.batch_id
             WHERE p.id = ?1",
            [proposal_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// The creation trigger for work minted from review findings: the reviewed PR
/// plus the batch, proposal and review run that `created_via` identifies.
pub(crate) fn review_findings_trigger(
    conn: &Connection,
    created_via: &str,
    chain_root_id: &str,
) -> Result<boss_protocol::CreationTrigger> {
    use boss_protocol::CreationTrigger;

    let pr = query_task(conn, chain_root_id)?
        .and_then(|root| root.pr_url)
        .map(|url| crate::creation_triggers::trigger_pull_request(&url))
        .unwrap_or_default();
    // Routed non-blocking findings name the stored verdict, not a proposal.
    if let Some(routed) = crate::review::non_blocking_finding_routing::parse_non_blocking_created_via(created_via) {
        return routed_verdict_trigger(conn, pr, routed.verdict_id);
    }
    let scope_gate_proposal = created_via
        .strip_prefix(crate::review_scope_gate::CREATED_VIA_FOLLOWUP_PREFIX)
        .or_else(|| created_via.strip_prefix(crate::review_scope_gate::CREATED_VIA_ACCEPTED_PREFIX));
    let source = scope_gate_proposal
        .or_else(|| created_via.strip_prefix(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX))
        .or_else(|| created_via.strip_prefix(CREATED_VIA_OUT_OF_DIFF_PREFIX))
        .or_else(|| created_via.strip_prefix(CREATED_VIA_PR_REVIEW_PREFIX))
        .filter(|id| !id.is_empty());
    // The id after the prefix is a worker proposal, or on legacy rows the
    // review execution itself.
    let proposal = match source {
        Some(id) => proposal_review_source(conn, id)?,
        None => None,
    };
    let (proposal_id, review_run_id, review_batch_id) = match proposal {
        Some((execution_id, batch_id)) => (source.map(str::to_owned), Some(execution_id), batch_id),
        None => (None, source.map(str::to_owned), None),
    };
    if scope_gate_proposal.is_some() {
        return Ok(CreationTrigger::ReviewScopeGate {
            pr,
            review_batch_id,
            proposal_id: scope_gate_proposal.map(str::to_owned),
        });
    }
    let post_merge = created_via.starts_with(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX)
        || post_merge_review_proposal_id_for_key(conn, created_via)?.is_some();
    Ok(CreationTrigger::ReviewFindings {
        pr,
        review_batch_id,
        proposal_id,
        review_run_id,
        post_merge,
    })
}

/// [`review_findings_trigger`] for findings routed from a stored verdict.
fn routed_verdict_trigger(
    conn: &Connection,
    pr: boss_protocol::TriggerPullRequest,
    verdict_id: &str,
) -> Result<boss_protocol::CreationTrigger> {
    let (review_run_id, proposal_id, review_batch_id, post_merge) = conn
        .query_row(
            "SELECT v.execution_id, v.proposal_id, v.batch_id, COALESCE(b.phase = 'post_merge', 0)
             FROM pr_review_verdicts v
             LEFT JOIN pr_review_batches b ON b.id = v.batch_id
             WHERE v.id = ?1",
            [verdict_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .unwrap_or_default();
    Ok(boss_protocol::CreationTrigger::ReviewFindings {
        pr,
        review_batch_id,
        proposal_id,
        review_run_id,
        post_merge,
    })
}

fn post_merge_proposal_for_verdict(conn: &Connection, verdict_id: &str) -> Result<Option<String>> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT v.proposal_id, b.phase
             FROM pr_review_verdicts v
             LEFT JOIN pr_review_batches b ON b.id = v.batch_id
             WHERE v.id = ?1",
            params![verdict_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((proposal_id, phase)) if phase.as_deref() == Some("post_merge") => proposal_id,
        _ => None,
    })
}

/// Resolve post-merge provenance for direct, legacy, scope-gate, and
/// non-blocking-routed follow-ups. Scope-gate work inherits its verdict's
/// phase, so the guide and merge poller agree that it belongs to a post-merge
/// review family.
pub(crate) fn post_merge_review_proposal_id(
    conn: &Connection,
    destination_task_id: &str,
    created_via: &str,
) -> Result<Option<String>> {
    if crate::schema_init::table_exists(conn, "pr_review_finding_routes")? {
        let routed_verdict_id: Option<String> = conn
            .query_row(
                "SELECT verdict_id
                 FROM pr_review_finding_routes
                 WHERE destination_task_id = ?1
                 ORDER BY routed_at DESC, verdict_id DESC
                 LIMIT 1",
                params![destination_task_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(verdict_id) = routed_verdict_id {
            return post_merge_proposal_for_verdict(conn, &verdict_id);
        }
    }
    post_merge_review_proposal_id_for_key(conn, created_via)
}

/// [`post_merge_review_proposal_id`] from the `created_via` key alone, for work
/// that has not been inserted yet.
fn post_merge_review_proposal_id_for_key(conn: &Connection, created_via: &str) -> Result<Option<String>> {
    if let Some(routed) = crate::review::non_blocking_finding_routing::parse_non_blocking_created_via(created_via) {
        return post_merge_proposal_for_verdict(conn, routed.verdict_id);
    }
    if let Some(id) = created_via.strip_prefix(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX) {
        return Ok(Some(id.to_owned()));
    }
    let Some(id) = created_via
        .strip_prefix(crate::review_scope_gate::CREATED_VIA_FOLLOWUP_PREFIX)
        .or_else(|| created_via.strip_prefix(crate::review_scope_gate::CREATED_VIA_ACCEPTED_PREFIX))
        .or_else(|| created_via.strip_prefix(CREATED_VIA_PR_REVIEW_PREFIX))
    else {
        return Ok(None);
    };
    let is_post_merge: bool = conn.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM worker_proposals p
            JOIN pr_review_batch_members m ON m.execution_id = p.execution_id
            JOIN pr_review_batches b ON b.id = m.batch_id
            WHERE p.id = ?1 AND b.phase = 'post_merge'
        )",
        [id],
        |row| row.get(0),
    )?;
    Ok(is_post_merge.then(|| id.to_owned()))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Whether the PR family was minted by a post-merge review verdict.
    pub fn family_minted_by_post_merge_review(&self, cycle_root_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let root = crate::chain_helpers::chain_root(&conn, cycle_root_id)?;
        let Some(task) = query_task(&conn, &root)? else {
            return Ok(false);
        };
        Ok(post_merge_review_proposal_id(&conn, &task.id, &task.created_via)?.is_some())
    }

    /// Create a review-findings follow-up against `main` for a merged (or
    /// closed) origin PR. Idempotent on `created_via`.
    pub fn create_review_findings_followup(&self, input: ReviewFindingsFollowupInsert) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = insert_review_findings_followup(&tx, input)?;
        // Publish the task and its initial queue state atomically.
        if task_accepts_execution(&task) {
            reconcile_work_item_execution(
                &tx,
                &mut ExecutionReconcileResult::default(),
                &task.id,
                ExecutionKind::ChoreImplementation,
                ExecutionStatus::Ready,
            )?;
        }
        tx.commit()?;
        Ok(task)
    }
}
