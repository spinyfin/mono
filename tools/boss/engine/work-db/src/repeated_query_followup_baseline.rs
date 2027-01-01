//! Reference call from mono commit 09caf83b, retained only for comparable measurements.
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    pub(crate) fn baseline_enqueue_pending_followup_batches(
        &self,
        max_active: usize,
    ) -> Result<FollowupBacklogProgress> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut active_event_ids, mut active_origins): (HashSet<String>, HashSet<String>) = {
            let mut stmt = tx.prepare(
                "SELECT id, work_item_id FROM gatekeeper_events
                 WHERE trigger_kind = 'followup_proposals' AND state IN ('queued', 'evaluating')",
            )?;
            let rows: Vec<(String, String)> = collect_rows(stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?)?;
            rows.into_iter().unzip()
        };
        let mut budget = max_active.saturating_sub(active_event_ids.len());
        let candidate_groups: Vec<(String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT g.id, COALESCE(g.association_task_id, g.source_task_id)
                 FROM attention_groups g
                 WHERE g.kind = 'followup'
                   AND g.state IN ('open', 'partially_answered')
                   AND EXISTS (
                       SELECT 1 FROM attentions a
                       WHERE a.group_id = g.id AND a.answer_state = 'open'
                   )
                 ORDER BY CAST(g.created_at AS INTEGER) ASC, g.id ASC",
            )?;
            collect_rows(stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?)?
        };
        let mut enqueued = Vec::new();
        let mut remaining = 0usize;
        for (group_id, origin_id) in candidate_groups {
            let Some(origin_id) = origin_id.filter(|s| !s.is_empty()) else {
                continue;
            };
            let open_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM attentions WHERE group_id = ?1 AND answer_state = 'open' ORDER BY ordinal ASC, id ASC",
                )?;
                collect_rows(stmt.query_map([&group_id], |row| row.get(0))?)?
            };
            if open_ids.is_empty() {
                continue;
            }
            // Skip batches whose entire set of still-open members was already
            // covered by a prior `followup_proposals` event (unless that event
            // was superseded by a newer event, in which case it never got to
            // triage the follow-ups).
            let prior_payloads: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT original_payload_json FROM gatekeeper_events
                     WHERE work_item_id = ?1
                       AND trigger_kind = 'followup_proposals'
                       AND COALESCE(disposition, '') != 'superseded_by_newer_event'",
                )?;
                collect_rows(stmt.query_map([&origin_id], |row| row.get(0))?)?
            };
            let all_covered = open_ids.iter().all(|atn_id| {
                prior_payloads.iter().any(|raw| {
                    serde_json::from_str::<serde_json::Value>(raw)
                        .ok()
                        .and_then(|v| v.get("proposals").and_then(serde_json::Value::as_array).cloned())
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|p| p.get("attention_id").and_then(serde_json::Value::as_str) == Some(atn_id))
                        })
                })
            });
            if all_covered {
                continue;
            }
            // A group whose origin already has an active follow-up event only
            // refreshes that event's payload; it takes no new capacity.
            let refreshes_active = active_origins.contains(&origin_id);
            if budget == 0 && !refreshes_active {
                remaining += 1;
                continue;
            }
            match ingress_followup_proposals_in_tx(&tx, &group_id, None)? {
                GatekeeperIngressOutcome::Queued { event_id, .. } => {
                    if active_event_ids.insert(event_id.clone()) {
                        budget = budget.saturating_sub(1);
                        active_origins.insert(origin_id.clone());
                        enqueued.push(event_id);
                    }
                }
                // Another event type occupies the origin item: still pending.
                GatekeeperIngressOutcome::AlreadyActive => remaining += 1,
                // Fail-open or withdrawn outcomes are terminal and cost the
                // coordinator nothing, so they do not consume the budget.
                _ => {}
            }
        }
        tx.commit()?;
        Ok(FollowupBacklogProgress {
            enqueued,
            active: active_event_ids.len(),
            remaining,
        })
    }
}
