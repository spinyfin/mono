//! Escalation admission checks, would-have-fired recording, refusal accounting,
//! and read-only verification for fleet episodes.

use std::str::FromStr;

use boss_protocol::{
    ConditionKind, ESCALATION_CAP_7D_MAX, ESCALATION_CAP_7D_WINDOW_SECS, ESCALATION_CAP_24H_MAX,
    ESCALATION_CAP_24H_WINDOW_SECS, ESCALATION_CI_STALL_MIN_WAITING_PRS, ESCALATION_EPISODE_DEDUP_SECS,
    ESCALATION_NOTE_MAX_CHARS, EngineCondition, EscalationRecord, EscalationRefusalReason, EscalationRequestOutcome,
    EscalationSource, EscalationStatus, FleetConditionEvidence, escalation_persistence_floor_secs,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::*;
use crate::fleet_episodes;

pub const DISABLED_MESSAGE: &str = "Fleet episode escalation requests are disabled (`fleet_episode_review` is off).";

fn meets_impact_floor(condition: &EngineCondition, ci_stall_enabled: bool) -> bool {
    match (condition.kind, &condition.fleet_evidence) {
        (
            ConditionKind::InfrastructureUnreachable,
            Some(FleetConditionEvidence::InfrastructureUnreachable { waiting_items, .. }),
        ) => *waiting_items > 0,
        (ConditionKind::CiStalled, Some(FleetConditionEvidence::CiStalled { waiting_pr_urls, .. })) => {
            ci_stall_enabled && waiting_pr_urls.len() >= ESCALATION_CI_STALL_MIN_WAITING_PRS
        }
        (
            ConditionKind::MergeDetectionStalled,
            Some(FleetConditionEvidence::MergeDetectionStalled {
                consecutive_abandoned, ..
            }),
        ) => *consecutive_abandoned > 0,
        _ => false,
    }
}

fn record_refusal(
    conn: &Connection,
    episode_id: &str,
    condition_kind: Option<ConditionKind>,
    reason: EscalationRefusalReason,
    detail: &str,
    reviewer_note: &str,
    now_epoch_s: i64,
) -> Result<EscalationRequestOutcome> {
    conn.execute(
        "INSERT INTO fleet_escalation_refusals
         (id, episode_id, condition_kind, reason, detail, reviewer_note, refused_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            next_id("esr"),
            episode_id,
            condition_kind.map(ConditionKind::as_str),
            reason.as_str(),
            detail,
            reviewer_note,
            now_epoch_s,
        ],
    )?;
    Ok(EscalationRequestOutcome::Refused {
        reason,
        message: detail.to_owned(),
    })
}

fn parse_status(raw: &str, col: usize) -> rusqlite::Result<EscalationStatus> {
    EscalationStatus::from_str(raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(err)),
        )
    })
}

fn parse_source(raw: &str, col: usize) -> rusqlite::Result<EscalationSource> {
    EscalationSource::from_str(raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(err)),
        )
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Evaluate a background-reviewer escalation request atomically against
    /// storage and the caller's fresh live condition registry snapshot.
    ///
    /// Checks `fleet_episode_review` inside the immediate write transaction:
    /// when off, returns [`EscalationRequestOutcome::Disabled`] without writing
    /// to `fleet_escalations` or `fleet_escalation_refusals`.
    pub fn request_fleet_escalation(
        &self,
        binding: &crate::gatekeeper_guard::GatekeeperBinding,
        episode_id: &str,
        note: &str,
        live_conditions: &[EngineCondition],
        ci_stall_enabled: bool,
        now_epoch_s: i64,
    ) -> Result<EscalationRequestOutcome> {
        let episode_id = episode_id.trim();
        let trimmed_note = note.trim();

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !fleet_episodes::enabled(&tx)? {
            return Ok(EscalationRequestOutcome::Disabled {
                message: DISABLED_MESSAGE.to_owned(),
            });
        }
        if !fleet_episodes::is_fleet_event(&binding.event_id)
            || binding.event_id != episode_id
            || binding.spawn_token.is_empty()
        {
            return Err(crate::gatekeeper_guard::refuse(
                boss_protocol::GatekeeperRefusal::EventRequired,
                "Fleet escalation requests must bind to the active evaluating fleet-episode turn.",
            ));
        }

        let episode = fleet_episodes::load(&tx, episode_id)?;
        if let Some(ref ep) = episode
            && ep.closed_at.is_none()
            && (ep.review_state != "evaluating"
                || ep.coordinator_spawn_token.as_deref() != Some(binding.spawn_token.as_str()))
        {
            return Err(crate::gatekeeper_guard::refuse(
                boss_protocol::GatekeeperRefusal::EventRequired,
                "Fleet episode is not currently being evaluated by this session.",
            ));
        }

        if trimmed_note.is_empty() || trimmed_note.chars().count() > ESCALATION_NOTE_MAX_CHARS {
            let detail = if trimmed_note.is_empty() {
                "Escalation note must not be empty.".to_owned()
            } else {
                format!(
                    "Escalation note exceeds {ESCALATION_NOTE_MAX_CHARS} characters ({} chars).",
                    trimmed_note.chars().count()
                )
            };
            let outcome = record_refusal(
                &tx,
                episode_id,
                None,
                EscalationRefusalReason::InvalidNote,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        }

        let Some(episode) = episode else {
            let detail = format!("Fleet episode `{episode_id}` was not found.");
            let outcome = record_refusal(
                &tx,
                episode_id,
                None,
                EscalationRefusalReason::EpisodeNotFound,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        };

        let kind = episode.condition.kind;

        if episode.closed_at.is_some() {
            let detail = format!("Fleet episode `{episode_id}` is already closed.");
            let outcome = record_refusal(
                &tx,
                episode_id,
                Some(kind),
                EscalationRefusalReason::EpisodeNotActive,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        }

        let Some(persistence_floor_secs) = escalation_persistence_floor_secs(kind) else {
            let detail = format!(
                "Condition `{}` is not on the urgent escalation allowlist.",
                kind.as_str()
            );
            let outcome = record_refusal(
                &tx,
                episode_id,
                Some(kind),
                EscalationRefusalReason::ConditionNotAllowed,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        };

        let Some(live_condition) = live_conditions
            .iter()
            .find(|condition| fleet_episodes::matches_condition(&episode, condition))
        else {
            let detail = format!(
                "Fleet episode `{episode_id}` (`{}`) is no longer active in the live condition registry.",
                kind.as_str()
            );
            let outcome = record_refusal(
                &tx,
                episode_id,
                Some(kind),
                EscalationRefusalReason::EpisodeNotActive,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        };

        let persisted_secs = now_epoch_s.saturating_sub(live_condition.since_epoch_s);
        if persisted_secs < persistence_floor_secs {
            let detail = format!(
                "Condition `{}` has persisted for {}s, below the {}s escalation persistence floor.",
                kind.as_str(),
                persisted_secs,
                persistence_floor_secs
            );
            let outcome = record_refusal(
                &tx,
                episode_id,
                Some(kind),
                EscalationRefusalReason::PersistenceFloorUnmet,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        }

        if !meets_impact_floor(live_condition, ci_stall_enabled) {
            let detail = format!(
                "Condition `{}` does not currently meet its escalation impact floor.",
                kind.as_str()
            );
            let outcome = record_refusal(
                &tx,
                episode_id,
                Some(kind),
                EscalationRefusalReason::ImpactFloorUnmet,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        }

        let dedup_cutoff = now_epoch_s.saturating_sub(ESCALATION_EPISODE_DEDUP_SECS);
        let recent_same_episode: Option<i64> = tx
            .query_row(
                "SELECT requested_at FROM fleet_escalations
                 WHERE episode_id = ?1
                   AND status IN ('would_have_fired', 'delivered')
                   AND requested_at > ?2
                 ORDER BY requested_at DESC
                 LIMIT 1",
                params![episode_id, dedup_cutoff],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(last_ts) = recent_same_episode {
            let detail = format!(
                "Fleet episode `{episode_id}` was already escalated {}s ago (6h dedup window).",
                now_epoch_s.saturating_sub(last_ts)
            );
            let outcome = record_refusal(
                &tx,
                episode_id,
                Some(kind),
                EscalationRefusalReason::EpisodeAlreadyEscalated,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        }

        let count_24h: i64 = tx.query_row(
            "SELECT COUNT(*) FROM fleet_escalations
             WHERE status IN ('would_have_fired', 'delivered')
               AND requested_at > ?1",
            [now_epoch_s.saturating_sub(ESCALATION_CAP_24H_WINDOW_SECS)],
            |row| row.get(0),
        )?;
        if count_24h as u64 >= ESCALATION_CAP_24H_MAX {
            let detail =
                format!("24-hour escalation cap reached ({count_24h}/{ESCALATION_CAP_24H_MAX} in the last 24h).");
            let outcome = record_refusal(
                &tx,
                episode_id,
                Some(kind),
                EscalationRefusalReason::RateCap24h,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        }

        let count_7d: i64 = tx.query_row(
            "SELECT COUNT(*) FROM fleet_escalations
             WHERE status IN ('would_have_fired', 'delivered')
               AND requested_at > ?1",
            [now_epoch_s.saturating_sub(ESCALATION_CAP_7D_WINDOW_SECS)],
            |row| row.get(0),
        )?;
        if count_7d as u64 >= ESCALATION_CAP_7D_MAX {
            let detail = format!("7-day escalation cap reached ({count_7d}/{ESCALATION_CAP_7D_MAX} in the last 7d).");
            let outcome = record_refusal(
                &tx,
                episode_id,
                Some(kind),
                EscalationRefusalReason::RateCap7d,
                &detail,
                trimmed_note,
                now_epoch_s,
            )?;
            tx.commit()?;
            return Ok(outcome);
        }

        let id = next_id("esc");
        let scope_json = serde_json::to_string(&live_condition.scope)?;
        let condition_json = serde_json::to_string(live_condition)?;
        tx.execute(
            "INSERT INTO fleet_escalations
             (id, episode_id, condition_kind, scope_json, condition_json, reviewer_note, source, status, requested_at, delivered_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'reviewer', 'would_have_fired', ?7, NULL)",
            params![
                id,
                episode_id,
                kind.as_str(),
                scope_json,
                condition_json,
                trimmed_note,
                now_epoch_s,
            ],
        )?;
        tx.execute(
            "UPDATE fleet_episodes
             SET review_decision = 'escalated'
             WHERE id = ?1 AND review_decision IS NULL",
            [episode_id],
        )?;
        tx.commit()?;

        let record = EscalationRecord::builder()
            .id(id)
            .episode_id(episode_id)
            .condition(live_condition.clone())
            .evidence(live_condition.evidence.clone())
            .requested_at_epoch_s(now_epoch_s)
            .reviewer_note(trimmed_note)
            .source(EscalationSource::Reviewer)
            .status(EscalationStatus::WouldHaveFired)
            .still_active(true)
            .build();
        Ok(EscalationRequestOutcome::WouldHaveFired {
            escalation: Box::new(record),
        })
    }

    /// Read-only verification of an escalation id against storage and the
    /// live condition registry snapshot. Available regardless of
    /// `fleet_episode_review`.
    pub fn verify_fleet_escalation(
        &self,
        id: &str,
        live_conditions: &[EngineCondition],
    ) -> Result<Option<EscalationRecord>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let row = tx
            .query_row(
                "SELECT e.id, e.episode_id, e.reviewer_note, e.source, e.status,
                        e.requested_at, e.delivered_at
                 FROM fleet_escalations e
                 WHERE e.id = ?1",
                [id.trim()],
                |row| {
                    let source_raw: String = row.get(3)?;
                    let status_raw: String = row.get(4)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        parse_source(&source_raw, 3)?,
                        parse_status(&status_raw, 4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                    ))
                },
            )
            .optional()?;

        let Some((esc_id, episode_id, reviewer_note, source, status, requested_at_epoch_s, delivered_at_epoch_s)) = row
        else {
            return Ok(None);
        };

        let Some(episode) = fleet_episodes::load(&tx, &episode_id)? else {
            return Ok(None);
        };

        let live_match = if episode.closed_at.is_none() {
            live_conditions
                .iter()
                .find(|condition| fleet_episodes::matches_condition(&episode, condition))
        } else {
            None
        };

        let still_active = live_match.is_some();
        let current_condition = live_match.cloned().unwrap_or(episode.condition);
        let evidence = current_condition.evidence.clone();

        Ok(Some(
            EscalationRecord::builder()
                .id(esc_id)
                .episode_id(episode_id)
                .condition(current_condition)
                .evidence(evidence)
                .requested_at_epoch_s(requested_at_epoch_s)
                .reviewer_note(reviewer_note)
                .source(source)
                .status(status)
                .still_active(still_active)
                .maybe_delivered_at_epoch_s(delivered_at_epoch_s)
                .maybe_episode_closed_at_epoch_s(episode.closed_at)
                .build(),
        ))
    }

    pub(crate) fn episode_has_accepted_escalation(conn: &Connection, episode_id: &str) -> Result<bool> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM fleet_escalations
                WHERE episode_id = ?1 AND status IN ('would_have_fired', 'delivered')
             )",
            [episode_id],
            |row| row.get(0),
        )?;
        Ok(exists)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{ConditionScope, FleetReviewDecision, GatekeeperResolution};

    fn ci_condition(since: i64, pr_count: usize) -> EngineCondition {
        EngineCondition::builder()
            .kind(ConditionKind::CiStalled)
            .scope(ConditionScope::Queue("ci".into()))
            .since_epoch_s(since)
            .last_seen_epoch_s(since + 100)
            .evidence(format!("{pr_count} open PR(s) waiting on stalled required checks"))
            .recommended_handling("Inspect CI provider status")
            .fleet_evidence(FleetConditionEvidence::CiStalled {
                waiting_pr_urls: (1..=pr_count)
                    .map(|n| format!("https://github.com/example/repo/pull/{n}"))
                    .collect(),
                auto_retried_prs: 1,
            })
            .build()
    }

    fn infra_condition(since: i64, host: &str, waiting_items: usize) -> EngineCondition {
        EngineCondition::builder()
            .kind(ConditionKind::InfrastructureUnreachable)
            .scope(ConditionScope::Queue(format!(
                "infrastructure:{host}:https://exec.test"
            )))
            .since_epoch_s(since)
            .last_seen_epoch_s(since + 100)
            .evidence(format!("{waiting_items} work item(s) waiting on {host}"))
            .recommended_handling("Inspect network probes")
            .fleet_evidence(FleetConditionEvidence::InfrastructureUnreachable {
                host_id: host.into(),
                endpoint: "https://exec.test".into(),
                waiting_items,
            })
            .build()
    }

    fn merge_condition(since: i64, consecutive_abandoned: u32) -> EngineCondition {
        EngineCondition::builder()
            .kind(ConditionKind::MergeDetectionStalled)
            .scope(ConditionScope::Queue("merge_detection".into()))
            .since_epoch_s(since)
            .last_seen_epoch_s(since + 100)
            .evidence(format!(
                "{consecutive_abandoned} consecutive detection passes abandoned"
            ))
            .recommended_handling("Inspect merge poller")
            .fleet_evidence(FleetConditionEvidence::MergeDetectionStalled {
                consecutive_abandoned,
                unfinished_items: 4,
            })
            .build()
    }

    fn claim_episode(
        db: &WorkDb,
        condition: &EngineCondition,
        opened_at: i64,
    ) -> crate::gatekeeper_guard::GatekeeperBinding {
        db.reconcile_fleet_episodes(std::slice::from_ref(condition), true, opened_at)
            .unwrap();
        let id = db
            .list_fleet_episodes(true)
            .unwrap()
            .into_iter()
            .find(|ep| fleet_episodes::matches_condition(ep, condition))
            .unwrap()
            .id;
        db.claim_fleet_review(&id, "tok_test").unwrap().unwrap();
        crate::gatekeeper_guard::GatekeeperBinding {
            event_id: id,
            spawn_token: "tok_test".into(),
        }
    }

    fn refusal_rows(db: &WorkDb) -> Vec<(String, String)> {
        let conn = db.connect().unwrap();
        let mut stmt = conn
            .prepare("SELECT episode_id, reason FROM fleet_escalation_refusals ORDER BY refused_at, id")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn escalation_count(db: &WorkDb) -> i64 {
        db.connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM fleet_escalations", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn disabled_flag_returns_typed_disabled_without_writing_any_record() {
        let db = WorkDb::open_in_memory().unwrap();
        let cond = infra_condition(1_000, "host-a", 2);
        let binding = claim_episode(&db, &cond, 1_600);
        // Flip the kill switch off in storage; the immediate write tx must catch it.
        db.set_fleet_episode_review(false).unwrap();

        let outcome = db
            .request_fleet_escalation(&binding, &binding.event_id, "Outage continues", &[cond], true, 3_000)
            .unwrap();
        assert!(matches!(outcome, EscalationRequestOutcome::Disabled { .. }));
        assert_eq!(escalation_count(&db), 0);
        assert!(refusal_rows(&db).is_empty());
    }

    #[test]
    fn unbound_or_non_evaluating_episode_is_rejected_without_writing_records() {
        let db = WorkDb::open_in_memory().unwrap();
        let cond = infra_condition(1_000, "host-a", 2);
        db.reconcile_fleet_episodes(std::slice::from_ref(&cond), true, 1_600)
            .unwrap();
        let ep_id = db.list_fleet_episodes(true).unwrap()[0].id.clone();

        // Still queued (never claimed) -> rejected, zero rows written.
        let queued_binding = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: ep_id.clone(),
            spawn_token: "tok_1".into(),
        };
        assert!(
            db.request_fleet_escalation(
                &queued_binding,
                &ep_id,
                "Outage",
                std::slice::from_ref(&cond),
                true,
                3_000
            )
            .is_err()
        );

        // Claimed by tok_1, called with tok_other -> rejected, zero rows written.
        db.claim_fleet_review(&ep_id, "tok_1").unwrap().unwrap();
        let wrong_token = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: ep_id.clone(),
            spawn_token: "tok_other".into(),
        };
        assert!(
            db.request_fleet_escalation(&wrong_token, &ep_id, "Outage", std::slice::from_ref(&cond), true, 3_000)
                .is_err()
        );

        // Bound to a different event -> rejected, zero rows written.
        let other_binding = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: "fleet_other".into(),
            spawn_token: "tok_1".into(),
        };
        assert!(
            db.request_fleet_escalation(&other_binding, &ep_id, "Outage", &[cond], true, 3_000)
                .is_err()
        );

        assert_eq!(escalation_count(&db), 0);
        assert!(refusal_rows(&db).is_empty());
        assert_eq!(db.get_fleet_episode(&ep_id).unwrap().unwrap().review_decision, None);
    }

    #[test]
    fn refusal_invalid_note_blank_and_oversize_are_counted() {
        let db = WorkDb::open_in_memory().unwrap();
        let cond = infra_condition(1_000, "host-a", 2);
        let binding = claim_episode(&db, &cond, 1_600);

        let blank = db
            .request_fleet_escalation(
                &binding,
                &binding.event_id,
                "   \n\t ",
                std::slice::from_ref(&cond),
                true,
                3_000,
            )
            .unwrap();
        assert!(matches!(
            blank,
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::InvalidNote,
                ..
            }
        ));

        let too_long = "x".repeat(ESCALATION_NOTE_MAX_CHARS + 1);
        let oversize = db
            .request_fleet_escalation(&binding, &binding.event_id, &too_long, &[cond], true, 3_001)
            .unwrap();
        assert!(matches!(
            oversize,
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::InvalidNote,
                ..
            }
        ));
        assert_eq!(escalation_count(&db), 0);
        assert_eq!(
            refusal_rows(&db),
            vec![
                (binding.event_id.clone(), "invalid_note".into()),
                (binding.event_id, "invalid_note".into()),
            ]
        );
    }

    #[test]
    fn refusal_episode_not_found_is_counted() {
        let db = WorkDb::open_in_memory().unwrap();
        db.set_fleet_episode_review(true).unwrap();
        let binding = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: "fleet_missing".into(),
            spawn_token: "tok_test".into(),
        };
        let outcome = db
            .request_fleet_escalation(&binding, "fleet_missing", "Still down", &[], true, 5_000)
            .unwrap();
        assert!(matches!(
            outcome,
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::EpisodeNotFound,
                ..
            }
        ));
        assert_eq!(escalation_count(&db), 0);
        assert_eq!(
            refusal_rows(&db),
            vec![("fleet_missing".into(), "episode_not_found".into())]
        );
    }

    #[test]
    fn refusal_episode_not_active_covers_closed_db_row_and_cleared_live_registry() {
        let db = WorkDb::open_in_memory().unwrap();
        let cond = infra_condition(1_000, "host-a", 2);
        let binding = claim_episode(&db, &cond, 1_600);

        // Open in DB, but absent from live registry snapshot.
        let cleared_live = db
            .request_fleet_escalation(&binding, &binding.event_id, "Still down", &[], true, 3_000)
            .unwrap();
        assert!(matches!(
            cleared_live,
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::EpisodeNotActive,
                ..
            }
        ));

        // Closed in DB even if caller passes a matching condition.
        db.reconcile_fleet_episodes(&[], true, 3_100).unwrap();
        let closed_db = db
            .request_fleet_escalation(&binding, &binding.event_id, "Still down", &[cond], true, 3_200)
            .unwrap();
        assert!(matches!(
            closed_db,
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::EpisodeNotActive,
                ..
            }
        ));
        assert_eq!(escalation_count(&db), 0);
        assert_eq!(refusal_rows(&db).len(), 2);
        assert!(refusal_rows(&db).iter().all(|(_, r)| r == "episode_not_active"));
    }

    #[test]
    fn refusal_condition_not_allowed_rejects_conditions_off_the_closed_list() {
        let db = WorkDb::open_in_memory().unwrap();
        let quota = EngineCondition::builder()
            .kind(ConditionKind::DriverQuotaExhausted)
            .scope(ConditionScope::Driver("claude".into()))
            .since_epoch_s(1_000)
            .last_seen_epoch_s(2_000)
            .evidence("Claude quota exhausted")
            .recommended_handling("Wait for quota reset")
            .build();
        let binding = claim_episode(&db, &quota, 1_600);

        let outcome = db
            .request_fleet_escalation(&binding, &binding.event_id, "Quota is out", &[quota], true, 10_000)
            .unwrap();
        assert!(matches!(
            outcome,
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::ConditionNotAllowed,
                ..
            }
        ));
        assert_eq!(escalation_count(&db), 0);
        assert_eq!(
            refusal_rows(&db),
            vec![(binding.event_id, "condition_not_allowed".into())]
        );
    }

    #[test]
    fn refusal_persistence_floor_unmet_checks_exact_floor_per_condition() {
        let cases = [
            infra_condition(1_000, "host-a", 1),
            ci_condition(1_000, 3),
            merge_condition(1_000, 2),
        ];
        for cond in cases {
            let db = WorkDb::open_in_memory().unwrap();
            let floor = escalation_persistence_floor_secs(cond.kind).expect("condition must be allowlisted");
            let binding = claim_episode(&db, &cond, 1_600);
            let before = db
                .request_fleet_escalation(
                    &binding,
                    &binding.event_id,
                    "Too early",
                    std::slice::from_ref(&cond),
                    true,
                    1_000 + floor - 1,
                )
                .unwrap();
            assert!(
                matches!(
                    before,
                    EscalationRequestOutcome::Refused {
                        reason: EscalationRefusalReason::PersistenceFloorUnmet,
                        ..
                    }
                ),
                "expected PersistenceFloorUnmet for {:?} at floor-1, got {before:?}",
                cond.kind
            );
            assert_eq!(escalation_count(&db), 0);
            assert_eq!(
                refusal_rows(&db),
                vec![(binding.event_id.clone(), "persistence_floor_unmet".into())]
            );

            let at_floor = db
                .request_fleet_escalation(
                    &binding,
                    &binding.event_id,
                    "At persistence floor",
                    std::slice::from_ref(&cond),
                    true,
                    1_000 + floor,
                )
                .unwrap();
            assert!(
                matches!(at_floor, EscalationRequestOutcome::WouldHaveFired { .. }),
                "expected WouldHaveFired for {:?} at floor, got {at_floor:?}",
                cond.kind
            );
            assert_eq!(escalation_count(&db), 1);
        }
    }

    #[test]
    fn refusal_impact_floor_unmet_checks_live_evidence_and_ci_flag() {
        let db = WorkDb::open_in_memory().unwrap();

        let infra_binding = claim_episode(&db, &infra_condition(1_000, "host-a", 1), 1_600);
        let infra_zero = infra_condition(1_000, "host-a", 0);
        assert!(matches!(
            db.request_fleet_escalation(
                &infra_binding,
                &infra_binding.event_id,
                "No waiting work",
                &[infra_zero],
                true,
                5_000
            )
            .unwrap(),
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::ImpactFloorUnmet,
                ..
            }
        ));

        let ci_binding = claim_episode(&db, &ci_condition(1_000, 3), 2_800);
        let ci_two_prs = ci_condition(1_000, 2);
        assert!(matches!(
            db.request_fleet_escalation(
                &ci_binding,
                &ci_binding.event_id,
                "Only two PRs",
                &[ci_two_prs],
                true,
                5_000
            )
            .unwrap(),
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::ImpactFloorUnmet,
                ..
            }
        ));
        let ci_three_prs = ci_condition(1_000, 3);
        assert!(matches!(
            db.request_fleet_escalation(
                &ci_binding,
                &ci_binding.event_id,
                "Detector disabled",
                &[ci_three_prs],
                false,
                5_000
            )
            .unwrap(),
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::ImpactFloorUnmet,
                ..
            }
        ));

        let merge_binding = claim_episode(&db, &merge_condition(1_000, 2), 1_900);
        let merge_zero = merge_condition(1_000, 0);
        assert!(matches!(
            db.request_fleet_escalation(
                &merge_binding,
                &merge_binding.event_id,
                "Zero abandoned",
                &[merge_zero],
                true,
                5_000
            )
            .unwrap(),
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::ImpactFloorUnmet,
                ..
            }
        ));

        assert_eq!(escalation_count(&db), 0);
        assert_eq!(refusal_rows(&db).len(), 4);
        assert!(refusal_rows(&db).iter().all(|(_, r)| r == "impact_floor_unmet"));
    }

    #[test]
    fn refusal_episode_already_escalated_enforces_six_hour_dedup_window() {
        let db = WorkDb::open_in_memory().unwrap();
        let cond = infra_condition(1_000, "host-a", 2);
        let binding = claim_episode(&db, &cond, 1_600);

        let first = db
            .request_fleet_escalation(
                &binding,
                &binding.event_id,
                "First escalation",
                std::slice::from_ref(&cond),
                true,
                10_000,
            )
            .unwrap();
        assert!(matches!(first, EscalationRequestOutcome::WouldHaveFired { .. }));

        // 1 second before 6 hours have elapsed -> refused.
        let dup = db
            .request_fleet_escalation(
                &binding,
                &binding.event_id,
                "Second escalation too soon",
                std::slice::from_ref(&cond),
                true,
                10_000 + ESCALATION_EPISODE_DEDUP_SECS - 1,
            )
            .unwrap();
        assert!(matches!(
            dup,
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::EpisodeAlreadyEscalated,
                ..
            }
        ));

        // Exactly 6 hours later -> allowed again.
        let second = db
            .request_fleet_escalation(
                &binding,
                &binding.event_id,
                "Still down after 6h",
                &[cond],
                true,
                10_000 + ESCALATION_EPISODE_DEDUP_SECS,
            )
            .unwrap();
        assert!(matches!(second, EscalationRequestOutcome::WouldHaveFired { .. }));
        assert_eq!(escalation_count(&db), 2);
        assert_eq!(
            refusal_rows(&db),
            vec![(binding.event_id, "episode_already_escalated".into())]
        );
    }

    #[test]
    fn refusal_rate_cap_24h_allows_two_and_refuses_third_across_conditions() {
        let db = WorkDb::open_in_memory().unwrap();
        let c1 = infra_condition(1_000, "host-1", 1);
        let c2 = ci_condition(1_000, 3);
        let c3 = merge_condition(1_000, 2);
        let live = vec![c1.clone(), c2.clone(), c3.clone()];
        db.reconcile_fleet_episodes(&live, true, 2_800).unwrap();
        let eps = db.list_fleet_episodes(true).unwrap();
        let bind_for = |c: &EngineCondition| {
            let id = eps
                .iter()
                .find(|ep| fleet_episodes::matches_condition(ep, c))
                .unwrap()
                .id
                .clone();
            db.claim_fleet_review(&id, "tok_24h").unwrap().unwrap();
            crate::gatekeeper_guard::GatekeeperBinding {
                event_id: id,
                spawn_token: "tok_24h".into(),
            }
        };
        let b1 = bind_for(&c1);
        let b2 = bind_for(&c2);
        let b3 = bind_for(&c3);

        assert!(matches!(
            db.request_fleet_escalation(&b1, &b1.event_id, "one", &live, true, 10_000)
                .unwrap(),
            EscalationRequestOutcome::WouldHaveFired { .. }
        ));
        assert!(matches!(
            db.request_fleet_escalation(&b2, &b2.event_id, "two", &live, true, 10_100)
                .unwrap(),
            EscalationRequestOutcome::WouldHaveFired { .. }
        ));
        assert!(matches!(
            db.request_fleet_escalation(&b3, &b3.event_id, "three", &live, true, 10_200)
                .unwrap(),
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::RateCap24h,
                ..
            }
        ));

        // Once the first escalation falls outside the 24h window, the third succeeds.
        assert!(matches!(
            db.request_fleet_escalation(
                &b3,
                &b3.event_id,
                "after 24h",
                &live,
                true,
                10_000 + ESCALATION_CAP_24H_WINDOW_SECS
            )
            .unwrap(),
            EscalationRequestOutcome::WouldHaveFired { .. }
        ));
        assert_eq!(refusal_rows(&db), vec![(b3.event_id, "rate_cap_24h".into())]);
    }

    #[test]
    fn refusal_rate_cap_7d_allows_four_and_refuses_fifth_until_window_slides() {
        let db = WorkDb::open_in_memory().unwrap();
        let conditions: Vec<EngineCondition> = (1..=5)
            .map(|i| infra_condition(1_000, &format!("host-{i}"), 1))
            .collect();
        db.reconcile_fleet_episodes(&conditions, true, 2_000).unwrap();
        let eps = db.list_fleet_episodes(true).unwrap();
        let bindings: Vec<_> = (0..5)
            .map(|i| {
                let id = eps
                    .iter()
                    .find(|ep| fleet_episodes::matches_condition(ep, &conditions[i]))
                    .unwrap()
                    .id
                    .clone();
                db.claim_fleet_review(&id, "tok_7d").unwrap().unwrap();
                crate::gatekeeper_guard::GatekeeperBinding {
                    event_id: id,
                    spawn_token: "tok_7d".into(),
                }
            })
            .collect();

        let day = 86_400;
        let base = 100_000;
        // Day 0 and Day 2: 4 escalations total.
        for (idx, offset) in [(0, 0), (1, 60), (2, 2 * day), (3, 2 * day + 60)] {
            assert!(matches!(
                db.request_fleet_escalation(
                    &bindings[idx],
                    &bindings[idx].event_id,
                    "sustained outage",
                    &conditions,
                    true,
                    base + offset
                )
                .unwrap(),
                EscalationRequestOutcome::WouldHaveFired { .. }
            ));
        }

        // Day 4: 24h count is 0, but 7d count is 4 -> RateCap7d.
        let fifth = db
            .request_fleet_escalation(
                &bindings[4],
                &bindings[4].event_id,
                "fifth in 7d",
                &conditions,
                true,
                base + 4 * day,
            )
            .unwrap();
        assert!(matches!(
            fifth,
            EscalationRequestOutcome::Refused {
                reason: EscalationRefusalReason::RateCap7d,
                ..
            }
        ));

        // Exactly 7 days after the first escalation -> allowed again.
        let after_7d = db
            .request_fleet_escalation(
                &bindings[4],
                &bindings[4].event_id,
                "after 7d",
                &conditions,
                true,
                base + ESCALATION_CAP_7D_WINDOW_SECS,
            )
            .unwrap();
        assert!(matches!(after_7d, EscalationRequestOutcome::WouldHaveFired { .. }));
        assert_eq!(
            refusal_rows(&db),
            vec![(bindings[4].event_id.clone(), "rate_cap_7d".into())]
        );
    }

    #[test]
    fn reviewed_episode_requeues_once_at_escalation_floor_and_accepts_escalation() {
        let db = WorkDb::open_in_memory().unwrap();
        let cond = infra_condition(1_000, "host-a", 2);
        let floor = escalation_persistence_floor_secs(cond.kind).unwrap();

        // 1. Episode opens at first review threshold (600s) and is reviewed as `waited`.
        let first_binding = claim_episode(&db, &cond, 1_600);
        db.resolve_gatekeeper_event(
            &first_binding,
            "Waiting for host recovery",
            GatekeeperResolution::FleetEpisode {
                decision: FleetReviewDecision::Waited,
            },
        )
        .unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());

        // 2. Before escalation floor -> stays reviewed, not requeued.
        db.reconcile_fleet_episodes(std::slice::from_ref(&cond), true, 1_000 + floor - 1)
            .unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());

        // 3. At escalation floor with flag off -> stays reviewed, not requeued.
        db.reconcile_fleet_episodes(std::slice::from_ref(&cond), false, 1_000 + floor)
            .unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());

        // 4. At escalation floor with flag on -> requeued once with per-review fields reset.
        db.reconcile_fleet_episodes(std::slice::from_ref(&cond), true, 1_000 + floor)
            .unwrap();
        let active = db.active_fleet_review_events().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, first_binding.event_id);
        let requeued = db.get_fleet_episode(&first_binding.event_id).unwrap().unwrap();
        assert_eq!(requeued.review_state, "queued");
        assert_eq!(requeued.review_decision, None);
        assert_eq!(requeued.reviewed_at, None);
        assert_eq!(requeued.decision_summary, None);
        assert_eq!(requeued.evaluation_attempts, 0);

        // 5. Claim second look, request escalation -> accepted, resolve as Escalated.
        db.claim_fleet_review(&first_binding.event_id, "tok_second")
            .unwrap()
            .unwrap();
        let second_binding = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: first_binding.event_id.clone(),
            spawn_token: "tok_second".into(),
        };
        let accepted = db
            .request_fleet_escalation(
                &second_binding,
                &second_binding.event_id,
                "Host still unreachable at escalation floor",
                std::slice::from_ref(&cond),
                true,
                1_000 + floor,
            )
            .unwrap();
        assert!(matches!(accepted, EscalationRequestOutcome::WouldHaveFired { .. }));
        db.resolve_gatekeeper_event(
            &second_binding,
            "Escalated persistent host outage",
            GatekeeperResolution::FleetEpisode {
                decision: FleetReviewDecision::Escalated,
            },
        )
        .unwrap();

        // 6. Subsequent reconciles do not requeue again.
        db.reconcile_fleet_episodes(&[cond], true, 1_000 + floor + 600).unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());

        // 7. A second-look `waited` decision also does not requeue a third time.
        let cond_b = merge_condition(2_000, 2);
        let floor_b = escalation_persistence_floor_secs(cond_b.kind).unwrap();
        let b1 = claim_episode(&db, &cond_b, 2_900);
        db.resolve_gatekeeper_event(
            &b1,
            "First wait",
            GatekeeperResolution::FleetEpisode {
                decision: FleetReviewDecision::Waited,
            },
        )
        .unwrap();
        db.reconcile_fleet_episodes(std::slice::from_ref(&cond_b), true, 2_000 + floor_b)
            .unwrap();
        db.claim_fleet_review(&b1.event_id, "tok_b2").unwrap().unwrap();
        let b2 = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: b1.event_id.clone(),
            spawn_token: "tok_b2".into(),
        };
        db.resolve_gatekeeper_event(
            &b2,
            "Second wait",
            GatekeeperResolution::FleetEpisode {
                decision: FleetReviewDecision::Waited,
            },
        )
        .unwrap();
        db.reconcile_fleet_episodes(&[cond_b], true, 2_000 + floor_b + 600)
            .unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());
    }

    #[test]
    fn accepted_escalation_verifies_active_cleared_unknown_and_supports_escalated_resolution() {
        let db = WorkDb::open_in_memory().unwrap();
        let cond = ci_condition(1_000, 3);
        let binding = claim_episode(&db, &cond, 2_800);
        let ep = binding.event_id.clone();

        // Unknown id before anything is recorded.
        assert!(
            db.verify_fleet_escalation("esc_unknown", std::slice::from_ref(&cond))
                .unwrap()
                .is_none()
        );

        let EscalationRequestOutcome::WouldHaveFired { escalation } = db
            .request_fleet_escalation(
                &binding,
                &ep,
                "3 PRs stalled for 45m",
                std::slice::from_ref(&cond),
                true,
                3_700,
            )
            .unwrap()
        else {
            panic!("expected would_have_fired");
        };
        assert_eq!(escalation.status, EscalationStatus::WouldHaveFired);
        assert_eq!(escalation.source, EscalationSource::Reviewer);
        assert!(escalation.still_active);
        assert_eq!(escalation.delivered_at_epoch_s, None);
        assert_eq!(escalation.episode_closed_at_epoch_s, None);

        // Refresh the stored episode condition before clearing in the live registry.
        let mut fresher_cond = cond.clone();
        fresher_cond.last_seen_epoch_s = 3_900;
        fresher_cond.evidence = "4 open PR(s) waiting on stalled required checks".into();
        db.reconcile_fleet_episodes(std::slice::from_ref(&fresher_cond), true, 3_900)
            .unwrap();

        // Verify while active (even with fleet_episode_review turned off).
        db.set_fleet_episode_review(false).unwrap();
        let active = db
            .verify_fleet_escalation(&escalation.id, std::slice::from_ref(&fresher_cond))
            .unwrap()
            .unwrap();
        assert!(active.still_active);
        assert_eq!(active.evidence, fresher_cond.evidence);
        assert_eq!(active.delivered_at_epoch_s, None);

        // Verify when cleared in live registry (before DB close): must fall back to the
        // episode's refreshed condition_json rather than the stale request-time snapshot.
        let live_cleared = db.verify_fleet_escalation(&escalation.id, &[]).unwrap().unwrap();
        assert!(!live_cleared.still_active);
        assert_eq!(live_cleared.episode_closed_at_epoch_s, None);
        assert_eq!(live_cleared.evidence, fresher_cond.evidence);

        // Re-enable review and resolve the gatekeeper turn with `Escalated`.
        db.set_fleet_episode_review(true).unwrap();
        db.reconcile_fleet_episodes(std::slice::from_ref(&fresher_cond), true, 4_000)
            .unwrap();
        db.claim_fleet_review(&ep, "tok_2").unwrap().unwrap();
        let binding2 = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: ep.clone(),
            spawn_token: "tok_2".into(),
        };
        db.resolve_gatekeeper_event(
            &binding2,
            "Escalated stalled CI episode",
            GatekeeperResolution::FleetEpisode {
                decision: FleetReviewDecision::Escalated,
            },
        )
        .unwrap();
        assert_eq!(
            db.get_fleet_episode(&ep).unwrap().unwrap().review_decision,
            Some(FleetReviewDecision::Escalated)
        );

        // Verify once the episode is closed in DB.
        db.reconcile_fleet_episodes(&[], true, 4_500).unwrap();
        let db_closed = db
            .verify_fleet_escalation(&escalation.id, &[fresher_cond.clone()])
            .unwrap()
            .unwrap();
        assert!(!db_closed.still_active);
        assert_eq!(db_closed.episode_closed_at_epoch_s, Some(4_500));
        assert_eq!(db_closed.evidence, fresher_cond.evidence);
    }
}
