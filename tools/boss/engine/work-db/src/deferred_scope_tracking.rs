//! Origin visibility and the transactional projection of classified routing.
use crate::*;
use boss_engine_storage_values::attention_kinds::DEFERRED_SCOPE_CANDIDATE_NOTICE;

const FLAG_KEY: &str = "deferred_scope_classified_routing";

pub(crate) fn classified_routing_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [FLAG_KEY], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the live flag at boot and on set/unset for question transactions.
    pub fn set_deferred_scope_classified_routing(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![FLAG_KEY, if enabled { "true" } else { "false" }],
        )?;
        let mut pending = PendingEvents::new();
        if enabled {
            // Repair visibility for candidates recorded before origin notices existed.
            let origins = {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT work_item_id FROM candidate_origins
                     WHERE source_key LIKE 'deferred-scope:%'
                     UNION SELECT work_item_id FROM work_attention_items
                     WHERE kind = ?1 AND status = 'open' AND work_item_id IS NOT NULL",
                )?;
                stmt.query_map([DEFERRED_SCOPE_CANDIDATE_NOTICE], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for origin in origins {
                refresh_notice(&tx, &origin)?;
                crate::stage_task_board_change(&mut pending, &tx, &origin)?;
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}

/// The existing origin attention surface remains available while candidates
/// have no owner list/accept surface. Aggregate all pending remainders so a
/// second declaration cannot hide the first, and remove the notice when none remain.
pub(crate) fn refresh_notice(conn: &Connection, origin_id: &str) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT c.id, c.name, c.rationale FROM candidate_tasks c
         JOIN candidate_origins o ON o.candidate_id = c.id
         JOIN tasks t ON t.id = o.work_item_id AND t.deleted_at IS NULL
         WHERE o.work_item_id = ?1 AND o.source_key LIKE 'deferred-scope:%'
           AND c.state IN ('unreviewed', 'kept') AND c.closure_reason IS NULL
         ORDER BY c.id",
    )?;
    let candidates = stmt
        .query_map([origin_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if candidates.is_empty() {
        crate::dispatch_helpers::resolve_attention_kind_in_tx(conn, origin_id, DEFERRED_SCOPE_CANDIDATE_NOTICE)?;
        return Ok(());
    }
    let mut body = "The following work was left out of this PR. It is saved for consideration, but no task is scheduled. Decide whether to request this work separately or accept the gap.\n\n".to_owned();
    for (_, name, reason) in candidates {
        body.push_str(&format!("- {name}: {reason}\n"));
    }
    crate::workitems::upsert_refreshing_work_item_attention_in_tx(
        conn,
        origin_id,
        DEFERRED_SCOPE_CANDIDATE_NOTICE,
        "Deferred work has no scheduled task",
        &body,
    )
}

pub(crate) fn refresh_candidate_notices(conn: &Connection, candidate_id: &str) -> Result<()> {
    for origin in crate::candidate_tasks::candidate_origins_in_tx(conn, candidate_id)? {
        refresh_notice(conn, &origin.work_item_id)?;
    }
    Ok(())
}

/// Intake may deduplicate directly to an open task without a candidate origin.
/// Resolve the applied proposal, including its finding, instead of relying on prose.
pub(crate) fn covering_tasks(conn: &Connection, work_item_id: &str, finding_id: &str) -> Result<Vec<Task>> {
    let mut stmt = conn.prepare(
        "SELECT p.payload_json, t.id FROM worker_proposals p
         JOIN tasks t ON t.id = p.applied_ref
         WHERE p.work_item_id = ?1 AND p.kind = 'deferred_scope' AND p.state = 'applied'
           AND t.id != p.work_item_id AND t.deleted_at IS NULL
           AND t.status NOT IN ('done', 'archived')",
    )?;
    let rows = stmt
        .query_map([work_item_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut tasks = Vec::new();
    for (payload, id) in rows {
        let payload: boss_protocol::DeferredScopeProposalPayload = serde_json::from_str(&payload)?;
        if payload.finding.as_deref() == Some(finding_id) {
            tasks.extend(query_task(conn, &id)?);
        }
    }
    Ok(tasks)
}
