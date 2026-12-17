//! Transactional exhaustion for terminal Bedrock throttling.
use super::*;

// Matches the ordinary transient recovery budget. Provider cooldowns still
// use the driver's 90-second hold instead of exponential backoff.
pub(super) const MAX_BEDROCK_RETRIES: i64 = 3;

pub(super) fn exhaust_in(tx: &Connection, dead: &WorkExecution, reason: &str) -> Result<()> {
    let detail = format!(
        "Bedrock rate-limit recovery exhausted after {} retries: {reason}",
        dead.transient_failure_count
    );
    let now = now_string();
    tx.execute(
        "UPDATE work_executions SET status='failed', finished_at=COALESCE(finished_at, ?2),
         terminal_cause=NULL, last_error=?3 WHERE id=?1",
        params![dead.id, now, detail],
    )?;
    tx.execute(
        "UPDATE work_runs SET status='failed', finished_at=COALESCE(finished_at, ?2),
         error_text=?3, result_summary=?3 WHERE execution_id=?1 AND finished_at IS NULL",
        params![dead.id, now, detail],
    )?;
    // A triage execution is bound to an automation, which is not a work item.
    // Its run is settled here because no successor will ever do so.
    crate::automations::finalize_triage_run_in(
        tx,
        &dead.id,
        boss_protocol::AUTOMATION_OUTCOME_FAILED_GAVE_UP,
        None,
        Some(&detail),
    )?;
    // Filing attention must never decide whether the execution settles: an
    // error here would roll back the terminal writes above.
    let filed = attention_owner(tx, &dead.work_item_id).and_then(|(owner, subject)| {
        upsert_attention_in(
            tx,
            &owner,
            ATTENTION_KIND_RECOVERY_EXHAUSTED,
            "Worker auto-recovery exhausted retries",
            &format!(
                "{subject}{detail}\n\nResolve this attention item once the provider limit is resolved to allow the work item to be re-dispatched."
            ),
        )
    });
    if let Err(err) = filed {
        tracing::warn!(
            execution_id = %dead.id,
            work_item_id = %dead.work_item_id,
            ?err,
            "retry budget exhausted, but no attention item could be filed",
        );
    }
    Ok(())
}

/// The row that exhaustion attention is filed against, and a body prefix naming
/// the source when that row is not the execution's own work item: a triage
/// execution files against its automation's product.
fn attention_owner(tx: &Connection, work_item_id: &str) -> Result<(String, String)> {
    let automation: Option<(String, String)> = tx
        .query_row(
            "SELECT product_id, name FROM automations WHERE id = ?1",
            [work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match automation {
        Some((product_id, name)) => (product_id, format!("Automation \"{name}\": ")),
        None => (work_item_id.to_owned(), String::new()),
    })
}

pub(super) fn upsert_attention_in(
    tx: &Connection,
    work_item_id: &str,
    kind: &str,
    title: &str,
    body_markdown: &str,
) -> Result<String> {
    require_registered_attention_kind(kind)?;
    let _ = product_id_for_work_item(tx, work_item_id)?;
    let id = match reraise_open_work_item_attention(tx, work_item_id, kind)? {
        Some(id) => id,
        None => {
            let id = next_id("attn");
            let now = now_string();
            tx.execute(
                "INSERT INTO work_attention_items (
                        id, execution_id, work_item_id, kind, status, title, body_markdown, created_at,
                        resolved_at, last_raised_at
                     ) VALUES (?1, NULL, ?2, ?3, 'open', ?4, ?5, ?6, NULL, ?6)",
                params![id, work_item_id, kind, title, body_markdown, now],
            )?;
            id
        }
    };
    Ok(id)
}

#[cfg(test)]
#[path = "provider_retry/tests.rs"]
mod tests;
