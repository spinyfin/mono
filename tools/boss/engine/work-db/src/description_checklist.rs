//! Ticking one task-list item in a task's description.
//!
//! The description is the only record of the tick. This write is deliberately
//! not an ordinary brief edit: it does not go through `update_task_in_tx`, so it
//! never resumes, re-dispatches or otherwise reacts to a changed brief.

use crate::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Set the item that `seen_description` has on `line` to `checked`. See
    /// [`boss_task_checklist::set_checked`] for how the item is found in a
    /// description that has changed since. A refusal writes nothing and is
    /// returned as the error's [`boss_task_checklist::Refusal`].
    ///
    /// Returns false when the item was already in the wanted state.
    pub fn set_description_checklist_item(
        &self,
        id: &str,
        line: u32,
        checked: bool,
        seen_description: &str,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        // Immediate: the description must not change between read and write.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = query_task(&tx, id)?
            .filter(|task| task.deleted_at.is_none())
            .with_context(|| format!("unknown task: {id}"))?;
        let Some(description) = boss_task_checklist::set_checked(&task.description, seen_description, line, checked)?
        else {
            return Ok(false);
        };
        tx.execute(
            "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1",
            params![task.id, description, now_string()],
        )?;
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(true)
    }
}
