//! Repository declarations on approved plan entries share dispatch's mismatch hold.

use crate::{PendingEvents, bg_cross_product_target};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'project_plan_target_repository'), 1)",
        [],
        |row| row.get(0),
    )?)
}

/// What applying a plan entry's repository did to its task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanRepositoryOutcome {
    /// Nothing to report: no declaration, flag off, or the repository agrees.
    Unaffected,
    /// The task was held with a visible repository mismatch.
    Held,
    /// The entry names a repository the existing task does not work in, but
    /// the task already started or carries its own declaration, so its status
    /// and declaration were left untouched.
    Disagrees,
}

impl PlanRepositoryOutcome {
    /// Whether the plan's author needs to look at this task.
    pub fn needs_attention(self) -> bool {
        self != Self::Unaffected
    }
}

/// Apply an explicit plan repository in the materializer's transaction. The
/// project remains the source of staging and dependency lifecycle; a different
/// repository is visibly held. Resolving a hold means filing the work in the
/// product that owns the repository (a coordinator's misfiled-item repair
/// creates the replacement there) and retiring the held task; `task move`
/// only changes the board column.
///
/// Only tasks this apply created, or existing tasks that have not started and
/// carry no declaration of their own, are declared and held. Any other
/// existing task keeps its status, blocked reason and stored declaration, and
/// the disagreement is reported to the caller.
/// Invalid ownership aborts the enclosing transaction, including all its edges.
pub fn apply_plan_repository_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    task_id: &str,
    repository: Option<&str>,
    newly_created: bool,
) -> Result<PlanRepositoryOutcome> {
    let Some(repository) = repository else {
        return Ok(PlanRepositoryOutcome::Unaffected);
    };
    if !enabled(conn)? {
        return Ok(PlanRepositoryOutcome::Unaffected);
    }
    bg_cross_product_target::require_unique_repo_owner(conn, repository)
        .with_context(|| format!("project plan target repository `{repository}`"))?;
    let repository = repository.trim();

    if !newly_created {
        let task = crate::query_task(conn, task_id)?.context("plan repository task disappeared")?;
        // Reapplication can deduplicate onto closed tasks. They are never
        // reopened and their stored target is left as it was.
        if task.status.is_terminal() {
            return Ok(PlanRepositoryOutcome::Unaffected);
        }
        let stored: Option<String> = conn
            .query_row(
                "SELECT repo_remote_url FROM work_item_target_repo WHERE work_item_id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .optional()?;
        if stored.is_some() || !not_started(conn, task_id)? {
            let agrees = match stored.as_deref() {
                Some(stored) => {
                    bg_cross_product_target::repo_key(stored) == bg_cross_product_target::repo_key(repository)
                }
                None => effective_repository(conn, task_id)?.is_some_and(|effective| {
                    bg_cross_product_target::repo_key(&effective) == bg_cross_product_target::repo_key(repository)
                }),
            };
            return Ok(if agrees {
                PlanRepositoryOutcome::Unaffected
            } else {
                PlanRepositoryOutcome::Disagrees
            });
        }
    }

    bg_cross_product_target::declare_target_repo_in_tx(conn, task_id, repository, "project_plan", None)?;
    if let Some(mismatch) = bg_cross_product_target::repo_mismatch(conn, task_id)? {
        bg_cross_product_target::hold_for_repo_mismatch(conn, pending, task_id, &mismatch)?;
        return Ok(PlanRepositoryOutcome::Held);
    }
    Ok(PlanRepositoryOutcome::Unaffected)
}

/// The repository the task's product (or its own override) works in.
fn effective_repository(conn: &Connection, task_id: &str) -> Result<Option<String>> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT p.repo_remote_url, t.repo_remote_url FROM tasks t
             JOIN products p ON p.id = t.product_id WHERE t.id = ?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(product, task)| {
        product
            .filter(|repo| !repo.trim().is_empty())
            .or(task.filter(|repo| !repo.trim().is_empty()))
    }))
}

/// A task that is staged or waiting on prerequisites, has no PR, and has never
/// had a running execution.
fn not_started(conn: &Connection, task_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT t.deleted_at IS NULL
             AND (t.pr_url IS NULL OR TRIM(t.pr_url) = '')
             AND (t.status = 'todo' OR (t.status = 'blocked' AND t.blocked_reason = 'dependency'))
             AND NOT EXISTS (
                 SELECT 1 FROM work_executions e
                 WHERE e.work_item_id = t.id
                   AND e.status NOT IN ('queued', 'ready', 'waiting_dependency', 'cancelled'))
         FROM tasks t WHERE t.id = ?1",
        [task_id],
        |row| row.get(0),
    )?)
}

/// Rejection text for the first plan entry whose declared repository is not
/// owned by exactly one active product, or `None` when every declaration is
/// valid or the flag is off.
pub(super) fn unowned_repository_reason(
    conn: &Connection,
    plan: &boss_protocol::ProjectPlan,
) -> Result<Option<String>> {
    if !enabled(conn)? {
        return Ok(None);
    }
    for (index, entry) in plan.entries.iter().enumerate() {
        let Some(repository) = entry.target_repo_remote_url.as_deref() else {
            continue;
        };
        if let Err(err) = bg_cross_product_target::require_unique_repo_owner(conn, repository) {
            return Ok(Some(format!("entries[{index}].target_repo_remote_url: {err}")));
        }
    }
    Ok(None)
}
