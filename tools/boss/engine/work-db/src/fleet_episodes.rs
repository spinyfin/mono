//! Passive fleet history and the review queue, independent of work-item events.
use super::*;
use crate::gatekeeper_guard::{GatekeeperBinding, refuse};
use boss_protocol::{
    EngineCondition, FleetEpisode, FleetReviewDecision, GatekeeperDisposition, GatekeeperEvent, GatekeeperEventState,
    GatekeeperRefusal, GatekeeperResolution, GatekeeperTriggerKind,
};

const SELECT: &str = "SELECT id, condition_json, opened_at, closed_at, review_state,
    coordinator_spawn_token, review_started_at, reviewed_at, review_decision, decision_summary, evaluation_attempts FROM fleet_episodes";
pub(crate) const ACTIONS: &str = "(SELECT id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at
    FROM gatekeeper_actions UNION ALL SELECT id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at
    FROM fleet_episode_actions)";

pub fn is_fleet_event(id: &str) -> bool {
    id.starts_with("fleet_")
}

fn map_episode(row: &Row<'_>) -> rusqlite::Result<FleetEpisode> {
    fn json<T: serde::de::DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
        serde_json::from_str(&row.get::<_, String>(index)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(error))
        })
    }
    let decision: Option<String> = row.get(8)?;
    let review_decision = decision
        .map(|decision| serde_json::from_value(serde_json::json!(decision)))
        .transpose()
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(error)))?;
    Ok(FleetEpisode {
        id: row.get(0)?,
        condition: json(row, 1)?,
        opened_at: row.get(2)?,
        closed_at: row.get(3)?,
        review_state: row.get(4)?,
        coordinator_spawn_token: row.get(5)?,
        review_started_at: row.get(6)?,
        reviewed_at: row.get(7)?,
        review_decision,
        decision_summary: row.get(9)?,
        evaluation_attempts: row.get(10)?,
    })
}

pub(crate) fn matches_condition(episode: &FleetEpisode, condition: &EngineCondition) -> bool {
    condition.kind == episode.condition.kind
        && condition.scope == episode.condition.scope
        && condition.since_epoch_s == episode.condition.since_epoch_s
}

pub(crate) fn load(conn: &Connection, id: &str) -> Result<Option<FleetEpisode>> {
    Ok(conn
        .query_row(&format!("{SELECT} WHERE id = ?1"), [id], map_episode)
        .optional()?)
}

/// Reuses the dispatch envelope only; no row or fictitious task is inserted in gatekeeper_events.
pub(crate) fn event(episode: &FleetEpisode) -> Result<GatekeeperEvent> {
    let state = match episode.review_state.as_str() {
        "queued" => GatekeeperEventState::Queued,
        "evaluating" => GatekeeperEventState::Evaluating,
        "reviewed" => GatekeeperEventState::Resolved,
        _ => GatekeeperEventState::Passthrough,
    };
    Ok(GatekeeperEvent::builder()
        .id(&episode.id)
        .work_item_id("")
        .product_id("")
        .execution_id("")
        .trigger_kind(GatekeeperTriggerKind::FleetEpisode)
        .original_payload_json(serde_json::to_string(&episode.condition)?)
        .task_snapshot_updated_at("")
        .task_description_sha256("")
        .state(state)
        .evaluation_attempts(episode.evaluation_attempts)
        .created_at(episode.opened_at.to_string())
        .maybe_started_at(episode.review_started_at.map(|t| t.to_string()))
        .maybe_resolved_at(episode.reviewed_at.map(|t| t.to_string()))
        .maybe_coordinator_spawn_token(episode.coordinator_spawn_token.clone())
        .maybe_decision_summary(episode.decision_summary.clone())
        .maybe_disposition(episode.review_decision.map(|_| GatekeeperDisposition::Judged))
        .build())
}

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT value FROM metadata WHERE key = 'fleet_episode_review'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .as_deref()
        == Some("true"))
}

pub(crate) fn check_active(conn: &Connection, binding: &GatekeeperBinding) -> Result<FleetEpisode> {
    let episode = load(conn, &binding.event_id)?
        .ok_or_else(|| refuse(GatekeeperRefusal::EventRequired, "Fleet episode not found."))?;
    if !enabled(conn)?
        || episode.closed_at.is_some()
        || episode.review_state != "evaluating"
        || binding.spawn_token.is_empty()
        || episode.coordinator_spawn_token.as_deref() != Some(&binding.spawn_token)
    {
        return Err(refuse(
            GatekeeperRefusal::EventRequired,
            "Fleet review is disabled, cleared, or no longer bound to this session.",
        ));
    }
    Ok(episode)
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn close_ci_fleet_episodes(&self) -> Result<()> {
        self.connect()?.execute(
            "UPDATE fleet_episodes SET closed_at = ?1,
            review_state = CASE WHEN review_state = 'reviewed' THEN review_state ELSE 'suppressed' END
            WHERE condition_kind = 'ci_stalled' AND closed_at IS NULL",
            [boss_engine_utils::epoch_time::now_epoch_secs()],
        )?;
        Ok(())
    }

    /// A completed adapter turn without a verdict does not invent a wait or remedy.
    /// Audited remedies remain recorded; the mutation turn is never replayed.
    pub fn finish_unresolved_fleet_review(&self, id: &str, reason: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE fleet_episodes SET review_state = 'reviewed', reviewed_at = ?2,
            decision_summary = ?3
            WHERE id = ?1 AND review_state = 'evaluating'",
            params![id, boss_engine_utils::epoch_time::now_epoch_secs(), reason],
        )?;
        Ok(())
    }
    pub fn get_fleet_episode(&self, id: &str) -> Result<Option<FleetEpisode>> {
        let conn = self.connect()?;
        load(&conn, id)
    }

    pub fn list_fleet_episodes(&self, open_only: bool) -> Result<Vec<FleetEpisode>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "{SELECT} WHERE (?1 = 0 OR closed_at IS NULL) ORDER BY opened_at, id"
        ))?;
        Ok(stmt
            .query_map([open_only], map_episode)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Atomically update observations and close missing episodes. The caller supplies only
    /// conditions at their first threshold from a successful complete registry snapshot.
    pub fn reconcile_fleet_episodes(
        &self,
        conditions: &[EngineCondition],
        review_enabled: bool,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES ('fleet_episode_review', ?1)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [review_enabled.to_string()],
        )?;
        let active = {
            let mut stmt = tx.prepare(&format!("{SELECT} WHERE closed_at IS NULL"))?;
            stmt.query_map([], map_episode)?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for episode in active {
            if !conditions
                .iter()
                .any(|condition| matches_condition(&episode, condition))
            {
                tx.execute(
                    "UPDATE fleet_episodes SET closed_at = ?2,
                    review_state = CASE WHEN review_state = 'reviewed' THEN review_state ELSE 'suppressed' END
                    WHERE id = ?1",
                    params![episode.id, now],
                )?;
            }
        }
        for condition in conditions {
            tx.execute(
                "INSERT INTO fleet_episodes (id, condition_kind, scope_json, condition_json, opened_at)
                VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(condition_kind, scope_json) WHERE closed_at IS NULL
                DO UPDATE SET condition_json = excluded.condition_json",
                params![
                    next_id("fleet"),
                    condition.kind.as_str(),
                    serde_json::to_string(&condition.scope)?,
                    serde_json::to_string(condition)?,
                    now
                ],
            )?;
        }
        sync_review_queue(&tx, review_enabled)?;
        if review_enabled {
            requeue_for_escalation_floor(&tx, conditions, now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Flag writes suppress queued/in-flight authority immediately; enabling waits for a
    /// fresh registry pass instead of resurrecting a stale stored observation.
    pub fn set_fleet_episode_review(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES ('fleet_episode_review', ?1)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [enabled.to_string()],
        )?;
        if !enabled {
            sync_review_queue(&tx, false)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn active_fleet_review_events(&self) -> Result<Vec<GatekeeperEvent>> {
        let conn = self.connect()?;
        if !enabled(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(&format!(
            "{SELECT} WHERE closed_at IS NULL AND review_state IN ('queued', 'evaluating') ORDER BY opened_at, id"
        ))?;
        stmt.query_map([], map_episode)?.map(|row| event(&row?)).collect()
    }

    pub fn claim_fleet_review(&self, id: &str, token: &str) -> Result<Option<GatekeeperEvent>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !enabled(&tx)? || token.is_empty() {
            return Ok(None);
        }
        let changed = tx.execute(
            "UPDATE fleet_episodes SET review_state = 'evaluating', coordinator_spawn_token = ?2,
            review_started_at = ?3 WHERE id = ?1 AND closed_at IS NULL AND review_state = 'queued'",
            params![id, token, boss_engine_utils::epoch_time::now_epoch_secs()],
        )?;
        let claimed = if changed == 1 {
            load(&tx, id)?.as_ref().map(event).transpose()?
        } else {
            None
        };
        tx.commit()?;
        Ok(claimed)
    }

    pub fn suppress_fleet_review(&self, id: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE fleet_episodes SET review_state = 'suppressed'
            WHERE id = ?1 AND review_state IN ('queued', 'evaluating')",
            [id],
        )?;
        Ok(())
    }

    pub fn requeue_fleet_review(&self, id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE fleet_episodes SET evaluation_attempts = evaluation_attempts + 1,
            review_state = CASE WHEN evaluation_attempts + 1 >= ?2 THEN 'reviewed' ELSE 'queued' END,
            reviewed_at = CASE WHEN evaluation_attempts + 1 >= ?2 THEN ?3 END,
            decision_summary = CASE WHEN evaluation_attempts + 1 >= ?2 THEN 'Reviewer sessions repeatedly ended without a decision' END,
            coordinator_spawn_token = NULL,
            review_started_at = NULL WHERE id = ?1 AND closed_at IS NULL AND review_state = 'evaluating'
            AND EXISTS(SELECT 1 FROM metadata WHERE key = 'fleet_episode_review' AND value = 'true')",
            params![id, boss_protocol::DEFAULT_MAX_GATEKEEPER_EVALUATION_ATTEMPTS, boss_engine_utils::epoch_time::now_epoch_secs()],
        )?;
        Ok(())
    }

    pub(crate) fn resolve_fleet_review(
        &self,
        binding: &GatekeeperBinding,
        summary: &str,
        resolution: GatekeeperResolution,
    ) -> Result<crate::gatekeeper_resolution::GatekeeperResolveEffects> {
        let GatekeeperResolution::FleetEpisode { decision } = resolution else {
            return Err(refuse(
                GatekeeperRefusal::InvalidResolution,
                "Fleet episodes accept only acted, waited, or escalated outcomes.",
            ));
        };
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let episode = check_active(&tx, binding)?;
        if decision == FleetReviewDecision::Waited && episode.review_decision == Some(FleetReviewDecision::Acted) {
            return Err(refuse(
                GatekeeperRefusal::InvalidResolution,
                "A successful audited remedy must be recorded as acted.",
            ));
        }
        if decision == FleetReviewDecision::Waited && episode.review_decision == Some(FleetReviewDecision::Escalated) {
            return Err(refuse(
                GatekeeperRefusal::InvalidResolution,
                "An accepted escalation request must be recorded as escalated.",
            ));
        }
        if decision == FleetReviewDecision::Acted {
            let acted: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM fleet_episode_actions
                WHERE gatekeeper_event_id = ?1 AND action_kind = 'retry_ci_job'
                AND json_extract(detail_json, '$.status') = 'succeeded')",
                [&binding.event_id],
                |row| row.get(0),
            )?;
            if !acted {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "Acted requires a successful audited remedy.",
                ));
            }
        }
        if decision == FleetReviewDecision::Escalated
            && !WorkDb::episode_has_accepted_escalation(&tx, &binding.event_id)?
        {
            return Err(refuse(
                GatekeeperRefusal::InvalidResolution,
                "Escalated requires an accepted escalation request for this episode.",
            ));
        }
        let decision_str = match decision {
            FleetReviewDecision::Acted => "acted",
            FleetReviewDecision::Waited => "waited",
            FleetReviewDecision::Escalated => "escalated",
        };
        tx.execute(
            "UPDATE fleet_episodes SET review_state = 'reviewed', reviewed_at = ?2,
            review_decision = ?3, decision_summary = ?4 WHERE id = ?1",
            params![
                binding.event_id,
                boss_engine_utils::epoch_time::now_epoch_secs(),
                decision_str,
                summary
            ],
        )?;
        tx.commit()?;
        drop(conn);
        Ok(crate::gatekeeper_resolution::GatekeeperResolveEffects {
            detail: self.gatekeeper_event_detail(&binding.event_id)?,
            release_execution_ids: Vec::new(),
            kick_scheduler: false,
        })
    }
}

fn sync_review_queue(conn: &Connection, review_enabled: bool) -> Result<()> {
    if review_enabled {
        conn.execute(
            "UPDATE fleet_episodes SET review_state = 'queued', coordinator_spawn_token = NULL,
            review_started_at = NULL WHERE closed_at IS NULL AND review_state = 'suppressed'",
            [],
        )?;
    } else {
        conn.execute(
            "UPDATE fleet_episodes SET review_state = 'suppressed'
            WHERE closed_at IS NULL AND review_state IN ('queued', 'evaluating')",
            [],
        )?;
    }
    Ok(())
}

/// Give the background reviewer one second look when an open, un-escalated,
/// already-reviewed episode reaches its escalation persistence floor.
fn requeue_for_escalation_floor(conn: &Connection, conditions: &[EngineCondition], now: i64) -> Result<()> {
    let reviewed = {
        let mut stmt = conn.prepare(&format!(
            "{SELECT} WHERE closed_at IS NULL AND review_state = 'reviewed' AND escalation_requeued_at IS NULL"
        ))?;
        stmt.query_map([], map_episode)?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for episode in reviewed {
        if episode.review_decision == Some(FleetReviewDecision::Escalated) {
            continue;
        }
        let Some(floor) = boss_protocol::escalation_persistence_floor_secs(episode.condition.kind) else {
            continue;
        };
        let Some(live) = conditions
            .iter()
            .find(|condition| matches_condition(&episode, condition))
        else {
            continue;
        };
        if now.saturating_sub(live.since_epoch_s) < floor {
            continue;
        }
        if WorkDb::episode_has_accepted_escalation(conn, &episode.id)? {
            continue;
        }
        conn.execute(
            "UPDATE fleet_episodes
             SET review_state = 'queued',
                 coordinator_spawn_token = NULL,
                 review_started_at = NULL,
                 reviewed_at = NULL,
                 review_decision = NULL,
                 decision_summary = NULL,
                 evaluation_attempts = 0,
                 escalation_requeued_at = ?2
             WHERE id = ?1",
            params![episode.id, now],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{ConditionKind, ConditionScope, FleetConditionEvidence};

    fn stalled() -> EngineCondition {
        EngineCondition::builder()
            .kind(ConditionKind::CiStalled)
            .scope(ConditionScope::Queue("ci".into()))
            .since_epoch_s(100)
            .last_seen_epoch_s(2000)
            .evidence("Required checks have not moved")
            .recommended_handling("Inspect CI")
            .fleet_evidence(FleetConditionEvidence::CiStalled {
                waiting_pr_urls: (1..=3)
                    .map(|n| format!("https://github.com/example/repo/pull/{n}"))
                    .collect(),
                auto_retried_prs: 1,
            })
            .build()
    }

    fn claim(db: &WorkDb) -> GatekeeperBinding {
        db.reconcile_fleet_episodes(&[stalled()], true, 2000).unwrap();
        let id = db.active_fleet_review_events().unwrap()[0].id.clone();
        db.claim_fleet_review(&id, "reviewer").unwrap().unwrap();
        GatekeeperBinding {
            event_id: id,
            spawn_token: "reviewer".into(),
        }
    }

    #[test]
    fn episode_lifecycle_deduplicates_updates_closes_and_keeps_recurrence_history() {
        let db = WorkDb::open_in_memory().unwrap();
        let mut condition = stalled();
        db.reconcile_fleet_episodes(&[condition.clone()], false, 2000).unwrap();
        let first = db.list_fleet_episodes(true).unwrap().remove(0);
        condition.last_seen_epoch_s = 2100;
        db.reconcile_fleet_episodes(&[condition.clone()], false, 2100).unwrap();
        let updated = db.list_fleet_episodes(true).unwrap();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].id, first.id);
        assert_eq!(updated[0].condition.last_seen_epoch_s, 2100);
        db.reconcile_fleet_episodes(&[], false, 2200).unwrap();
        assert!(db.list_fleet_episodes(true).unwrap().is_empty());
        condition.since_epoch_s = 2300;
        db.reconcile_fleet_episodes(&[condition], true, 4100).unwrap();
        let history = db.list_fleet_episodes(false).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].closed_at, Some(2200));
        assert_ne!(history[1].id, first.id);
    }

    #[test]
    fn disable_revokes_claims_and_enable_does_not_resurrect_a_cleared_episode() {
        let db = WorkDb::open_in_memory().unwrap();
        let binding = claim(&db);
        db.set_fleet_episode_review(false).unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());
        assert!(
            db.resolve_gatekeeper_event(
                &binding,
                "Wait",
                GatekeeperResolution::FleetEpisode {
                    decision: FleetReviewDecision::Waited
                }
            )
            .is_err()
        );
        db.close_ci_fleet_episodes().unwrap();
        db.set_fleet_episode_review(true).unwrap();
        db.reconcile_fleet_episodes(&[], true, 3000).unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());
    }

    #[test]
    fn decisions_require_current_session_and_successful_remedy_for_acted() {
        let db = WorkDb::open_in_memory().unwrap();
        let binding = claim(&db);
        let wrong = GatekeeperBinding {
            event_id: binding.event_id.clone(),
            spawn_token: "other".into(),
        };
        assert!(
            db.resolve_gatekeeper_event(
                &wrong,
                "Wait",
                GatekeeperResolution::FleetEpisode {
                    decision: FleetReviewDecision::Waited
                }
            )
            .is_err()
        );
        assert!(
            db.resolve_gatekeeper_event(
                &binding,
                "Retry",
                GatekeeperResolution::FleetEpisode {
                    decision: FleetReviewDecision::Acted
                }
            )
            .is_err()
        );
        db.resolve_gatekeeper_event(
            &binding,
            "Wait for provider recovery",
            GatekeeperResolution::FleetEpisode {
                decision: FleetReviewDecision::Waited,
            },
        )
        .unwrap();
        let episode = db.get_fleet_episode(&binding.event_id).unwrap().unwrap();
        assert_eq!(episode.review_decision, Some(FleetReviewDecision::Waited));
        assert!(episode.reviewed_at.is_some());
        assert!(episode.closed_at.is_none());
        db.reconcile_fleet_episodes(&[stalled()], true, 2200).unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());
    }

    #[test]
    fn fleet_session_deaths_stop_at_the_existing_review_attempt_limit() {
        let db = WorkDb::open_in_memory().unwrap();
        let binding = claim(&db);
        for attempt in 1..=boss_protocol::DEFAULT_MAX_GATEKEEPER_EVALUATION_ATTEMPTS {
            db.requeue_fleet_review(&binding.event_id).unwrap();
            let episode = db.get_fleet_episode(&binding.event_id).unwrap().unwrap();
            assert_eq!(episode.evaluation_attempts, attempt);
            assert!(episode.review_decision.is_none());
            if attempt < boss_protocol::DEFAULT_MAX_GATEKEEPER_EVALUATION_ATTEMPTS {
                assert!(
                    db.claim_fleet_review(&binding.event_id, "replacement")
                        .unwrap()
                        .is_some()
                );
            } else {
                assert!(episode.reviewed_at.is_some());
                assert!(
                    db.claim_fleet_review(&binding.event_id, "replacement")
                        .unwrap()
                        .is_none()
                );
            }
        }
        db.reconcile_fleet_episodes(&[stalled()], true, 2200).unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());
    }

    #[test]
    fn fleet_remedy_measurement_survives_a_turn_without_a_verdict() {
        let db = WorkDb::open_in_memory().unwrap();
        let binding = claim(&db);
        let action = db
            .reserve_gatekeeper_ci_retry(
                &binding,
                "https://github.com/example/repo/pull/1",
                "job",
                None,
                serde_json::json!({"head_sha":"abc"}),
            )
            .unwrap();
        db.complete_gatekeeper_ci_retry(&action, serde_json::json!({"status":"succeeded"}))
            .unwrap();
        assert!(
            db.resolve_gatekeeper_event(
                &binding,
                "Wait",
                GatekeeperResolution::FleetEpisode {
                    decision: FleetReviewDecision::Waited
                }
            )
            .is_err()
        );
        db.finish_unresolved_fleet_review(&binding.event_id, "Reviewer finished without a recorded decision")
            .unwrap();
        let episode = db.get_fleet_episode(&binding.event_id).unwrap().unwrap();
        assert_eq!(episode.review_decision, Some(FleetReviewDecision::Acted));
        assert!(episode.reviewed_at.is_some());
    }

    #[test]
    fn fleet_ci_retry_reuses_scope_limits_and_durable_remedy_audit() {
        let db = WorkDb::open_in_memory().unwrap();
        let binding = claim(&db);
        let pr = "https://github.com/example/repo/pull/1";
        assert!(
            db.check_bg_ci_retry_allowed(&binding, "https://github.com/example/repo/pull/9", "job", None)
                .is_err()
        );
        let action = db
            .reserve_gatekeeper_ci_retry(&binding, pr, "job", None, serde_json::json!({"head_sha": "abc"}))
            .unwrap();
        assert!(
            db.check_bg_ci_retry_allowed_for_head(&binding, pr, Some("abc"), "job", None)
                .is_err()
        );
        db.complete_gatekeeper_ci_retry(&action, serde_json::json!({"status":"succeeded"}))
            .unwrap();
        db.resolve_gatekeeper_event(
            &binding,
            "Retried failed infrastructure job",
            GatekeeperResolution::FleetEpisode {
                decision: FleetReviewDecision::Acted,
            },
        )
        .unwrap();
        assert_eq!(
            db.get_fleet_episode(&binding.event_id)
                .unwrap()
                .unwrap()
                .review_decision,
            Some(FleetReviewDecision::Acted)
        );
        assert_eq!(
            db.list_gatekeeper_actions_for_event(&binding.event_id).unwrap()[0].id,
            action
        );
        db.reconcile_fleet_episodes(&[], true, 2200).unwrap();
        let second = claim(&db);
        assert!(
            db.check_bg_ci_retry_allowed_for_head(&second, pr, Some("abc"), "job", None)
                .is_err()
        );
        let conn = db.connect().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM gatekeeper_events", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
