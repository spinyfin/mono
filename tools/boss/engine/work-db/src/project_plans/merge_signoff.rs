//! Structured size and `## Scope vs. the ask` merge-signoff lifecycle for
//! otherwise clean design project plans.
//!
//! When a design plan passes every shape, value, and scope defect check and the
//! only remaining items are owner signoff on plan size and/or verbatim scope
//! decisions, editorial review records structured disclosures in
//! `project_plan_proposals.merge_disclosures_json` (`review_status =
//! 'awaiting_merge_approval'`). The disclosures are projected onto the design
//! task (`Task::design_plan_signoff`) so the user sees plan size, verbatim
//! scope decisions, and what Merge approves directly in Review, and approves
//! once by choosing Merge on that exact reviewed head and plan.

use std::collections::HashMap;

use anyhow::Result;
use boss_protocol::{
    DesignPlanMergeSignoff, DesignPlanMergeSignoffState, GatekeeperRefusal, LAST_STATUS_ACTOR_HUMAN, ProjectPlan,
    ProjectPlanMergeApproval, ProjectPlanMergeDisclosures, ProjectPlanRecord, ProjectPlanReviewRound,
    ProjectPlanReviewStatus, ProjectPlanReviewVerdict, Task, TaskKind, TaskStatus,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter};

use super::cards::DisclosuresCard;
use super::{
    WorkDb, load_project_plan_in_tx, mark_plan_escalated_in_tx, non_blank, now_string, plan_escalation_target_in_tx,
    query_task, raise_plan_owner_card_in_tx, stage_task_board_change, sync_project_plan_proposal_decision_reason_in_tx,
};
use crate::event_publish::{PendingEvents, commit_and_publish};
use crate::gatekeeper_guard::refuse;
use crate::merge_evidence;
use crate::schema_init::{table_exists, table_has_column};

pub(crate) const MERGE_SIGNOFF_MIGRATION_ID: &str = "20261222_1345_project_plan_merge_signoff";
pub(crate) const PROJECT_PLAN_MERGE_APPROVAL_METADATA_KEY: &str = "project_plan_merge_approval";

pub(crate) fn migrate_merge_signoff(conn: &Connection) -> Result<()> {
    super::migrate_review_attempts(conn)?;
    for (name, ddl) in [
        ("merge_disclosures_json", "merge_disclosures_json TEXT"),
        ("merge_approval_json", "merge_approval_json TEXT"),
    ] {
        if !table_has_column(conn, "project_plan_proposals", name)? {
            conn.execute_batch(&format!("ALTER TABLE project_plan_proposals ADD COLUMN {ddl}"))?;
        }
    }
    install_invalidation_triggers(conn)?;
    install_journal_triggers(conn)?;
    Ok(())
}

/// Item-scoped `board_changes` triggers for `project_plan_proposals`, plus the
/// SQLite triggers that atomically invalidate stale merge approvals whenever
/// `tasks.pr_head_sha` / `tasks.pr_url` moves or a standing `merge_intents`
/// or `trunk_merge_intents` request ends without merging.
pub(crate) fn install_journal_triggers(conn: &Connection) -> Result<()> {
    install_invalidation_triggers(conn)?;
    if table_exists(conn, "project_plan_proposals")? && table_exists(conn, "board_changes")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS board_changes_project_plan_proposals_INSERT
             AFTER INSERT ON project_plan_proposals BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT NEW.design_task_id, 'project_plan_proposals'
                 WHERE NEW.design_task_id IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_project_plan_proposals_UPDATE
             AFTER UPDATE ON project_plan_proposals BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT value, 'project_plan_proposals' FROM (
                     WITH affected(value) AS (
                         SELECT OLD.design_task_id UNION SELECT NEW.design_task_id
                     ) SELECT value FROM affected
                 ) WHERE value IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_project_plan_proposals_DELETE
             AFTER DELETE ON project_plan_proposals BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT OLD.design_task_id, 'project_plan_proposals'
                 WHERE OLD.design_task_id IS NOT NULL;
             END;",
        )?;
    }
    Ok(())
}

fn install_invalidation_triggers(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "project_plan_proposals")?
        || !table_has_column(conn, "project_plan_proposals", "merge_approval_json")?
    {
        return Ok(());
    }
    if table_exists(conn, "tasks")? && table_has_column(conn, "tasks", "pr_head_sha")? {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS project_plan_merge_approval_invalidate_on_head_change;
             CREATE TRIGGER project_plan_merge_approval_invalidate_on_head_change
             AFTER UPDATE OF pr_head_sha, pr_url ON tasks
             WHEN NEW.kind = 'design'
               AND NEW.status NOT IN ('done', 'archived')
               AND (
                   COALESCE(TRIM(NEW.pr_head_sha), '') != COALESCE(TRIM(OLD.pr_head_sha), '')
                   OR COALESCE(TRIM(NEW.pr_url), '') != COALESCE(TRIM(OLD.pr_url), '')
               )
             BEGIN
                 UPDATE project_plan_proposals
                 SET merge_approval_json = NULL
                 WHERE design_task_id = NEW.id
                   AND review_status = 'awaiting_merge_approval'
                   AND merge_approval_json IS NOT NULL
                   AND (
                       COALESCE(TRIM(NEW.pr_head_sha), '') != COALESCE(json_extract(merge_approval_json, '$.approved_head_sha'), '')
                       OR COALESCE(TRIM(NEW.pr_url), '') != COALESCE(TRIM(OLD.pr_url), '')
                   );
             END;",
        )?;
    }
    if table_exists(conn, "merge_intents")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS project_plan_merge_approval_clear_on_intent_end
             AFTER UPDATE OF status ON merge_intents
             WHEN OLD.status = 'active'
               AND NEW.status NOT IN ('active', 'merged', 'superseded')
               AND NOT EXISTS (
                   SELECT 1 FROM merge_intents other
                   WHERE other.work_item_id = NEW.work_item_id AND other.status = 'active'
               )
             BEGIN
                 UPDATE project_plan_proposals
                 SET merge_approval_json = NULL
                 WHERE design_task_id = NEW.work_item_id
                   AND review_status = 'awaiting_merge_approval'
                   AND merge_approval_json IS NOT NULL;
             END;",
        )?;
    }
    if table_exists(conn, "trunk_merge_intents")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS project_plan_merge_approval_clear_on_trunk_intent_end
             AFTER UPDATE OF status ON trunk_merge_intents
             WHEN OLD.status = 'active'
               AND NEW.status NOT IN ('active', 'merged')
               AND NOT EXISTS (
                   SELECT 1 FROM trunk_merge_intents other
                   WHERE other.work_item_id = NEW.work_item_id AND other.status = 'active'
               )
             BEGIN
                 UPDATE project_plan_proposals
                 SET merge_approval_json = NULL
                 WHERE design_task_id = NEW.work_item_id
                   AND review_status = 'awaiting_merge_approval'
                   AND merge_approval_json IS NOT NULL;
             END;",
        )?;
    }
    Ok(())
}

pub(crate) fn project_plan_merge_approval_enabled(conn: &Connection) -> Result<bool> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [PROJECT_PLAN_MERGE_APPROVAL_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!matches!(raw.as_deref(), Some("false" | "0" | "off")))
}

fn short_sha(sha: &str) -> &str {
    let trimmed = sha.trim();
    trimmed.get(..7).unwrap_or(trimmed)
}

pub(crate) fn format_size_summary(disclosures: &ProjectPlanMergeDisclosures) -> String {
    let task_noun = if disclosures.in_scope_entry_count == 1 {
        "task"
    } else {
        "tasks"
    };
    let file_noun = if disclosures.estimated_changed_files == 1 {
        "file"
    } else {
        "files"
    };
    let mut base = format!(
        "{} implementation {task_noun} (~{} {file_noun}, ~{} lines)",
        disclosures.in_scope_entry_count, disclosures.estimated_changed_files, disclosures.estimated_changed_lines,
    );
    if disclosures.deferred_entry_count > 0 {
        base.push_str(&format!(" + {} deferred", disclosures.deferred_entry_count));
    }
    base
}

fn format_what_merge_approves(disclosures: &ProjectPlanMergeDisclosures, head_sha: &str) -> String {
    let commit = short_sha(head_sha);
    let task_noun = if disclosures.in_scope_entry_count == 1 {
        "task"
    } else {
        "tasks"
    };
    let scope_count = disclosures.scope_decisions.len();
    match (disclosures.size_signoff_required, scope_count) {
        (true, 0) => format!(
            "Choosing Merge approves this {}-task (~{} files) implementation plan for commit {commit} and creates those {task_noun} once the design PR merges.",
            disclosures.in_scope_entry_count, disclosures.estimated_changed_files,
        ),
        (false, n) => {
            let dec_noun = if n == 1 { "scope decision" } else { "scope decisions" };
            format!(
                "Choosing Merge approves the {n} {dec_noun} below and this {}-task implementation plan for commit {commit}, creating those {task_noun} once the design PR merges.",
                disclosures.in_scope_entry_count,
            )
        }
        (true, n) => {
            let dec_noun = if n == 1 { "scope decision" } else { "scope decisions" };
            format!(
                "Choosing Merge approves this {}-task (~{} files) implementation plan and the {n} {dec_noun} below for commit {commit}, creating those {task_noun} once the design PR merges.",
                disclosures.in_scope_entry_count, disclosures.estimated_changed_files,
            )
        }
    }
}

/// Validate and build structured [`ProjectPlanMergeDisclosures`] from a
/// coordinator `ProjectPlanMergeSignoff` resolution.
pub(super) fn build_validated_disclosures(
    plan: &ProjectPlan,
    proposal_id: &str,
    pr_url: Option<&str>,
    pr_head_sha: Option<&str>,
    size_signoff: bool,
    size_note: Option<&str>,
    scope_decisions: &[String],
) -> Result<ProjectPlanMergeDisclosures> {
    let cleaned_decisions: Vec<String> = scope_decisions
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let cleaned_size_note = size_note.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    if !size_signoff && cleaned_size_note.is_some() {
        return Err(refuse(
            GatekeeperRefusal::InvalidResolution,
            "--size-reason requires --size-signoff.",
        ));
    }
    if !size_signoff && cleaned_decisions.is_empty() {
        return Err(refuse(
            GatekeeperRefusal::InvalidResolution,
            "merge-signoff requires at least one structured disclosure (--size-signoff and/or --scope-decision); use --verdict approve when neither applies.",
        ));
    }
    let Some(pr_url) = pr_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(refuse(
            GatekeeperRefusal::InvalidResolution,
            "merge-signoff requires a bound design pull request URL; return request-changes asking the design worker to publish the PR and resubmit the plan.",
        ));
    };
    let Some(pr_head_sha) = pr_head_sha.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(refuse(
            GatekeeperRefusal::InvalidResolution,
            "merge-signoff requires a recorded pull request head commit SHA; return request-changes asking the design worker to publish the PR and resubmit the plan.",
        ));
    };

    let size = boss_plan_review::plan_size(plan);

    Ok(ProjectPlanMergeDisclosures {
        proposal_id: proposal_id.to_owned(),
        reviewed_pr_url: pr_url.to_owned(),
        reviewed_pr_head_sha: pr_head_sha.to_owned(),
        size_signoff_required: size_signoff,
        size_note: cleaned_size_note,
        in_scope_entry_count: size.rows,
        deferred_entry_count: size.deferred_rows,
        estimated_changed_files: size.estimated_changed_files,
        estimated_changed_lines: size.estimated_changed_lines,
        scope_decisions: cleaned_decisions,
    })
}

/// Preflight check run by `handle_merge_when_ready` before submitting a merge
/// on a design PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignPlanMergePreflight {
    /// Not a design task, editorial review does not apply, or already approved.
    NotRequired,
    /// Design plan has pending size/scope disclosures that this human Merge
    /// action can authorize for the exact `(proposal_id, reviewed_head_sha)`.
    RequiresPinnedApproval {
        proposal_id: String,
        reviewed_head_sha: String,
    },
    /// Merge must be refused with this plain-language message.
    Refused(String),
}

/// Result of [`WorkDb::record_design_plan_merge_approval`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesignPlanMergeApprovalOutcome {
    /// Every plan on the card awaiting signoff is approved; the merge may be submitted.
    Complete,
    /// The consented plan is approved, but another design's disclosures still
    /// need the owner's signoff; the merge must not be submitted yet.
    FurtherSignoffRequired,
    /// Nothing was recorded: the plan or PR head moved, or signoff is turned off.
    Stale,
}

fn current_proposal_id(conn: &Connection, design_task_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT proposal_id FROM project_plan_proposals WHERE design_task_id = ?1",
        [design_task_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn task_is_design(conn: &Connection, task_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT kind = 'design' FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
            [task_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

fn task_head_sha(conn: &Connection, task_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT pr_head_sha FROM tasks WHERE id = ?1", [task_id], |row| {
            row.get(0)
        })
        .optional()?
        .and_then(non_blank))
}

fn preflight_one_design(
    conn: &Connection,
    work_item_id: &str,
    plan_id: &str,
    pr_url: &str,
    is_deliberate_human_caller: bool,
    background_coordinator_enabled: bool,
) -> Result<DesignPlanMergePreflight> {
    let source_id = super::correction::plan_source_item_in_tx(conn, plan_id)?;
    let Some(stored) = load_project_plan_in_tx(conn, plan_id)? else {
        return Ok(DesignPlanMergePreflight::NotRequired);
    };
    if !task_is_design(conn, plan_id)? {
        return Ok(DesignPlanMergePreflight::NotRequired);
    }
    if !super::project_plan_requires_editorial_approval_in_tx(conn, &stored, background_coordinator_enabled)? {
        return Ok(DesignPlanMergePreflight::NotRequired);
    }
    match stored.review.status {
        ProjectPlanReviewStatus::Approved => Ok(DesignPlanMergePreflight::NotRequired),
        ProjectPlanReviewStatus::Pending => Ok(DesignPlanMergePreflight::Refused(
            "This design’s implementation plan is still awaiting editorial review; wait for plan review to finish before merging."
                .to_owned(),
        )),
        ProjectPlanReviewStatus::ChangesRequested => Ok(DesignPlanMergePreflight::Refused(
            "This design’s implementation plan has unresolved editorial review findings; wait for the revised plan to clear review before merging."
                .to_owned(),
        )),
        ProjectPlanReviewStatus::Escalated => Ok(DesignPlanMergePreflight::Refused(
            "Answer the open plan review decision on this design before merging.".to_owned(),
        )),
        ProjectPlanReviewStatus::AwaitingMergeApproval => {
            if !is_deliberate_human_caller {
                return Ok(DesignPlanMergePreflight::Refused(
                    "This design plan has size or scope disclosures that require a deliberate human Merge decision in Review."
                        .to_owned(),
                ));
            }
            let Some(proposal_id) = current_proposal_id(conn, plan_id)? else {
                return Ok(DesignPlanMergePreflight::Refused(
                    "This design’s stored implementation plan could not be loaded; refresh and try again."
                        .to_owned(),
                ));
            };
            let Some(disclosures) = stored.review.merge_disclosures.as_ref() else {
                return Ok(DesignPlanMergePreflight::Refused(
                    "This design plan is missing its review disclosures; wait for plan review to refresh before merging."
                        .to_owned(),
                ));
            };
            let task_head = task_head_sha(conn, &source_id)?;
            let url_ok = merge_evidence::same_binding(&disclosures.reviewed_pr_url, pr_url)
                && stored
                    .pr_url
                    .as_deref()
                    .is_some_and(|bound| merge_evidence::same_binding(bound, pr_url));
            let head_ok = disclosures.proposal_id == proposal_id
                && task_head
                    .as_deref()
                    .is_none_or(|h| h == disclosures.reviewed_pr_head_sha)
                && stored.pr_head_sha.as_deref().map(str::trim) == Some(disclosures.reviewed_pr_head_sha.as_str());
            if !url_ok || !head_ok {
                if let Err(err) = conn.execute(
                    "UPDATE project_plan_proposals SET merge_approval_json = NULL WHERE design_task_id = ?1",
                    [plan_id],
                ) {
                    tracing::warn!(%work_item_id, ?err, "could not clear a stale design plan merge approval");
                }
                return Ok(DesignPlanMergePreflight::Refused(
                    "This design PR changed since its plan disclosures were reviewed; wait for plan review on the current commit before merging."
                        .to_owned(),
                ));
            }
            Ok(DesignPlanMergePreflight::RequiresPinnedApproval {
                proposal_id,
                reviewed_head_sha: disclosures.reviewed_pr_head_sha.clone(),
            })
        }
    }
}

fn continuation_allows_one(
    conn: &Connection,
    plan_id: &str,
    pr_url: &str,
    head_sha: Option<&str>,
    background_coordinator_enabled: bool,
) -> Result<bool> {
    let source_id = super::correction::plan_source_item_in_tx(conn, plan_id)?;
    let Some(stored) = load_project_plan_in_tx(conn, plan_id)? else {
        return Ok(true);
    };
    if !task_is_design(conn, plan_id)? {
        return Ok(true);
    }
    match stored.review.status {
        ProjectPlanReviewStatus::Approved => Ok(true),
        ProjectPlanReviewStatus::Pending => Ok(!super::project_plan_requires_editorial_approval_in_tx(
            conn,
            &stored,
            background_coordinator_enabled,
        )?),
        ProjectPlanReviewStatus::ChangesRequested | ProjectPlanReviewStatus::Escalated => Ok(false),
        ProjectPlanReviewStatus::AwaitingMergeApproval => {
            let Some(proposal_id) = current_proposal_id(conn, plan_id)? else {
                return Ok(false);
            };
            let task_head = task_head_sha(conn, &source_id)?;
            let Some(head) = head_sha
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(task_head.as_deref())
            else {
                return Ok(false);
            };
            if let Some(th) = task_head.as_deref()
                && th != head
            {
                return Ok(false);
            }
            Ok(approval_matches(&stored, &proposal_id, pr_url, head))
        }
    }
}

/// Whether the recorded human approval was given for exactly these disclosures.
/// The card and the merge preflight both use this to pick which of several
/// plans the owner is asked about next.
fn approval_covers(
    approval: Option<&ProjectPlanMergeApproval>,
    disclosures: &ProjectPlanMergeDisclosures,
    proposal_id: &str,
) -> bool {
    approval.is_some_and(|approval| {
        approval.approved_by == LAST_STATUS_ACTOR_HUMAN
            && approval.approved_proposal_id == proposal_id
            && disclosures.proposal_id == proposal_id
            && approval.approved_head_sha == disclosures.reviewed_pr_head_sha
            && merge_evidence::same_binding(&approval.approved_pr_url, &disclosures.reviewed_pr_url)
    })
}

/// Whether `plan_id` is awaiting signoff and the owner has not yet approved its
/// current disclosures.
fn needs_signoff(conn: &Connection, plan_id: &str) -> Result<bool> {
    let Some(stored) = load_project_plan_in_tx(conn, plan_id)? else {
        return Ok(false);
    };
    if stored.review.status != ProjectPlanReviewStatus::AwaitingMergeApproval {
        return Ok(false);
    }
    let (Some(proposal_id), Some(disclosures)) = (
        current_proposal_id(conn, plan_id)?,
        stored.review.merge_disclosures.as_ref(),
    ) else {
        return Ok(true);
    };
    Ok(!approval_covers(
        stored.review.merge_approval.as_ref(),
        disclosures,
        &proposal_id,
    ))
}

fn approval_matches(stored: &ProjectPlanRecord, proposal_id: &str, pr_url: &str, expected_head_sha: &str) -> bool {
    let Some(disclosures) = stored.review.merge_disclosures.as_ref() else {
        return false;
    };
    let Some(approval) = stored.review.merge_approval.as_ref() else {
        return false;
    };
    approval.approved_by == LAST_STATUS_ACTOR_HUMAN
        && approval.approved_proposal_id == proposal_id
        && disclosures.proposal_id == proposal_id
        && merge_evidence::same_binding(&approval.approved_pr_url, pr_url)
        && merge_evidence::same_binding(&disclosures.reviewed_pr_url, pr_url)
        && stored
            .pr_url
            .as_deref()
            .is_some_and(|bound| merge_evidence::same_binding(bound, pr_url))
        && approval.approved_head_sha == expected_head_sha
        && disclosures.reviewed_pr_head_sha == expected_head_sha
        && stored.pr_head_sha.as_deref().map(str::trim) == Some(expected_head_sha)
}

/// Finalize `AwaitingMergeApproval` -> `Approved` inside a merge-completion
/// transaction ONLY when `project_plan_merge_approval` is on and a deliberate
/// human Merge approval matches the exact stored proposal, PR binding, and
/// merged head commit SHA. Otherwise clears any mismatched approval and leaves
/// the plan unapproved so `ensure_merged_design_plan_route_forward_in_tx`
/// raises an owner decision card and blocks automatic task creation.
pub(crate) fn finalize_merge_approved_design_plan_in_tx(
    tx: &Transaction<'_>,
    design_task_id: &str,
    pr_url: &str,
    observed_merged_head_sha: Option<&str>,
    background_coordinator_enabled: bool,
    now: &str,
) -> Result<bool> {
    if !background_coordinator_enabled {
        return Ok(false);
    }
    let Some(stored) = load_project_plan_in_tx(tx, design_task_id)? else {
        return Ok(false);
    };
    if stored.review.status != ProjectPlanReviewStatus::AwaitingMergeApproval {
        return Ok(false);
    }
    if !project_plan_merge_approval_enabled(tx)? {
        tx.execute(
            "UPDATE project_plan_proposals SET merge_approval_json = NULL WHERE design_task_id = ?1",
            [design_task_id],
        )?;
        return Ok(false);
    }
    let Some(proposal_id) = current_proposal_id(tx, design_task_id)? else {
        return Ok(false);
    };
    let Some(merged_head) = observed_merged_head_sha.map(str::trim).filter(|s| !s.is_empty()) else {
        tx.execute(
            "UPDATE project_plan_proposals SET merge_approval_json = NULL WHERE design_task_id = ?1",
            [design_task_id],
        )?;
        return Ok(false);
    };
    // `approval_matches` checks the observed merged head directly against
    // `approved_head_sha` and `reviewed_pr_head_sha`, rejecting any external
    // push-before-merge.
    if !approval_matches(&stored, &proposal_id, pr_url, merged_head) {
        tx.execute(
            "UPDATE project_plan_proposals SET merge_approval_json = NULL WHERE design_task_id = ?1",
            [design_task_id],
        )?;
        return Ok(false);
    }

    let summary = format!(
        "Owner approved plan size and scope disclosures by merging reviewed commit {}.",
        short_sha(merged_head)
    );
    let mut history = stored.review.history.clone();
    history.push(
        ProjectPlanReviewRound::builder()
            .round(stored.review.round.max(1))
            .verdict(ProjectPlanReviewVerdict::Approve)
            .summary(summary.clone())
            .reviewed_at(now)
            .reviewed_by(LAST_STATUS_ACTOR_HUMAN)
            .proposal_id(proposal_id)
            .escalated(false)
            .build(),
    );
    let history_json = serde_json::to_string(&history)?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET review_status = 'approved',
             review_verdict = 'approve',
             review_summary = ?2,
             reviewed_at = ?3,
             reviewed_by = ?4,
             escalation_question_id = NULL,
             review_history_json = ?5,
             updated_at = ?3
         WHERE design_task_id = ?1",
        params![design_task_id, summary, now, LAST_STATUS_ACTOR_HUMAN, history_json,],
    )?;
    sync_project_plan_proposal_decision_reason_in_tx(tx, design_task_id)?;
    Ok(true)
}

fn has_unfinished_design_family_writer_in_tx(tx: &Connection, design_task_id: &str) -> Result<bool> {
    tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM work_executions we
             JOIN tasks t ON t.id = we.work_item_id
             WHERE (t.id = ?1 OR (t.parent_task_id = ?1 AND t.kind = 'revision'))
               AND t.deleted_at IS NULL
               AND we.status IN ('queued', 'ready', 'running', 'waiting_human')
               AND we.kind IN ('project_design', 'revision_implementation', 'chore_implementation')
         ) OR EXISTS(
             SELECT 1 FROM tasks r
             WHERE r.parent_task_id = ?1
               AND r.kind = 'revision'
               AND r.deleted_at IS NULL
               AND r.status IN ('todo', 'active', 'waiting_dependency')
         )",
        [design_task_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Reconcile `AwaitingMergeApproval` plans whose PR head or PR URL changed
/// without a replacement `propose project-plan` submission (for example after a
/// conflict rebase or manual commit push). Once no writer is running on the
/// design family, invalidates the stale disclosures/approval and returns the
/// stored plan to `pending` at the current PR head so `enqueue_project_plan_reviews`
/// queues a fresh coordinator check of the updated design document.
pub(super) fn reconcile_stale_head_merge_signoffs_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    now: &str,
) -> Result<()> {
    if !project_plan_merge_approval_enabled(tx)? {
        return Ok(());
    }
    let candidates: Vec<(String, String, Option<String>, Option<String>)> = {
        let mut stmt = tx.prepare(
            "SELECT p.design_task_id, t.id, t.pr_url, t.pr_head_sha
             FROM project_plan_proposals p
             JOIN tasks t ON t.id = CASE WHEN p.correction_summary IS NOT NULL THEN COALESCE(p.correction_work_item_id, p.design_task_id) ELSE p.design_task_id END
             WHERE p.review_status = 'awaiting_merge_approval'
               AND t.deleted_at IS NULL
               AND t.status NOT IN ('done', 'archived')
             ORDER BY p.updated_at, p.design_task_id",
        )?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (design_task_id, source_id, task_pr_url, task_pr_head) in candidates {
        let Some(stored) = load_project_plan_in_tx(tx, &design_task_id)? else {
            continue;
        };
        let task_url = non_blank(task_pr_url);
        let task_head = non_blank(task_pr_head);
        let stale = match stored.review.merge_disclosures.as_ref() {
            None => true,
            Some(disclosures) => {
                let url_changed = match task_url.as_deref() {
                    Some(url) => !merge_evidence::same_binding(&disclosures.reviewed_pr_url, url),
                    None => true,
                };
                let head_changed = match task_head.as_deref() {
                    Some(head) => head != disclosures.reviewed_pr_head_sha,
                    None => false,
                };
                url_changed || head_changed
            }
        };
        if !stale {
            continue;
        }
        // Always invalidate any stale human Merge approval immediately.
        tx.execute(
            "UPDATE project_plan_proposals SET merge_approval_json = NULL WHERE design_task_id = ?1",
            [&design_task_id],
        )?;
        // Wait while a family writer (revision / conflict fix) is still live so
        // its upcoming plan submission isn't raced by an early re-review.
        if task_url.is_none() || task_head.is_none() || has_unfinished_design_family_writer_in_tx(tx, &source_id)? {
            stage_task_board_change(pending, tx, &design_task_id)?;
            continue;
        }
        tx.execute(
            "UPDATE project_plan_proposals
             SET pr_url = ?2,
                 pr_head_sha = ?3,
                 review_status = 'pending',
                 review_verdict = NULL,
                 review_event_id = NULL,
                 merge_disclosures_json = NULL,
                 merge_approval_json = NULL,
                 review_attempts = 0,
                 review_last_attempt_at = NULL,
                 updated_at = ?4
             WHERE design_task_id = ?1 AND review_status = 'awaiting_merge_approval'",
            params![design_task_id, task_url, task_head, now],
        )?;
        sync_project_plan_proposal_decision_reason_in_tx(tx, &design_task_id)?;
        stage_task_board_change(pending, tx, &design_task_id)?;
    }
    Ok(())
}

/// Convert in-flight `AwaitingMergeApproval` rows safely back to `Escalated`
/// owner Yes/No decision cards when `project_plan_merge_approval` is turned
/// off at runtime. Never silently approves an unmerged or unsigned plan.
pub(super) fn rollback_in_flight_merge_signoffs_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    now: &str,
) -> Result<usize> {
    let ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT p.design_task_id
             FROM project_plan_proposals p
             JOIN tasks t ON t.id = p.design_task_id
             WHERE p.review_status = 'awaiting_merge_approval'
               AND t.deleted_at IS NULL
             ORDER BY p.updated_at, p.design_task_id",
        )?;
        stmt.query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut rolled_back = 0usize;
    for design_task_id in ids {
        let Some(stored) = load_project_plan_in_tx(tx, &design_task_id)? else {
            continue;
        };
        let Some(design) = query_task(tx, &design_task_id)?.filter(|t| t.deleted_at.is_none()) else {
            continue;
        };
        let design_is_closed = matches!(design.status, TaskStatus::Done | TaskStatus::Archived);
        let target = if design_is_closed {
            design_task_id.clone()
        } else {
            plan_escalation_target_in_tx(tx, &stored)?
        };
        let card = match stored.review.merge_disclosures.as_ref() {
            Some(disclosures) => {
                DisclosuresCard::from_stored(&design.name, &stored, disclosures, design_is_closed).card()
            }
            None => super::cards::build_recovered_escalation_question(&design.name).into(),
        };
        let question_id = raise_plan_owner_card_in_tx(tx, pending, &target, &card, now)?;
        tx.execute(
            "UPDATE project_plan_proposals SET merge_approval_json = NULL WHERE design_task_id = ?1",
            [&design_task_id],
        )?;
        let summary = "Merge plan signoff was turned off; restored pre-Review owner decision card for plan size and scope disclosures.";
        mark_plan_escalated_in_tx(tx, &stored, question_id.as_deref(), summary, now)?;
        stage_task_board_change(pending, tx, &design_task_id)?;
        if target != design_task_id {
            stage_task_board_change(pending, tx, &target)?;
        }
        rolled_back += 1;
    }
    Ok(rolled_back)
}

/// Batched derived projection of [`DesignPlanMergeSignoff`] onto design tasks.
pub(crate) fn attach_signoff(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    let correcting = super::correction::correcting_item_ids(conn);
    let design_ids: Vec<&str> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|t| t.kind == TaskKind::Design || correcting.contains(&t.id))
        .map(|t| t.id.as_str())
        .collect();
    if design_ids.is_empty() {
        return;
    }
    let map = match load_signoff_rows(conn, &design_ids) {
        Ok(map) => map,
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to attach design_plan_signoff; ignoring");
            return;
        }
    };
    if map.is_empty() {
        return;
    }
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if task.kind != TaskKind::Design && !correcting.contains(&task.id) {
            continue;
        }
        if let Some(row) = map.get(&task.id) {
            task.design_plan_signoff = build_task_signoff(task, row).map(Box::new);
        }
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct SignoffRow {
    proposal_id: String,
    status: ProjectPlanReviewStatus,
    stored_pr_url: Option<String>,
    stored_pr_head_sha: Option<String>,
    task_pr_head_sha: Option<String>,
    disclosures: ProjectPlanMergeDisclosures,
    approval: Option<ProjectPlanMergeApproval>,
    flag_enabled: bool,
}

impl SignoffRow {
    /// Lower ranks win when one card carries several plans.
    fn display_rank(&self) -> u8 {
        match self.status {
            ProjectPlanReviewStatus::AwaitingMergeApproval => u8::from(approval_covers(
                self.approval.as_ref(),
                &self.disclosures,
                &self.proposal_id,
            )),
            ProjectPlanReviewStatus::Approved if self.approval.is_some() => 2,
            _ => 3,
        }
    }
}

fn load_signoff_rows(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, SignoffRow>> {
    if !table_exists(conn, "project_plan_proposals")?
        || !table_has_column(conn, "project_plan_proposals", "merge_disclosures_json")?
    {
        return Ok(HashMap::new());
    }
    let any_disclosures: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_plan_proposals WHERE merge_disclosures_json IS NOT NULL)",
        [],
        |row| row.get(0),
    )?;
    if !any_disclosures {
        return Ok(HashMap::new());
    }
    let flag_enabled = project_plan_merge_approval_enabled(conn)?;
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT t.id, p.proposal_id, p.review_status, p.pr_url, p.pr_head_sha,
                t.pr_head_sha, p.merge_disclosures_json, p.merge_approval_json
         FROM project_plan_proposals p
         JOIN tasks t ON t.id = CASE WHEN p.correction_summary IS NOT NULL THEN COALESCE(p.correction_work_item_id, p.design_task_id) ELSE p.design_task_id END
         WHERE t.id IN ({placeholders})
           AND p.merge_disclosures_json IS NOT NULL
         ORDER BY t.id, p.design_task_id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<String>>(7)?,
        ))
    })?;
    // A card correcting several designs shows one plan at a time: the first, by
    // design id, that still needs signoff. The merge preflight pins the same one.
    let mut out: HashMap<String, SignoffRow> = HashMap::new();
    for row in rows {
        let (design_task_id, proposal_id, status_raw, pr_url, pr_head, task_head, disc_json, app_json) = row?;
        let Ok(status) = status_raw.parse::<ProjectPlanReviewStatus>() else {
            continue;
        };
        let Ok(disclosures) = serde_json::from_str::<ProjectPlanMergeDisclosures>(&disc_json) else {
            continue;
        };
        let approval = app_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<ProjectPlanMergeApproval>(raw).ok());
        let candidate = SignoffRow::builder()
            .proposal_id(proposal_id)
            .status(status)
            .maybe_stored_pr_url(non_blank(pr_url))
            .maybe_stored_pr_head_sha(non_blank(pr_head))
            .maybe_task_pr_head_sha(non_blank(task_head))
            .disclosures(disclosures)
            .maybe_approval(approval)
            .flag_enabled(flag_enabled)
            .build();
        if out
            .get(&design_task_id)
            .is_none_or(|shown| candidate.display_rank() < shown.display_rank())
        {
            out.insert(design_task_id, candidate);
        }
    }
    Ok(out)
}

fn build_task_signoff(task: &Task, row: &SignoffRow) -> Option<DesignPlanMergeSignoff> {
    let disc = &row.disclosures;
    let size_summary = format_size_summary(disc);
    match row.status {
        ProjectPlanReviewStatus::Approved => {
            // Only project completed signoff when Merge actually approved these disclosures.
            let approval = row.approval.as_ref()?;
            let commit = short_sha(&approval.approved_head_sha);
            Some(
                DesignPlanMergeSignoff::builder()
                    .state(DesignPlanMergeSignoffState::Approved)
                    .proposal_id(&row.proposal_id)
                    .reviewed_pr_url(&disc.reviewed_pr_url)
                    .reviewed_pr_head_sha(&disc.reviewed_pr_head_sha)
                    .maybe_current_pr_head_sha(row.task_pr_head_sha.clone())
                    .in_scope_entry_count(disc.in_scope_entry_count)
                    .deferred_entry_count(disc.deferred_entry_count)
                    .estimated_changed_files(disc.estimated_changed_files)
                    .estimated_changed_lines(disc.estimated_changed_lines)
                    .size_signoff_required(disc.size_signoff_required)
                    .maybe_size_note(disc.size_note.clone())
                    .size_summary(size_summary)
                    .scope_decisions(disc.scope_decisions.clone())
                    .approval_statement(format!(
                        "Approved via Merge on commit {commit}. Boss materialises these implementation tasks from the approved plan."
                    ))
                    .blocks_merge(false)
                    .build(),
            )
        }
        ProjectPlanReviewStatus::AwaitingMergeApproval => {
            if !row.flag_enabled {
                let reason = "Answer the plan approval question before requesting a merge";
                return Some(
                    DesignPlanMergeSignoff::builder()
                        .state(DesignPlanMergeSignoffState::StaleHead)
                        .proposal_id(&row.proposal_id)
                        .reviewed_pr_url(&disc.reviewed_pr_url)
                        .reviewed_pr_head_sha(&disc.reviewed_pr_head_sha)
                        .maybe_current_pr_head_sha(row.task_pr_head_sha.clone())
                        .in_scope_entry_count(disc.in_scope_entry_count)
                        .deferred_entry_count(disc.deferred_entry_count)
                        .estimated_changed_files(disc.estimated_changed_files)
                        .estimated_changed_lines(disc.estimated_changed_lines)
                        .size_signoff_required(disc.size_signoff_required)
                        .maybe_size_note(disc.size_note.clone())
                        .size_summary(size_summary)
                        .scope_decisions(disc.scope_decisions.clone())
                        .approval_statement(
                            "Merge plan signoff is turned off; a separate owner approval decision is required before merging."
                                .to_owned(),
                        )
                        .blocks_merge(true)
                        .merge_blocked_reason(reason)
                        .build(),
                );
            }
            let current_pr_url = task.pr_url.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let url_matches = current_pr_url
                .is_some_and(|url| merge_evidence::same_binding(&disc.reviewed_pr_url, url))
                && row
                    .stored_pr_url
                    .as_deref()
                    .zip(current_pr_url)
                    .is_some_and(|(a, b)| merge_evidence::same_binding(a, b));
            let current_head = row.task_pr_head_sha.as_deref();
            let head_matches = current_head.is_none_or(|cur| cur == disc.reviewed_pr_head_sha)
                && row.stored_pr_head_sha.as_deref() == Some(disc.reviewed_pr_head_sha.as_str())
                && disc.proposal_id == row.proposal_id;
            if !url_matches || !head_matches {
                let reviewed_short = short_sha(&disc.reviewed_pr_head_sha);
                let statement = match current_head {
                    Some(cur) if cur != disc.reviewed_pr_head_sha => format!(
                        "The design PR moved from reviewed commit {reviewed_short} to {}. Previous plan signoff no longer applies; Boss is re-reviewing the updated design before Merge can approve it.",
                        short_sha(cur)
                    ),
                    _ => format!(
                        "The design PR changed since commit {reviewed_short} was reviewed. Boss is re-reviewing the updated design before Merge can approve it."
                    ),
                };
                return Some(
                    DesignPlanMergeSignoff::builder()
                        .state(DesignPlanMergeSignoffState::StaleHead)
                        .proposal_id(&row.proposal_id)
                        .reviewed_pr_url(&disc.reviewed_pr_url)
                        .reviewed_pr_head_sha(&disc.reviewed_pr_head_sha)
                        .maybe_current_pr_head_sha(row.task_pr_head_sha.clone())
                        .in_scope_entry_count(disc.in_scope_entry_count)
                        .deferred_entry_count(disc.deferred_entry_count)
                        .estimated_changed_files(disc.estimated_changed_files)
                        .estimated_changed_lines(disc.estimated_changed_lines)
                        .size_signoff_required(disc.size_signoff_required)
                        .maybe_size_note(disc.size_note.clone())
                        .size_summary(size_summary)
                        .scope_decisions(disc.scope_decisions.clone())
                        .approval_statement(statement)
                        .blocks_merge(true)
                        .merge_blocked_reason("Wait for plan review on the updated design PR before merging")
                        .build(),
                );
            }
            let merge_active = row.approval.as_ref().is_some_and(|app| {
                app.approved_by == LAST_STATUS_ACTOR_HUMAN
                    && app.approved_proposal_id == row.proposal_id
                    && app.approved_head_sha == disc.reviewed_pr_head_sha
                    && current_pr_url.is_some_and(|u| merge_evidence::same_binding(&app.approved_pr_url, u))
            }) && (task.merge_queue_state.is_some()
                || task.merge_intent.as_ref().is_some_and(|intent| intent.is_active()));
            let (state, statement) = if merge_active {
                (
                    DesignPlanMergeSignoffState::MergeRequested,
                    format!(
                        "Merge requested — plan size and scope disclosures are approved for commit {}. Tasks will be created once this commit merges.",
                        short_sha(&disc.reviewed_pr_head_sha)
                    ),
                )
            } else {
                (
                    DesignPlanMergeSignoffState::PendingMerge,
                    format_what_merge_approves(disc, &disc.reviewed_pr_head_sha),
                )
            };
            Some(
                DesignPlanMergeSignoff::builder()
                    .state(state)
                    .proposal_id(&row.proposal_id)
                    .reviewed_pr_url(&disc.reviewed_pr_url)
                    .reviewed_pr_head_sha(&disc.reviewed_pr_head_sha)
                    .maybe_current_pr_head_sha(row.task_pr_head_sha.clone())
                    .in_scope_entry_count(disc.in_scope_entry_count)
                    .deferred_entry_count(disc.deferred_entry_count)
                    .estimated_changed_files(disc.estimated_changed_files)
                    .estimated_changed_lines(disc.estimated_changed_lines)
                    .size_signoff_required(disc.size_signoff_required)
                    .maybe_size_note(disc.size_note.clone())
                    .size_summary(size_summary)
                    .scope_decisions(disc.scope_decisions.clone())
                    .approval_statement(statement)
                    .blocks_merge(false)
                    .build(),
            )
        }
        ProjectPlanReviewStatus::Pending
        | ProjectPlanReviewStatus::ChangesRequested
        | ProjectPlanReviewStatus::Escalated => None,
    }
}

impl WorkDb {
    /// Mirror `project_plan_merge_approval` into metadata, safely rolling back
    /// any in-flight `AwaitingMergeApproval` plans to `Escalated` owner Yes/No
    /// cards when turned off.
    pub fn set_project_plan_merge_approval(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![PROJECT_PLAN_MERGE_APPROVAL_METADATA_KEY, enabled.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        if !enabled {
            let now = now_string();
            rollback_in_flight_merge_signoffs_in_tx(&tx, &mut pending, &now)?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(())
    }

    /// Read the mirrored `project_plan_merge_approval` kill switch (defaults to
    /// `true` when absent).
    pub fn project_plan_merge_approval_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        project_plan_merge_approval_enabled(&conn)
    }

    /// Evaluate whether `work_item_id` needs a pinned human Merge authorization
    /// for its stored design plan before `handle_merge_when_ready` proceeds.
    pub fn preflight_design_plan_merge_signoff(
        &self,
        work_item_id: &str,
        pr_url: &str,
        is_deliberate_human_caller: bool,
        background_coordinator_enabled: bool,
    ) -> Result<DesignPlanMergePreflight> {
        let conn = self.connect()?;
        if !background_coordinator_enabled || !project_plan_merge_approval_enabled(&conn)? {
            return Ok(DesignPlanMergePreflight::NotRequired);
        }
        // While a correction is open the card being merged is the correcting
        // work item; every submitted design on that item must clear. Pin the
        // plan the card shows: the first still needing signoff, else the first.
        let mut unsigned = None;
        let mut signed = None;
        for plan_id in super::correction::plan_identities_in_tx(&conn, work_item_id)? {
            match preflight_one_design(
                &conn,
                work_item_id,
                &plan_id,
                pr_url,
                is_deliberate_human_caller,
                background_coordinator_enabled,
            )? {
                DesignPlanMergePreflight::Refused(reason) => {
                    return Ok(DesignPlanMergePreflight::Refused(reason));
                }
                pinned @ DesignPlanMergePreflight::RequiresPinnedApproval { .. } => {
                    let slot = if needs_signoff(&conn, &plan_id)? {
                        &mut unsigned
                    } else {
                        &mut signed
                    };
                    slot.get_or_insert(pinned);
                }
                DesignPlanMergePreflight::NotRequired => {}
            }
        }
        Ok(unsigned.or(signed).unwrap_or(DesignPlanMergePreflight::NotRequired))
    }

    /// Persist the owner's deliberate Merge authorization bound to one exact
    /// stored proposal, PR URL, and reviewed head commit SHA. Only the plan the
    /// owner consented to (`proposal_id`) is written, even when the card carries
    /// several: the others' disclosures have not been shown yet.
    pub fn record_design_plan_merge_approval(
        &self,
        design_task_id: &str,
        proposal_id: &str,
        pr_url: &str,
        reviewed_head_sha: &str,
        surface: &str,
    ) -> Result<DesignPlanMergeApprovalOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !project_plan_merge_approval_enabled(&tx)? {
            tx.commit()?;
            return Ok(DesignPlanMergeApprovalOutcome::Stale);
        }
        let identities = super::correction::plan_identities_in_tx(&tx, design_task_id)?;
        let now = now_string();
        let mut pending = PendingEvents::new();
        let mut recorded_consent = false;
        for plan_id in &identities {
            let plan_id = plan_id.as_str();
            let source_id = super::correction::plan_source_item_in_tx(&tx, plan_id)?;
            let Some(stored) = load_project_plan_in_tx(&tx, plan_id)? else {
                continue;
            };
            if stored.review.status != ProjectPlanReviewStatus::AwaitingMergeApproval {
                continue;
            }
            let Some(current_prop) = current_proposal_id(&tx, plan_id)? else {
                continue;
            };
            let Some(disclosures) = stored.review.merge_disclosures.as_ref() else {
                continue;
            };
            let task_head = task_head_sha(&tx, &source_id)?;
            if current_prop != proposal_id
                || current_prop != disclosures.proposal_id
                || disclosures.reviewed_pr_head_sha != reviewed_head_sha
                || task_head.as_deref().is_some_and(|h| h != reviewed_head_sha)
                || stored.pr_head_sha.as_deref().map(str::trim) != Some(reviewed_head_sha)
                || !merge_evidence::same_binding(&disclosures.reviewed_pr_url, pr_url)
            {
                continue;
            }
            let approval = ProjectPlanMergeApproval {
                approved_proposal_id: current_prop.clone(),
                approved_pr_url: pr_url.to_owned(),
                approved_head_sha: reviewed_head_sha.to_owned(),
                approved_at: now.clone(),
                approved_by: LAST_STATUS_ACTOR_HUMAN.to_owned(),
                surface: Some(surface.to_owned()),
            };
            let approval_json = serde_json::to_string(&approval)?;
            tx.execute(
                "UPDATE project_plan_proposals
                 SET merge_approval_json = ?2,
                     updated_at = ?3
                 WHERE design_task_id = ?1
                   AND proposal_id = ?4
                   AND review_status = 'awaiting_merge_approval'",
                params![plan_id, approval_json, now, current_prop],
            )?;
            stage_task_board_change(&mut pending, &tx, plan_id)?;
            if source_id != plan_id {
                stage_task_board_change(&mut pending, &tx, &source_id)?;
            }
            recorded_consent = true;
        }
        if !recorded_consent {
            tx.commit()?;
            return Ok(DesignPlanMergeApprovalOutcome::Stale);
        }
        let mut outcome = DesignPlanMergeApprovalOutcome::Complete;
        for plan_id in &identities {
            if needs_signoff(&tx, plan_id)? {
                outcome = DesignPlanMergeApprovalOutcome::FurtherSignoffRequired;
            }
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(outcome)
    }

    /// Clear any recorded Merge authorization on `design_task_id` (used when a
    /// merge submission fails without leaving a standing merge request on that
    /// exact head, or when an automatic continuation is halted).
    pub fn clear_design_plan_merge_approval(&self, design_task_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE project_plan_proposals
             SET merge_approval_json = NULL
             WHERE design_task_id = ?1
               AND review_status = 'awaiting_merge_approval'
               AND merge_approval_json IS NOT NULL",
            [design_task_id],
        )?;
        let mut pending = PendingEvents::new();
        if changed > 0 {
            stage_task_board_change(&mut pending, &tx, design_task_id)?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(changed > 0)
    }

    /// Best-effort clear of a recorded Merge authorization. Logs a warning on
    /// failure without changing the caller's control flow.
    pub fn clear_design_plan_merge_approval_logged(&self, design_task_id: &str, reason: &str) {
        if let Err(err) = self.clear_design_plan_merge_approval(design_task_id) {
            tracing::warn!(
                design_task_id,
                reason,
                ?err,
                "failed to clear design plan merge approval"
            );
        }
    }

    /// Whether automatic merge continuation (`merge_intent`, `merge_waiting`,
    /// conflict continuation, or Trunk queue auto-resubmit) may submit a merge
    /// for `work_item_id` at `head_sha`.
    ///
    /// With either the coordinator or Merge approval disabled, returns `true`.
    /// Otherwise returns `false` whenever `work_item_id` is a design task whose stored
    /// plan is unapproved or whose recorded human Merge approval does not match
    /// the exact `(proposal_id, pr_url, head_sha)`.
    pub fn design_plan_merge_signoff_allows_continuation(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head_sha: Option<&str>,
        background_coordinator_enabled: bool,
    ) -> Result<bool> {
        let conn = self.connect()?;
        if !background_coordinator_enabled || !project_plan_merge_approval_enabled(&conn)? {
            return Ok(true);
        }
        // While a correction is open the card being merged is the correcting
        // work item; every submitted design on that item must clear.
        for plan_id in super::correction::plan_identities_in_tx(&conn, work_item_id)? {
            if !continuation_allows_one(&conn, &plan_id, pr_url, head_sha, background_coordinator_enabled)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Reconcile a design task whose PR was already merged when worker
    /// completion ran (`WorkerPrCompletionTarget::Done`), applying the exact
    /// same head-verified finalization or owner-card fallback as `mark_merged`.
    pub fn reconcile_merged_design_plan(
        &self,
        design_task_id: &str,
        pr_url: &str,
        merged_head_sha: Option<&str>,
        background_coordinator_enabled: bool,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let now = now_string();
        finalize_merge_approved_design_plan_in_tx(
            &tx,
            design_task_id,
            pr_url,
            merged_head_sha,
            background_coordinator_enabled,
            &now,
        )?;
        super::ensure_merged_design_plan_route_forward_in_tx(
            &tx,
            &mut pending,
            design_task_id,
            background_coordinator_enabled,
            &now,
        )?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(())
    }
}
