//! Recover unanswered finding decisions, including scope dispositions recorded
//! before they required confirmation. Reuse the durable operator question so
//! the family moves to Needs Attention and existing card actions can answer it.
use super::*;

pub(crate) fn reconcile(db: &WorkDb) -> Result<()> {
    let mut conn = db.connect()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut stmt = tx.prepare(
        "SELECT DISTINCT d.work_item_id FROM pr_review_finding_dispositions d
         JOIN tasks t ON t.id = d.work_item_id
         WHERE d.owner_answer IS NULL AND d.confirmation_question_id IS NULL
           AND (d.disposition = 'scope_disposition' OR d.triggered_confirmation = 1)
           AND t.deleted_at IS NULL AND t.status IN ('active', 'todo', 'in_review', 'blocked')",
    )?;
    let ids = collect_rows(stmt.query_map([], |row| row.get::<_, String>(0))?)?;
    drop(stmt);
    let mut pending = PendingEvents::new();
    for id in ids {
        let root_id = chain_helpers::chain_root(&tx, &id)?;
        let Some(root) = query_task(&tx, &root_id)? else {
            continue;
        };
        if root.status.is_terminal()
            || root.deleted_at.is_some()
            || query_live_execution_for_work_item(&tx, &id)?.is_some()
        {
            continue;
        }
        tx.execute(
            "UPDATE pr_review_finding_dispositions SET triggered_confirmation = 1
             WHERE work_item_id = ?1 AND disposition = 'scope_disposition'
               AND owner_answer IS NULL AND confirmation_question_id IS NULL",
            [&id],
        )?;
        let execution: Option<String> = tx
            .query_row(
                "SELECT id FROM work_executions WHERE work_item_id = ?1
             AND kind = 'revision_implementation' AND started_at IS NOT NULL
             ORDER BY created_at DESC, id DESC LIMIT 1",
                [&id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(execution) = execution
            && super::finding_confirmation::raise_engine_decision_in_tx(
                &tx,
                &execution,
                "engine:finding_confirmation",
                None,
            )?
            .is_some()
        {
            stage_task_board_change(&mut pending, &tx, &id)?;
            stage_task_board_change(&mut pending, &tx, &root_id)?;
        }
    }
    commit_and_publish(tx, pending, db.event_bus())?;
    Ok(())
}
