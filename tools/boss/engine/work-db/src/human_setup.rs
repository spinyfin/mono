//! Durable review of required human setup, separate from the original gap.
use super::*;

boss_feature_flags::declare_flags! {
    pub const REQUIRED_HUMAN_SETUP_TASKS: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "required_human_setup_tasks",
        description: "Review blocked worker gaps for strictly required human-only setup. The background coordinator creates or updates one human-driven setup task per PR, links named dependent work, and archives setup when its PR closes unmerged. DEFAULT ON. Turning this off restores gap-only recording and stops setup review and lifecycle mutations.",
        category: "coordinator",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
}
use boss_protocol::{GatekeeperEvent, GatekeeperEventState, GatekeeperTriggerKind, RequiredHumanSetup};

pub use boss_engine_proposal_validation::human_setup::GUIDANCE;
pub(crate) const MIGRATION_ID: &str = "20261231_2126_required_human_setup";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE required_human_setup_reviews (
            gap_id TEXT PRIMARY KEY NOT NULL REFERENCES origin_gaps(id),
            setup_json TEXT, event_id TEXT REFERENCES gatekeeper_events(id),
            attempts INTEGER NOT NULL DEFAULT 0, verdict TEXT, reason TEXT,
            task_id TEXT REFERENCES tasks(id)
        );
        CREATE INDEX required_human_setup_pending ON required_human_setup_reviews(verdict, attempts);
        CREATE TABLE required_human_setup_prs (
            product_id TEXT NOT NULL REFERENCES products(id), pr_url TEXT NOT NULL,
            task_id TEXT REFERENCES tasks(id), closed_unmerged INTEGER NOT NULL DEFAULT 0,
            created_task INTEGER NOT NULL DEFAULT 0, merged INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(product_id, pr_url)
        );
        CREATE INDEX required_human_setup_task ON required_human_setup_prs(task_id);",
    )?;
    Ok(())
}

/// Review `reason` of an accepted gap put back for review by a PR reopen. Its
/// gap may have been dispositioned since, which must not stop the setup
/// being restored.
pub(crate) const REOPENED_REVIEW_REASON: &str = "implementation PR reopened";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [crate::human_setup::REQUIRED_HUMAN_SETUP_TASKS.name],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn record_in_tx(conn: &Connection, gap: &OriginGap, setup: Option<&RequiredHumanSetup>) -> Result<bool> {
    if !enabled(conn)? || gap.blocker_kind == BlockerKind::OwnerDecision {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO required_human_setup_reviews(gap_id, setup_json) VALUES (?1, ?2)
         ON CONFLICT(gap_id) DO NOTHING",
        params![gap.id, setup.map(serde_json::to_string).transpose()?],
    )?;
    Ok(true)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Existing review retry/backoff and per-item event serialization apply.
    /// Wait for the implementation PR before asking the coordinator to judge.
    pub fn enqueue_required_human_setup_reviews(&self) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !enabled(&tx)? || crate::bg_coordinator::unavailable(&tx)? {
            return Ok(());
        }
        let mut pending = PendingEvents::new();
        let exhausted = {
            let mut stmt = tx.prepare(
                "SELECT r.gap_id, g.origin_task_id FROM required_human_setup_reviews r
                JOIN origin_gaps g ON g.id = r.gap_id JOIN gatekeeper_events e ON e.id = r.event_id
                WHERE r.verdict IS NULL AND r.attempts >= ?1 AND e.state IN ('resolved', 'passthrough')",
            )?;
            stmt.query_map([crate::review_retry::MAX_REVIEW_ATTEMPTS], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (gap, origin) in exhausted {
            let reason = "Required human setup was not established after repeated coordinator review failures; no human task was created. The blocked gap and PR disclosure remain.";
            tx.execute(
                "UPDATE required_human_setup_reviews SET verdict = 'rejected', reason = ?2 WHERE gap_id = ?1",
                params![gap, reason],
            )?;
            tx.execute("UPDATE tasks SET description = description || char(10) || char(10) || ?2, updated_at = ?3 WHERE id = ?1", params![origin, reason, now_string()])?;
            stage_task_board_change(&mut pending, &tx, &origin)?;
        }
        let active: usize = tx.query_row(
            "SELECT COUNT(*) FROM gatekeeper_events WHERE trigger_kind = 'required_human_setup' AND state IN ('queued', 'evaluating')",
            [], |r| r.get(0),
        )?;
        let slots = crate::gatekeeper::FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS.saturating_sub(active);
        let rows = {
            let mut stmt = tx.prepare(&format!(
                "SELECT g.id, g.origin_task_id, g.chain_root_id, g.execution_id, r.setup_json
                 FROM required_human_setup_reviews r JOIN origin_gaps g ON g.id = r.gap_id
                 JOIN tasks t ON t.id = g.origin_task_id JOIN tasks root ON root.id = g.chain_root_id
                 LEFT JOIN gatekeeper_events e ON e.id = r.event_id
                 WHERE r.verdict IS NULL AND r.attempts < ?2 AND (g.state = 'open' OR r.reason = ?3)
                   AND t.deleted_at IS NULL AND root.pr_url IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM required_human_setup_prs p
                     WHERE p.product_id = g.product_id AND p.pr_url = root.pr_url AND p.closed_unmerged = 1)
                   AND NOT EXISTS (SELECT 1 FROM gatekeeper_events a WHERE a.work_item_id = t.id AND a.state IN ('queued', 'evaluating'))
                   AND (e.id IS NULL OR (e.state IN ('resolved', 'passthrough') AND {}))
                 ORDER BY g.created_at, g.id LIMIT ?1", crate::review_retry::REVIEW_RETRY_BACKOFF_ELAPSED_SQL,
            ))?;
            stmt.query_map(
                params![
                    slots as i64,
                    crate::review_retry::MAX_REVIEW_ATTEMPTS,
                    REOPENED_REVIEW_REASON
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (gap_id, origin_id, root_id, execution_id, setup_json) in rows {
            // The preceding loop iteration may have enqueued another gap on this origin.
            let busy: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM gatekeeper_events WHERE work_item_id = ?1 AND state IN ('queued', 'evaluating'))", [&origin_id], |r| r.get(0))?;
            if busy {
                continue;
            }
            let origin = query_task(&tx, &origin_id)?.context("setup origin disappeared")?;
            let root = query_task(&tx, &root_id)?.context("setup root disappeared")?;
            let gap = crate::origin_gaps::origin_gaps_for_chain_in_tx(&tx, &root_id)?
                .into_iter()
                .find(|g| g.id == gap_id)
                .context("setup gap disappeared")?;
            let payload = serde_json::json!({
                "gap_id": gap.id, "summary": gap.summary, "reason": gap.reason,
                "unblock_condition": gap.unblock_condition, "origin_pr_url": root.pr_url,
                "project_id": origin.project_id,
                "proposed_setup": setup_json.map(|s| serde_json::from_str::<serde_json::Value>(&s)).transpose()?,
            });
            let event = GatekeeperEvent::builder()
                .id(next_id("gk"))
                .work_item_id(&origin.id)
                .product_id(&origin.product_id)
                .execution_id(execution_id.unwrap_or_default())
                .trigger_kind(GatekeeperTriggerKind::RequiredHumanSetup)
                .original_payload_json(payload.to_string())
                .task_snapshot_updated_at(&origin.updated_at)
                .task_description_sha256(crate::gatekeeper::task_description_sha256(&origin.description))
                .state(GatekeeperEventState::Queued)
                .created_at(now_string())
                .build();
            crate::gatekeeper::insert_gatekeeper_event_row(&tx, &event)?;
            tx.execute(
                "UPDATE required_human_setup_reviews SET event_id = ?2, attempts = attempts + 1 WHERE gap_id = ?1",
                params![gap_id, event.id],
            )?;
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
