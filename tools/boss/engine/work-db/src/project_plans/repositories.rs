//! Repository declarations on approved plan entries share dispatch's mismatch hold.

use crate::{PendingEvents, bg_cross_product_target};
use anyhow::{Context, Result};
use rusqlite::Connection;

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'project_plan_target_repository'), 1)",
        [],
        |row| row.get(0),
    )?)
}

/// Apply an explicit plan repository in the materializer's transaction. The
/// project remains the source of staging and dependency lifecycle; a different
/// repository is visibly held until the item is moved to its owning product.
/// Invalid ownership aborts the enclosing transaction, including all its edges.
pub fn apply_plan_repository_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    task_id: &str,
    repository: Option<&str>,
) -> Result<()> {
    let Some(repository) = repository else {
        return Ok(());
    };
    if !enabled(conn)? {
        return Ok(());
    }
    bg_cross_product_target::require_unique_repo_owner(conn, repository)
        .with_context(|| format!("project plan target repository `{repository}`"))?;
    bg_cross_product_target::declare_target_repo_in_tx(conn, task_id, repository.trim(), "project_plan", None)?;
    if let Some(mismatch) = bg_cross_product_target::repo_mismatch(conn, task_id)? {
        let task = crate::query_task(conn, task_id)?.context("plan repository task disappeared")?;
        // Reapplication can deduplicate onto closed tasks. Record the target
        // for any later explicit restart without reopening completed work.
        if !task.status.is_terminal() {
            bg_cross_product_target::hold_for_repo_mismatch(conn, pending, task_id, &mismatch)?;
        }
    }
    Ok(())
}
