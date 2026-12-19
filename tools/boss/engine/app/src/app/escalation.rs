//! Fleet-episode escalation request and read-only verification handlers.

use boss_protocol::{EscalationRequestOutcome, GatekeeperRefusal, WorkerTierDenial, WorkerTierDenialReason};
use boss_work_db::gatekeeper_guard::GatekeeperError;

use super::*;

pub(super) async fn handle_request_escalation(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::RequestEscalation { episode_id, note } = req else {
        unreachable!()
    };
    let peer = ctx.server_state.classify_peer(ctx.peer_pid);
    if ctx.peer_pid.is_none() || peer != PeerClass::BackgroundCoordinator {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::WorkerTierDenied {
                denial: WorkerTierDenial {
                    verb: "RequestEscalation".to_owned(),
                    reason: WorkerTierDenialReason::HumanOnly,
                    message: "Only the engine's background coordinator may request fleet escalations.".to_owned(),
                    use_instead: None,
                },
            },
        );
        return;
    }

    if !ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG)
    {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::EscalationRequestResult {
                outcome: EscalationRequestOutcome::Disabled {
                    message: boss_work_db::fleet_escalations::DISABLED_MESSAGE.to_owned(),
                },
            },
        );
        return;
    }

    let binding = ctx
        .server_state
        .background
        .bg_coordinator_event
        .lock()
        .expect("background event mutex poisoned")
        .clone();
    let Some(binding) = binding else {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::GatekeeperRejected {
                event_id: None,
                reason: GatekeeperRefusal::EventRequired,
                message: "No evaluating fleet-episode turn is bound.".to_owned(),
            },
        );
        return;
    };
    if !boss_work_db::fleet_episodes::is_fleet_event(&binding.event_id) {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::GatekeeperRejected {
                event_id: Some(binding.event_id),
                reason: GatekeeperRefusal::Scope,
                message: "Escalation requests are permitted only during a fleet-episode review turn.".to_owned(),
            },
        );
        return;
    }
    if binding.event_id != episode_id.trim() {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::GatekeeperRejected {
                event_id: Some(binding.event_id),
                reason: GatekeeperRefusal::Scope,
                message: "The escalation request names a different episode from the engine's active turn.".to_owned(),
            },
        );
        return;
    }

    let live_conditions = match conditions::build_fleet_registry_conditions(&ctx.server_state) {
        Ok(conditions) => conditions,
        Err(error) => {
            send_work_error(&ctx.sink, &ctx.request_id, &error);
            return;
        }
    };
    let ci_stall_enabled = ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::CI_STALL_DETECTION_FLAG);
    let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();

    match ctx.work_db.request_fleet_escalation(
        &binding,
        &episode_id,
        &note,
        &live_conditions,
        ci_stall_enabled,
        now_epoch_s,
    ) {
        Ok(outcome) => send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::EscalationRequestResult { outcome },
        ),
        Err(error) => {
            if let Some(err) = error.downcast_ref::<GatekeeperError>() {
                send_response(
                    &ctx.sink,
                    &ctx.request_id,
                    FrontendEvent::GatekeeperRejected {
                        event_id: Some(binding.event_id),
                        reason: err.reason,
                        message: err.message.clone(),
                    },
                );
            } else {
                send_work_error(&ctx.sink, &ctx.request_id, &error);
            }
        }
    }
}

pub(super) async fn handle_verify_escalation(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::VerifyEscalation { id } = req else {
        unreachable!()
    };
    let peer = ctx.server_state.classify_peer(ctx.peer_pid);
    if peer.is_agent() {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::WorkerTierDenied {
                denial: WorkerTierDenial {
                    verb: "VerifyEscalation".to_owned(),
                    reason: WorkerTierDenialReason::RuntimeIsolation,
                    message: "Workers may not verify fleet escalations.".to_owned(),
                    use_instead: None,
                },
            },
        );
        return;
    }

    let live_conditions = match conditions::build_fleet_registry_conditions(&ctx.server_state) {
        Ok(conditions) => conditions,
        Err(error) => {
            send_work_error(&ctx.sink, &ctx.request_id, &error);
            return;
        }
    };

    match ctx.work_db.verify_fleet_escalation(&id, &live_conditions) {
        Ok(record) => send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::EscalationVerification {
                id: id.trim().to_owned(),
                record: record.map(Box::new),
            },
        ),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, &error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_merge_poller::{DetectionStall, PassTimings};
    use boss_protocol::EscalationRefusalReason;
    use serde_json::json;

    fn set_live_merge_stall(state: &ServerState, since_epoch_s: i64, consecutive_abandoned: u32) {
        state.merge_detection_stall.send_replace(Some(DetectionStall {
            consecutive_abandoned,
            first_abandoned_epoch_s: since_epoch_s,
            latest_abandoned_epoch_s: boss_engine_utils::epoch_time::now_epoch_secs(),
            budget: std::time::Duration::from_secs(180),
            timings: PassTimings {
                interrupted: false,
                total: std::time::Duration::from_secs(180),
                phases: Vec::new(),
                in_flight: None,
                probe_work: Default::default(),
                ci_stall: Default::default(),
            },
        }));
    }

    #[tokio::test]
    async fn request_escalation_is_gated_by_flag_and_checks_live_registry_state() {
        let (state, _dir) = super::super::tests::test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        set_live_merge_stall(&state, now - 40 * 60, 3);
        conditions::record_fleet_episodes(&state).unwrap();
        let episode_id = state.work_db.list_fleet_episodes(true).unwrap()[0].id.clone();

        // Background coordinator identity.
        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));

        // 1. Flag off -> typed disabled response before writing any escalation or refusal record.
        assert!(
            !state
                .feature_flags
                .is_enabled(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG)
        );
        let disabled = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "Merge detection stalled for 40 minutes"
            })],
        )
        .await;
        assert_eq!(
            disabled[0]["payload"]["type"], "escalation_request_result",
            "{disabled:?}"
        );
        assert_eq!(disabled[0]["payload"]["outcome"]["outcome"], "disabled");
        {
            let conn = state.work_db.connect().unwrap();
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM fleet_escalations", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM fleet_escalation_refusals", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }

        // 2. Enable flag -> sync DB, claim and bind the evaluating fleet episode, then pass live checks.
        state
            .feature_flags
            .set(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG, true)
            .unwrap();
        state.work_db.set_fleet_episode_review(true).unwrap();
        conditions::record_fleet_episodes(&state).unwrap();
        state
            .work_db
            .claim_fleet_review(&episode_id, "tok_app")
            .unwrap()
            .unwrap();
        state.bind_gatekeeper_event(Some(boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: episode_id.clone(),
            spawn_token: "tok_app".into(),
        }));
        let accepted = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "Merge detection stalled for 40 minutes"
            })],
        )
        .await;
        assert_eq!(
            accepted[0]["payload"]["type"], "escalation_request_result",
            "{accepted:?}"
        );
        assert_eq!(accepted[0]["payload"]["outcome"]["outcome"], "would_have_fired");
        let esc_id = accepted[0]["payload"]["outcome"]["escalation"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            accepted[0]["payload"]["outcome"]["escalation"]["still_active"],
            json!(true)
        );
        assert!(
            accepted[0]["payload"]["outcome"]["escalation"]
                .get("delivered_at_epoch_s")
                .is_none()
        );

        // 3. Immediate second request on the same episode is refused with episode_already_escalated.
        let dup = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "Duplicate request"
            })],
        )
        .await;
        assert_eq!(dup[0]["payload"]["outcome"]["outcome"], "refused");
        assert_eq!(
            dup[0]["payload"]["outcome"]["reason"],
            EscalationRefusalReason::EpisodeAlreadyEscalated.as_str()
        );

        // 4. Verify works as interactive coordinator even after fleet_episode_review is turned OFF.
        state.set_bg_coordinator_pid(None);
        state.set_boss_pid(std::process::id() as libc::pid_t);
        state
            .feature_flags
            .set(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG, false)
            .unwrap();

        let unknown = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({"type": "verify_escalation", "id": "esc_nonexistent"})],
        )
        .await;
        assert_eq!(unknown[0]["payload"]["type"], "escalation_verification");
        assert!(unknown[0]["payload"].get("record").is_none());

        let active = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({"type": "verify_escalation", "id": esc_id})],
        )
        .await;
        assert_eq!(active[0]["payload"]["type"], "escalation_verification");
        assert_eq!(active[0]["payload"]["record"]["still_active"], json!(true));
        assert_eq!(
            active[0]["payload"]["record"]["condition"]["kind"],
            "merge_detection_stalled"
        );
        assert!(active[0]["payload"]["record"].get("delivered_at_epoch_s").is_none());

        // 5. Clearing the live condition immediately reports still_active = false on verify.
        state.merge_detection_stall.send_replace(None);
        let cleared = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({"type": "verify_escalation", "id": esc_id})],
        )
        .await;
        assert_eq!(cleared[0]["payload"]["type"], "escalation_verification");
        assert_eq!(cleared[0]["payload"]["record"]["still_active"], json!(false));

        // 6. Interactive coordinator cannot call request_escalation directly.
        let denied = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "Should be denied for interactive session"
            })],
        )
        .await;
        assert_eq!(denied[0]["payload"]["type"], "worker_tier_denied");
    }

    #[tokio::test]
    async fn request_escalation_requires_matching_evaluating_fleet_turn() {
        let (state, _dir) = super::super::tests::test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        set_live_merge_stall(&state, now - 40 * 60, 3);
        state
            .feature_flags
            .set(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG, true)
            .unwrap();
        state.work_db.set_fleet_episode_review(true).unwrap();
        conditions::record_fleet_episodes(&state).unwrap();
        let episode_id = state.work_db.list_fleet_episodes(true).unwrap()[0].id.clone();

        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));

        // 1. No turn bound -> GatekeeperRejected (EventRequired), nothing written.
        let no_turn = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "No turn bound"
            })],
        )
        .await;
        assert_eq!(no_turn[0]["payload"]["type"], "gatekeeper_rejected", "{no_turn:?}");
        assert_eq!(no_turn[0]["payload"]["reason"], "event_required");

        // 2. Non-fleet gatekeeper event bound (e.g. worker question) -> GatekeeperRejected (Scope).
        state.bind_gatekeeper_event(Some(boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: "gk_worker_question".into(),
            spawn_token: "tok_bg".into(),
        }));
        let non_fleet = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "Injected during worker turn"
            })],
        )
        .await;
        assert_eq!(non_fleet[0]["payload"]["type"], "gatekeeper_rejected", "{non_fleet:?}");
        assert_eq!(non_fleet[0]["payload"]["reason"], "scope");

        // 3. Different fleet episode bound -> GatekeeperRejected (Scope).
        state.bind_gatekeeper_event(Some(boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: "fleet_other".into(),
            spawn_token: "tok_bg".into(),
        }));
        let diff_ep = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "Wrong episode"
            })],
        )
        .await;
        assert_eq!(diff_ep[0]["payload"]["type"], "gatekeeper_rejected", "{diff_ep:?}");
        assert_eq!(diff_ep[0]["payload"]["reason"], "scope");

        // 4. Matching episode id, but episode is still queued / wrong spawn token -> GatekeeperRejected.
        state.bind_gatekeeper_event(Some(boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: episode_id.clone(),
            spawn_token: "tok_wrong".into(),
        }));
        let not_evaluating = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "Not evaluating"
            })],
        )
        .await;
        assert_eq!(
            not_evaluating[0]["payload"]["type"], "gatekeeper_rejected",
            "{not_evaluating:?}"
        );
        assert_eq!(not_evaluating[0]["payload"]["reason"], "event_required");

        // 5. DB flag flipped off concurrently after fast-path check -> returns Disabled, zero rows written.
        state
            .work_db
            .claim_fleet_review(&episode_id, "tok_live")
            .unwrap()
            .unwrap();
        state.bind_gatekeeper_event(Some(boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: episode_id.clone(),
            spawn_token: "tok_live".into(),
        }));
        state.work_db.set_fleet_episode_review(false).unwrap();
        let db_disabled = super::super::tests::background_confinement::child_requests(
            state.clone(),
            &[json!({
                "type": "request_escalation",
                "episode_id": episode_id,
                "note": "Race with flag off"
            })],
        )
        .await;
        assert_eq!(
            db_disabled[0]["payload"]["type"], "escalation_request_result",
            "{db_disabled:?}"
        );
        assert_eq!(db_disabled[0]["payload"]["outcome"]["outcome"], "disabled");

        // Verify zero rows written and review_decision untouched across all rejected/disabled attempts.
        let conn = state.work_db.connect().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM fleet_escalations", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM fleet_escalation_refusals", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(conn);
        assert_eq!(
            state
                .work_db
                .get_fleet_episode(&episode_id)
                .unwrap()
                .unwrap()
                .review_decision,
            None
        );
    }
}
