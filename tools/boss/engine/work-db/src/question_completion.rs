//! Eligibility for an owner-confirmed closure, checked at creation and answer.
use super::*;

pub(crate) fn validate_target(conn: &Connection, task: &Task) -> Result<()> {
    // Project-member followups remain project work, rather than chore-side items.
    anyhow::ensure!(
        crate::audit_misc::is_chore_like(task),
        "Complete-on-yes requires a chore or a followup outside a project."
    );
    anyhow::ensure!(
        task.pr_url.as_deref().is_none_or(|url| url.trim().is_empty()),
        "Complete-on-yes cannot close an item with an owned pull request."
    );
    anyhow::ensure!(!task.status.is_terminal(), "Complete-on-yes requires an open item.");
    let mut statement = conn.prepare("SELECT status FROM work_executions WHERE work_item_id = ?1")?;
    let statuses = statement.query_map([&task.id], |row| row.get::<_, String>(0))?;
    for status in statuses {
        anyhow::ensure!(
            status?
                .parse::<ExecutionStatus>()
                .map_err(anyhow::Error::msg)?
                .is_terminal(),
            "Complete-on-yes requires all executions to have ended."
        );
    }
    Ok(())
}
