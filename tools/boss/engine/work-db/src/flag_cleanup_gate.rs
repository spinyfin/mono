//! Creation-time hold for the final legacy-flag teardown.
use super::*;
use boss_feature_flags::LastingOption;

boss_feature_flags::declare_flags! {
    /// Operational pause switch for automatic 7-day kill-switch cleanup task
    /// creation during merge freezes.
    pub const AUTO_FLAG_CLEANUP: LastingOption = LastingOption {
        name: "auto_flag_cleanup",
        category: "coordinator",
        description: "File batched kill-switch cleanup chores after seven continuous days on.",
        default_enabled: true,
        capability_id: None,
        keep_reason: "Operational pause switch for automatic 7-day kill-switch cleanup task creation during merge freezes.",
    };
}

/// Must run in the task insertion transaction, before the task is visible.
pub(crate) fn hold_on_create(conn: &Connection, id: &str, name: &str) -> Result<()> {
    if !name.contains("[teardown-after-legacy-drain]") {
        return Ok(());
    }
    let enabled: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [AUTO_FLAG_CLEANUP.name],
            |r| r.get(0),
        )
        .optional()?;
    if enabled.as_deref() == Some("false") {
        return Ok(());
    }
    crate::task_status_audit::execute(
        conn,
        "flag_cleanup_teardown_hold",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks SET autostart = 0 WHERE id = ?1",
        [id],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO metadata(key, value) VALUES (?1, '1')",
        [format!("flag_cleanup.teardown_hold_stamped:{id}")],
    )?;
    Ok(())
}

/// Bulk project release preserves a stamped hold. Explicit individual human
/// starts still go through the normal update path.
#[work_db_boundary::instrument]
impl WorkDb {
    pub fn release_project_task_with_cleanup_hold(&self, id: &str, actor: &str, basis: &str) -> Result<WorkItem> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = query_task(&tx, id)?.with_context(|| format!("missing release task: {id}"))?;
        let enabled: Option<String> = tx
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                [AUTO_FLAG_CLEANUP.name],
                |r| r.get(0),
            )
            .optional()?;
        let released: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
            [format!("flag_cleanup.teardown_released:{id}")],
            |r| r.get(0),
        )?;
        if enabled.as_deref() != Some("false")
            && !released
            && matches!(task.status, TaskStatus::Todo | TaskStatus::Blocked)
            && task.name.contains("[teardown-after-legacy-drain]")
        {
            hold_on_create(&tx, id, &task.name)?;
            let held = query_task(&tx, id)?.with_context(|| format!("missing held task: {id}"))?;
            tx.commit()?;
            return Ok(WorkItem::Task(held));
        }
        let mut pending = PendingEvents::new();
        let item = self.update_task_in_tx(
            &tx,
            &mut pending,
            id,
            WorkItemPatch::builder().autostart(true).build(),
            crate::task_status_audit::WriteAttribution {
                actor,
                provenance: Some(basis),
            },
        )?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(item)
    }
}
