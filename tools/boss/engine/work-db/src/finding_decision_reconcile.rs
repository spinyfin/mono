//! Recover unanswered finding decisions, including scope dispositions recorded
//! before they required confirmation. Reuse the durable operator question so
//! the family moves to Needs Attention and existing card actions can answer it.
use super::*;

pub(crate) fn reconcile(db: &WorkDb) -> Result<()> {
    let conn = db.connect()?;
    let mut stmt = conn.prepare(
        "SELECT DISTINCT d.work_item_id FROM pr_review_finding_dispositions d
         JOIN tasks t ON t.id = d.work_item_id
         WHERE d.owner_answer IS NULL AND d.confirmation_question_id IS NULL
           AND (d.disposition = 'scope_disposition' OR d.triggered_confirmation = 1)
           AND t.deleted_at IS NULL AND t.status IN ('active', 'todo', 'in_review', 'blocked')",
    )?;
    let ids = collect_rows(stmt.query_map([], |row| row.get::<_, String>(0))?)?;
    drop(stmt);
    drop(conn);
    for id in ids {
        if let Err(error) = reconcile_item(db, &id) {
            tracing::warn!(work_item_id = id, %error, "finding decision recovery failed; continuing sweep");
        }
    }
    Ok(())
}

fn reconcile_item(db: &WorkDb, id: &str) -> Result<()> {
    let mut conn = db.connect()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut pending = PendingEvents::new();
    let root_id = chain_helpers::chain_root(&tx, id)?;
    let Some(root) = query_task(&tx, &root_id)? else {
        return Ok(());
    };
    if root.status.is_terminal() || root.deleted_at.is_some() || !is_current_idle_revision(&tx, &root_id, id)? {
        return Ok(());
    }
    tx.execute(
        "UPDATE pr_review_finding_dispositions SET triggered_confirmation = 1
             WHERE work_item_id = ?1 AND disposition = 'scope_disposition'
               AND owner_answer IS NULL AND confirmation_question_id IS NULL",
        [id],
    )?;
    let execution: Option<String> = tx
        .query_row(
            "SELECT id FROM work_executions WHERE work_item_id = ?1
             AND kind = 'revision_implementation' AND started_at IS NOT NULL
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [id],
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
        stage_task_board_change(&mut pending, &tx, id)?;
        stage_task_board_change(&mut pending, &tx, &root_id)?;
    }
    commit_and_publish(tx, pending, db.event_bus())?;
    Ok(())
}

/// Recover only the newest revision in an idle family. Earlier rounds remain historical.
fn is_current_idle_revision(conn: &Connection, root: &str, id: &str) -> Result<bool> {
    let family = review_badge::review_family_cte("?1", review_badge::ReviewKey::Owner);
    let live: bool = conn.query_row(
        &format!(
            "{family} SELECT EXISTS(
        SELECT 1 FROM family f JOIN work_executions e ON e.work_item_id = f.id
        WHERE e.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned'))"
        ),
        [root],
        |r| r.get(0),
    )?;
    if live {
        return Ok(false);
    }
    if !review_badge::current_head_has_findings_revision(conn, root, id)? {
        return Ok(false);
    }
    let latest: Option<String> = conn
        .query_row(
            &format!(
                "{family}
        SELECT t.id FROM family f JOIN tasks t ON t.id = f.id
        WHERE t.kind = 'revision' AND t.deleted_at IS NULL
        ORDER BY CAST(t.created_at AS INTEGER) DESC, t.rowid DESC LIMIT 1"
            ),
            [root],
            |r| r.get(0),
        )
        .optional()?;
    Ok(latest.as_deref() == Some(id))
}
