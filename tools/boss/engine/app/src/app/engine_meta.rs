//! `FrontendRequest` handlers — engine version/health, feature flags, settings, misc.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. Pure structural move — no
//! behavioural change. See [`super::Dispatch`] for the per-request
//! context every handler receives.

#[path = "flag_cleanup.rs"]
pub(super) mod flag_cleanup;

use super::*;

use boss_protocol::{DriverTrafficSplit, PauseReason, ReviewDrivers};
use boss_work_db::eligible_review_drivers;

pub(super) async fn handle_workspace_pool_summary(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::WorkspacePoolSummary = req else {
        unreachable!()
    };
    {
        // Read-only view of `cube workspace list` plus engine
        // annotations. The coordinator contract documents this
        // as a bossctl verb, and any user who can run `cube
        // workspace list` directly already has the same view
        // — so an extra subtree gate buys no security and just
        // breaks legitimate calls (the live coordinator
        // session repro: bossctl invoked from a shell that's
        // neither an app nor a Boss descendant fell through
        // AppOrBoss). User tier is the right level.
        if !server_state.authorize_rpc(RpcTier::User, peer_pid) {
            tracing::warn!(
                peer_pid = ?peer_pid,
                "workspace_pool_summary rejected: caller failed user tier",
            );
            send_response(
                &sink,
                &request_id,
                FrontendEvent::Error {
                    message: "workspace_pool_summary failed user-tier check".to_owned(),
                },
            );
            return;
        }
        match server_state.cube_client.list_workspaces().await {
            Ok(rows) => {
                // Annotate each entry with the engine's view: which
                // execution row (if any) currently records this
                // workspace's lease. Drift (cube reports a lease the
                // engine has no execution for) shows as `None`.
                let lease_to_execution = match server_state.work_db.lease_to_execution_map() {
                    Ok(map) => map,
                    Err(err) => {
                        tracing::warn!(
                            ?err,
                            "workspace_pool_summary: lease lookup failed; emitting cube view only",
                        );
                        std::collections::HashMap::new()
                    }
                };
                let workspaces = rows
                    .into_iter()
                    .map(|w| {
                        let execution_id = w
                            .lease_id
                            .as_ref()
                            .and_then(|lease_id| lease_to_execution.get(lease_id).cloned());
                        boss_protocol::WorkspacePoolEntry {
                            workspace_id: w.workspace_id,
                            workspace_path: w.workspace_path.display().to_string(),
                            state: w.state,
                            lease_id: w.lease_id,
                            holder: w.holder,
                            task: w.task,
                            leased_at_epoch_s: w.leased_at_epoch_s,
                            lease_expires_at_epoch_s: w.lease_expires_at_epoch_s,
                            execution_id,
                        }
                    })
                    .collect();
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::WorkspacePoolSummaryResult { workspaces },
                );
            }
            Err(err) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::WorkError {
                        message: format!("cube workspace list failed: {err}"),
                    },
                );
            }
        }
    }
}

pub(super) async fn handle_worker_pool_summary(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::WorkerPoolSummary = req else {
        unreachable!()
    };
    {
        // Read-only diagnostic surface — same rationale as
        // `workspace_pool_summary`: no extra subtree gate buys any
        // security here, and User tier avoids breaking legitimate
        // callers that aren't app/Boss descendants.
        if !server_state.authorize_rpc(RpcTier::User, peer_pid) {
            tracing::warn!(
                peer_pid = ?peer_pid,
                "worker_pool_summary rejected: caller failed user tier",
            );
            send_response(
                &sink,
                &request_id,
                FrontendEvent::Error {
                    message: "worker_pool_summary failed user-tier check".to_owned(),
                },
            );
            return;
        }

        let coordinator = &server_state.execution_coordinator;
        // Live-backed execution ids, same cross-check `pool_claim_sweep`
        // uses: a claim with no matching live-state entry has outlived
        // its execution and is either mid-reconciliation or a leak.
        let live_run_ids: std::collections::HashSet<String> = server_state
            .live_worker_states
            .snapshot()
            .into_iter()
            .map(|state| state.run_id)
            .collect();

        let mut pools = Vec::with_capacity(4);
        for (pool, name) in [
            (coordinator.worker_pool(), "main"),
            (coordinator.automation_worker_pool(), "automation"),
            (coordinator.review_worker_pool(), "review"),
            (coordinator.progression_worker_pool(), "progression"),
        ] {
            let capacity = pool.capacity().await;
            let mut claims = Vec::new();
            for claim in pool.claims().await {
                // `spilled_from_pool` keeps automation identifiable once it
                // spills into an interactive spill-page slot: the claim then sits in the
                // main pool under an ordinary `worker-N` id, so without an
                // explicit attribution this listing would report it as
                // mainline work. Compare the execution's attributed pool
                // against the pool actually holding the slot; a mismatch is
                // by definition a spill.
                let (execution_status, work_item_id, spilled_from_pool) =
                    match server_state.work_db.get_execution(&claim.execution_id) {
                        Ok(execution) => {
                            let attributed = coordinator.attributed_pool_label(&execution);
                            let spilled = (attributed != name).then(|| attributed.to_owned());
                            (
                                Some(execution.status.to_string()),
                                Some(execution.work_item_id),
                                spilled,
                            )
                        }
                        Err(err) => {
                            tracing::warn!(
                                worker_id = %claim.worker_id,
                                execution_id = %claim.execution_id,
                                ?err,
                                "worker_pool_summary: failed to look up claimed execution",
                            );
                            (None, None, None)
                        }
                    };
                claims.push(boss_protocol::WorkerPoolClaimEntry {
                    worker_id: claim.worker_id.clone(),
                    execution_id: claim.execution_id.clone(),
                    execution_status,
                    work_item_id,
                    live: live_run_ids.contains(&claim.execution_id),
                    spilled_from_pool,
                });
            }
            let idle = capacity.saturating_sub(claims.len());
            let effective_cap = (name == "main").then(|| coordinator.max_concurrent_interactive_workers());
            pools.push(
                boss_protocol::WorkerPoolEntry::builder()
                    .name(name)
                    .capacity(capacity)
                    .idle(idle)
                    .claims(claims)
                    .maybe_effective_cap(effective_cap)
                    .build(),
            );
        }

        send_response(&sink, &request_id, FrontendEvent::WorkerPoolSummaryResult { pools });
    }
}

pub(super) async fn handle_get_engine_version(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch { sink, request_id, .. } = ctx;
    let FrontendRequest::GetEngineVersion = req else {
        unreachable!()
    };
    {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::EngineVersionResult {
                version: boss_engine_runtime::build_info::version().to_owned(),
                git_sha: boss_engine_runtime::build_info::git_sha().to_owned(),
                build_time: boss_engine_runtime::build_info::build_time().to_owned(),
                binary_fingerprint: boss_engine_runtime::build_info::binary_fingerprint().to_owned(),
            },
        );
    }
}

impl ServerState {
    pub(super) fn store_post_bind_startup(&self, ledger: boss_protocol::StartupTimingLedger) {
        if let Ok(mut slot) = self.post_bind_startup.write() {
            *slot = Some(ledger);
        }
    }

    pub(super) fn post_bind_startup_ledger(&self) -> Option<boss_protocol::StartupTimingLedger> {
        self.post_bind_startup.read().ok().and_then(|guard| guard.clone())
    }

    pub(super) fn is_github_traffic_paused(&self) -> bool {
        !self
            .feature_flags
            .is_enabled(boss_feature_flags::GITHUB_API_TRAFFIC_FLAG)
    }

    pub(super) fn github_traffic_paused_since_epoch_s(&self) -> Option<i64> {
        let since = self
            .github_traffic_paused_since_epoch_s
            .load(std::sync::atomic::Ordering::Acquire);
        (since > 0).then_some(since)
    }

    pub(super) fn note_github_traffic_enabled(&self, enabled: bool) {
        // `app_test` shares one process across hundreds of cases. The
        // scheduler reads the process-wide GitHub gate, so a pause here
        // holds sibling review-dispatch tests at Ready. Production still
        // updates the atomic; health, conditions, and merge pause via the
        // per-server flag store.
        if !cfg!(test) {
            boss_github::set_github_traffic_enabled(enabled);
        }
        if enabled {
            let prev = self
                .github_traffic_paused_since_epoch_s
                .swap(0, std::sync::atomic::Ordering::AcqRel);
            if prev > 0 {
                self.pr_reconciler_kick.notify_one();
            }
        } else {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            let _ = self.github_traffic_paused_since_epoch_s.compare_exchange(
                0,
                now,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            );
        }
    }
}

pub(super) async fn handle_get_engine_health(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetEngineHealth = req else {
        unreachable!()
    };
    {
        let post_start = match server_state.read_post_start_streaks().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(?error, "failed to read post-start streaks for health request");
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::Error {
                        message: "Could not read engine health".into(),
                    },
                );
                return;
            }
        };
        let report = build_engine_health_report_with_post_start(&server_state, &post_start);
        send_response(&sink, &request_id, FrontendEvent::EngineHealthResult { report });
    }
}

pub(super) async fn handle_get_engine_pool_config(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetEnginePoolConfig = req else {
        unreachable!()
    };
    send_response(
        &sink,
        &request_id,
        super::sessions::engine_pool_config_event(&server_state),
    );
}

pub(super) async fn handle_list_feature_flags(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListFeatureFlags = req else {
        unreachable!()
    };
    {
        let flags = feature_flags_snapshot_to_wire(&server_state);
        let experiments = experiment_listings_to_wire(&server_state);
        send_response(
            &sink,
            &request_id,
            FrontendEvent::FeatureFlagsList { flags, experiments },
        );
    }
}

/// Surface a flag change is attributed to when the request names none: the
/// macOS Feature Flags pane, which predates the `source` field.
const DEFAULT_FLAG_CHANGE_SOURCE: &str = "macos-app";

pub(super) async fn handle_set_experiment_state(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::SetExperimentState { name, state } = req else {
        unreachable!()
    };
    match ctx.server_state.feature_flags.set_experiment_state(&name, &state) {
        Ok(()) => {
            tracing::info!(experiment = %name, state = %state, source = "macos-app", "feature-flags: experiment state set");
            send_response(
                &ctx.sink,
                &ctx.request_id,
                FrontendEvent::FeatureFlagsList {
                    flags: feature_flags_snapshot_to_wire(&ctx.server_state),
                    experiments: experiment_listings_to_wire(&ctx.server_state),
                },
            );
            push_feature_flag_replicas(&ctx.server_state);
        }
        Err(err) => send_work_error(&ctx.sink, &ctx.request_id, &err),
    }
}

async fn refresh_local_bedrock_capability(
    server_state: &Arc<ServerState>,
    enabled: bool,
    sink: &Arc<SessionSink>,
    request_id: &str,
) -> bool {
    let db = server_state.work_db.clone();
    match tokio::task::spawn_blocking(move || {
        boss_engine_runtime::host_registry::refresh_local_bedrock_capability(&db, enabled)
    })
    .await
    {
        Ok(Ok(_)) => true,
        Ok(Err(err)) => {
            send_work_error(sink, request_id, &err);
            false
        }
        Err(err) => {
            send_work_error(sink, request_id, anyhow::anyhow!(err));
            false
        }
    }
}

pub(super) async fn handle_set_feature_flag(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::SetFeatureFlag { name, enabled, source } = req else {
        unreachable!()
    };
    let source = source.unwrap_or_else(|| DEFAULT_FLAG_CHANGE_SOURCE.to_owned());
    let before = server_state.feature_flags.get(&name);
    match server_state.feature_flags.set(&name, enabled) {
        Ok(()) => {
            if name == boss_feature_flags::OPENCODE_DURABLE_PROGRESS_ROOT_FLAG {
                boss_engine_driver::opencode::set_durable_progress_root_enabled(enabled);
            }
            if name == boss_feature_flags::CODEX_BATCHED_COMMAND_RESULTS_FLAG {
                boss_engine_driver::codex::set_batched_command_results_enabled(enabled);
            }
            if name == boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG {
                if let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string()) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                boss_engine_driver::set_bedrock_opencode_acp_enabled(enabled);
                if let Err(err) = server_state
                    .work_db
                    .record_driver_cli_admission(boss_protocol::DRIVER_SLUG_BEDROCK, None)
                {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                if !refresh_local_bedrock_capability(&server_state, enabled, &sink, &request_id).await {
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::REVIEW_GUIDE_DOC_ONLY_FILES_FLAG
                && let Err(err) = server_state.work_db.set_review_guide_doc_only_files(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::DOC_LINK_DOC_ONLY_PRS_FLAG
                && let Err(err) = server_state.work_db.set_doc_link_doc_only_prs(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == "review_skip_settlement"
                && let Err(err) = server_state.work_db.set_review_skip_settlement(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::DRIVER_CLI_ADMISSION_FLAG
                && let Err(err) = server_state.work_db.set_driver_cli_admission_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::REVIEW_DRIVER_RECOVERY_FLAG
                && let Err(err) = server_state.work_db.set_review_driver_recovery(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::LIGHT_REVIEW_AGY_FALLBACK_FLAG
                && let Err(err) = server_state.work_db.set_light_review_agy_fallback(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::AGY_CREDIT_AWARE_FLAG
                && let Err(err) = server_state.work_db.set_agy_credit_aware(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::AGY_HELIUM_DEFAULT_FLAG {
                boss_engine_driver::set_agy_helium_default_enabled(enabled);
            }
            if name == boss_feature_flags::RESTRICTED_POSTURE_DRIVER_GATE_FLAG {
                boss_engine_driver::set_restricted_posture_gate_enabled(enabled);
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG {
                server_state.capture.set_admissions_enabled(enabled);
            }
            if name == boss_feature_flags::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG
                && let Err(err) = server_state.work_db.set_deferred_scope_classified_routing(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::REVIEW_QUOTA_HOLD_FLAG
                && let Err(err) = server_state.work_db.set_review_quota_hold(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_MUTATION_RATE_LIMIT_GUARD_FLAG {
                boss_engine_merge_poller::set_merge_mutation_rate_limit_guard_enabled(enabled);
            }
            if name == boss_feature_flags::MERGE_TRANSIENT_RETRY_FLAG {
                boss_engine_runtime::merge_when_ready::set_merge_transient_retry_enabled(enabled);
            }
            if name == boss_feature_flags::MERGE_POLLER_SWEEP_FLAG {
                boss_engine_merge_poller::set_sweep_enabled(enabled);
            }
            if name == boss_feature_flags::REVIEW_QUOTA_HOLD_FLAG {
                server_state.execution_coordinator.kick();
            }
            if name == boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG
                && let Err(err) = server_state.work_db.set_fleet_episode_review(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::CI_STALL_DETECTION_FLAG
                && !enabled
                && let Err(err) = server_state.work_db.close_ci_fleet_episodes()
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::GITHUB_API_TRAFFIC_FLAG {
                server_state.note_github_traffic_enabled(enabled);
            }
            if name == boss_feature_flags::BG_COORDINATOR_RESUME_ANSWERS_FLAG
                && let Err(err) = server_state.work_db.set_bg_coordinator_resume_answers(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::OWNER_QUESTION_PLACEMENT_FLAG
                && let Err(err) = server_state.work_db.set_owner_question_placement(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::FORWARDED_QUESTION_REWRITES_FLAG
                && let Err(err) = server_state.work_db.set_forwarded_question_rewrites(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::FORWARDED_CARD_DECISION_FLAG
                && let Err(err) = server_state.work_db.set_forwarded_card_decision(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if (name == boss_feature_flags::HUMAN_ANSWER_GUARDS_FLAG
                || name == boss_feature_flags::HUMAN_GATE_QUESTION_GUARD_FLAG)
                && let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string())
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::REVIEW_WAITING_ON_PERSON_IN_READY_FLAG
                && let Err(err) = server_state.work_db.set_review_waiting_on_person_in_ready(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::HUMAN_PREREQUISITE_ANSWERS_FLAG
                && let Err(err) = server_state.work_db.set_human_prerequisite_answers(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::GATEKEEPER_CLOSED_ITEM_CARD_GUARD_FLAG
                && let Err(err) = server_state.work_db.set_gatekeeper_closed_item_card_guard(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::GATEKEEPER_CARD_EFFECT_GUARD_FLAG
                && let Err(err) = server_state.work_db.set_gatekeeper_card_effect_guard(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG
                && let Err(err) = server_state.work_db.set_bg_coordinator_infra_ci_rerun(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG
                && let Err(err) = server_state.work_db.set_owner_approved_ci_rerun(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG
                && let Err(err) = server_state.work_db.set_gatekeeper_over_limit_split_guard(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::CHURN_GUARD_IGNORES_ACCEPTED_SPLITS_FLAG
                && let Err(err) = server_state.work_db.set_churn_guard_ignores_accepted_splits(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_INTENT_BOARD_FLAG
                && let Err(err) = server_state.work_db.set_merge_intent_board(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_RUNNING_REPAIR_CARDS_FLAG
                && let Err(err) = server_state.work_db.set_merge_running_repair_cards(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG
                && let Err(err) = server_state.work_db.set_reconcile_parent_on_active_revision(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::POST_START_STREAK_INTENTIONAL_OUTCOMES_FLAG {
                if let Err(err) = server_state.work_db.set_post_start_streak_intentional_outcomes(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.broadcast_engine_health().await;
            }
            if name == boss_feature_flags::COST_REVIEW_ATTRIBUTION_FLAG
                && let Err(err) = server_state.work_db.set_cost_review_attribution_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::WORK_ITEM_PROVENANCE_FLAG
                && let Err(err) = server_state.work_db.set_work_item_provenance_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_REVIEW_STANDING_REQUEST_READMISSION_FLAG
                && let Err(err) = server_state
                    .work_db
                    .set_merge_review_standing_request_readmission(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_REQUEST_CURRENT_HEAD_REVIEW_FLAG
                && let Err(err) = server_state.work_db.set_merge_request_current_head_review(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_REQUEST_END_WITHDRAWS_SUBMISSION_FLAG
                && let Err(err) = server_state.work_db.set_merge_request_end_withdraws_submission(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_INTENT_END_RECONCILIATION_FLAG
                && let Err(err) = server_state.work_db.set_merge_intent_end_reconciliation(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_INTENT_DURABLE_REPAIR_EVIDENCE_FLAG
                && let Err(err) = server_state.work_db.set_merge_intent_durable_repair_evidence(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG
                && let Err(err) = server_state.work_db.set_merge_intent_review_fix_settlement(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::DECLARED_INCOMPLETE_DECISIONS_FLAG
                && let Err(err) = server_state
                    .work_db
                    .set_metadata(&name, if enabled { "true" } else { "false" })
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_CONFLICT_ENGINE_OWNED_FLAG
                && let Err(err) = server_state.work_db.set_merge_conflict_engine_owned(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BG_COORDINATOR_EVIDENCE_PARKING_POLICY_FLAG
                && let Err(err) = server_state
                    .work_db
                    .set_metadata(name.as_str(), if enabled { "true" } else { "false" })
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BG_COORDINATOR_WORKSPACE_RETRY_FLAG
                && let Err(err) = server_state.work_db.set_bg_coordinator_workspace_retry(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_review_delivery(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_KEEP_APPROVED_ENTRIES_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_keep_approved_entries(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_VALUE_REVIEW_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_value_review(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_SCOPE_REVIEW_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_scope_review(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_MERGE_APPROVAL_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_merge_approval(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            // Warn when a flag is enabled but its backing capability is
            // absent from this build.
            if enabled
                && let Some(spec) = server_state.feature_flags.flag_specs().iter().find(|s| s.name == name)
                && let Some(cap_id) = spec.capability_id
                && !server_state.capability_registry.is_present(cap_id)
            {
                tracing::warn!(
                    flag = %name,
                    capability = %cap_id,
                    "feature-flags: flag enabled but its backing capability \
                     is absent from this build — the flag will have no effect",
                );
            }
            let caller_class = server_state.flag_change_caller_class(peer_pid, &source);
            boss_engine_runtime::audit::record_event(
                "feature_flag_changed",
                &serde_json::json!({
                    "action": "set",
                    "caller_class": caller_class,
                    "source": source,
                    "key": name,
                    "old_value": before,
                    "new_value": enabled,
                }),
            );
            tracing::info!(
                flag = %name,
                enabled,
                previous = ?before,
                caller_class,
                source = %source,
                "feature-flags: flag set",
            );
            // When the chat backend failed without an attached chat session
            // whose spawn token still matches the metadata record (cold-start
            // failure, failed terminal -> chat reset, or a supervisor retry
            // that rotated the intent token), `RecreateCoordinator` cannot
            // confirm the stale token. Disabling `coordinator_native_chat`
            // triggers attach recovery immediately so "Switch to terminal
            // coordinator" starts the terminal backend.
            let recover_terminal = name == boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG
                && !enabled
                && should_recover_terminal_after_disabling_chat(&server_state);
            let broadcast_coordinator_config = name == boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG;
            if name == boss_feature_flags::CROSS_PRODUCT_DEPENDENCIES_FLAG
                && let Err(err) = server_state.work_db.set_cross_product_dependencies_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BG_CROSS_PRODUCT_CREATION_FLAG
                && let Err(err) = server_state.work_db.set_bg_cross_product_creation_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if (name == boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG
                || name == boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG
                || name == boss_feature_flags::DESIGN_PLAN_ANSWER_RESTART_FLAG
                || name == boss_feature_flags::BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG
                || name == boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG
                || name == boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG
                || name == boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG
                || name == boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG
                || name == boss_feature_flags::FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG
                || name == boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG)
                && let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string())
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG
                || name == boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG
                || name == boss_feature_flags::UNPIN_AUTOMATION_TRIAGE_FLAG
                || name == boss_feature_flags::REVIEW_CURRENT_PAIR_FALLBACK_FLAG
                || name == boss_feature_flags::ZERO_SHARE_CAPABILITY_FALLBACK_FLAG
                || name == boss_feature_flags::TRAFFIC_SPLIT_HOST_CAPABILITY_FLAG
                || name == boss_feature_flags::LOCAL_ONLY_DRIVER_HOST_PLACEMENT_FLAG
                || name == boss_feature_flags::RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG
                || name == boss_feature_flags::REVIEW_BATCH_HEAD_FRESHNESS_FLAG
            {
                if let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string()) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_work_db::DRIVER_CREDENTIAL_AVAILABILITY_FLAG {
                if let Err(err) = server_state.work_db.set_driver_credential_availability(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::USAGE_CREDIT_REFUSAL_RECOVERY_FLAG {
                if let Err(err) = server_state.work_db.set_usage_credit_refusal_recovery(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::CLAUDE_CREDIT_AWARE_FLAG {
                if let Err(err) = server_state.work_db.set_claude_credit_aware(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::CODEX_CREDIT_AWARE_FLAG {
                if let Err(err) = server_state.work_db.set_codex_credit_aware(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::DRIVER_SHORT_WINDOW_PACING_FLAG {
                if let Err(err) = server_state.work_db.set_driver_short_window_pacing(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::BEDROCK_CONCURRENCY_CAP_FLAG {
                if let Err(err) = server_state.work_db.set_bedrock_concurrency_cap(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG
                && let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string())
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG {
                if let Err(err) = server_state.work_db.set_metadata(
                    boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG,
                    &enabled.to_string(),
                ) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG {
                if let Err(err) = server_state.work_db.set_bedrock_adaptive_concurrency(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::AGY_CREDIT_AWARE_FLAG {
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            push_app_consumed_flag(&server_state, &name).await;
            if name == boss_feature_flags::COORDINATOR_THREADS_FLAG {
                super::coordinator_threads::publish(&server_state, Vec::new(), Vec::new()).await;
            }
            if name == boss_feature_flags::COORDINATOR_THREAD_HIDE_UNTIL_NAMED_FLAG {
                super::coordinator_threads::publish_seed_threads(&server_state).await;
            }
            if name == boss_feature_flags::GITHUB_API_TRAFFIC_FLAG {
                server_state.broadcast_engine_health().await;
            }
            send_response(&sink, &request_id, FrontendEvent::FeatureFlagSet { name, enabled });
            push_feature_flag_replicas(&server_state);
            if broadcast_coordinator_config {
                server_state.broadcast_engine_pool_config().await;
            }
            if recover_terminal && server_state.app_session.lock().await.is_some() {
                let state = server_state.clone();
                boss_task_scope::spawn(async move {
                    sessions::attach_coordinator_to_registered_app(state).await;
                });
            }
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

/// Clear a flag's explicit override through the same store as
/// [`handle_set_feature_flag`], then report the value now in force.
pub(super) async fn handle_unset_feature_flag(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::UnsetFeatureFlag { name, source } = req else {
        unreachable!()
    };
    let source = source.unwrap_or_else(|| DEFAULT_FLAG_CHANGE_SOURCE.to_owned());
    let before = server_state.feature_flags.get(&name);
    match server_state.feature_flags.unset(&name) {
        Ok(was_overridden) => {
            let enabled = server_state.feature_flags.get(&name).unwrap_or(false);
            if name == boss_feature_flags::OPENCODE_DURABLE_PROGRESS_ROOT_FLAG {
                boss_engine_driver::opencode::set_durable_progress_root_enabled(enabled);
            }
            if name == boss_feature_flags::CODEX_BATCHED_COMMAND_RESULTS_FLAG {
                boss_engine_driver::codex::set_batched_command_results_enabled(enabled);
            }
            if name == boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG {
                if let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string()) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                boss_engine_driver::set_bedrock_opencode_acp_enabled(enabled);
                if let Err(err) = server_state
                    .work_db
                    .record_driver_cli_admission(boss_protocol::DRIVER_SLUG_BEDROCK, None)
                {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                if !refresh_local_bedrock_capability(&server_state, enabled, &sink, &request_id).await {
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            let caller_class = server_state.flag_change_caller_class(peer_pid, &source);
            boss_engine_runtime::audit::record_event(
                "feature_flag_changed",
                &serde_json::json!({
                    "action": "unset",
                    "caller_class": caller_class,
                    "source": source,
                    "key": name,
                    "old_value": before,
                    "new_value": enabled,
                    "was_overridden": was_overridden,
                }),
            );
            if name == boss_feature_flags::REVIEW_GUIDE_DOC_ONLY_FILES_FLAG
                && let Err(err) = server_state.work_db.set_review_guide_doc_only_files(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::DOC_LINK_DOC_ONLY_PRS_FLAG
                && let Err(err) = server_state.work_db.set_doc_link_doc_only_prs(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == "review_skip_settlement"
                && let Err(err) = server_state.work_db.set_review_skip_settlement(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::DRIVER_CLI_ADMISSION_FLAG
                && let Err(err) = server_state.work_db.set_driver_cli_admission_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::REVIEW_DRIVER_RECOVERY_FLAG
                && let Err(err) = server_state.work_db.set_review_driver_recovery(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::LIGHT_REVIEW_AGY_FALLBACK_FLAG
                && let Err(err) = server_state.work_db.set_light_review_agy_fallback(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::AGY_CREDIT_AWARE_FLAG
                && let Err(err) = server_state.work_db.set_agy_credit_aware(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::AGY_HELIUM_DEFAULT_FLAG {
                boss_engine_driver::set_agy_helium_default_enabled(enabled);
            }
            if name == boss_feature_flags::RESTRICTED_POSTURE_DRIVER_GATE_FLAG {
                boss_engine_driver::set_restricted_posture_gate_enabled(enabled);
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG {
                server_state.capture.set_admissions_enabled(enabled);
            }
            if name == boss_feature_flags::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG
                && let Err(err) = server_state.work_db.set_deferred_scope_classified_routing(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::REVIEW_QUOTA_HOLD_FLAG
                && let Err(err) = server_state.work_db.set_review_quota_hold(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_MUTATION_RATE_LIMIT_GUARD_FLAG {
                boss_engine_merge_poller::set_merge_mutation_rate_limit_guard_enabled(enabled);
            }
            if name == boss_feature_flags::MERGE_TRANSIENT_RETRY_FLAG {
                boss_engine_runtime::merge_when_ready::set_merge_transient_retry_enabled(enabled);
            }
            if name == boss_feature_flags::MERGE_POLLER_SWEEP_FLAG {
                boss_engine_merge_poller::set_sweep_enabled(enabled);
            }
            if name == boss_feature_flags::REVIEW_QUOTA_HOLD_FLAG {
                server_state.execution_coordinator.kick();
            }
            if name == boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG
                && let Err(err) = server_state.work_db.set_fleet_episode_review(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::CI_STALL_DETECTION_FLAG
                && !enabled
                && let Err(err) = server_state.work_db.close_ci_fleet_episodes()
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::GITHUB_API_TRAFFIC_FLAG {
                server_state.note_github_traffic_enabled(enabled);
            }
            if name == boss_feature_flags::BG_COORDINATOR_RESUME_ANSWERS_FLAG
                && let Err(err) = server_state.work_db.set_bg_coordinator_resume_answers(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::OWNER_QUESTION_PLACEMENT_FLAG
                && let Err(err) = server_state.work_db.set_owner_question_placement(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::FORWARDED_QUESTION_REWRITES_FLAG
                && let Err(err) = server_state.work_db.set_forwarded_question_rewrites(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::FORWARDED_CARD_DECISION_FLAG
                && let Err(err) = server_state.work_db.set_forwarded_card_decision(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if (name == boss_feature_flags::HUMAN_ANSWER_GUARDS_FLAG
                || name == boss_feature_flags::HUMAN_GATE_QUESTION_GUARD_FLAG)
                && let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string())
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::REVIEW_WAITING_ON_PERSON_IN_READY_FLAG
                && let Err(err) = server_state.work_db.set_review_waiting_on_person_in_ready(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::HUMAN_PREREQUISITE_ANSWERS_FLAG
                && let Err(err) = server_state.work_db.set_human_prerequisite_answers(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::GATEKEEPER_CLOSED_ITEM_CARD_GUARD_FLAG
                && let Err(err) = server_state.work_db.set_gatekeeper_closed_item_card_guard(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::GATEKEEPER_CARD_EFFECT_GUARD_FLAG
                && let Err(err) = server_state.work_db.set_gatekeeper_card_effect_guard(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG
                && let Err(err) = server_state.work_db.set_bg_coordinator_infra_ci_rerun(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG
                && let Err(err) = server_state.work_db.set_owner_approved_ci_rerun(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG
                && let Err(err) = server_state.work_db.set_gatekeeper_over_limit_split_guard(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::CHURN_GUARD_IGNORES_ACCEPTED_SPLITS_FLAG
                && let Err(err) = server_state.work_db.set_churn_guard_ignores_accepted_splits(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_INTENT_BOARD_FLAG
                && let Err(err) = server_state.work_db.set_merge_intent_board(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_RUNNING_REPAIR_CARDS_FLAG
                && let Err(err) = server_state.work_db.set_merge_running_repair_cards(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG
                && let Err(err) = server_state.work_db.set_reconcile_parent_on_active_revision(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::POST_START_STREAK_INTENTIONAL_OUTCOMES_FLAG {
                if let Err(err) = server_state.work_db.set_post_start_streak_intentional_outcomes(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.broadcast_engine_health().await;
            }
            if name == boss_feature_flags::COST_REVIEW_ATTRIBUTION_FLAG
                && let Err(err) = server_state.work_db.set_cost_review_attribution_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::WORK_ITEM_PROVENANCE_FLAG
                && let Err(err) = server_state.work_db.set_work_item_provenance_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_REVIEW_STANDING_REQUEST_READMISSION_FLAG
                && let Err(err) = server_state
                    .work_db
                    .set_merge_review_standing_request_readmission(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_REQUEST_CURRENT_HEAD_REVIEW_FLAG
                && let Err(err) = server_state.work_db.set_merge_request_current_head_review(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_REQUEST_END_WITHDRAWS_SUBMISSION_FLAG
                && let Err(err) = server_state.work_db.set_merge_request_end_withdraws_submission(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_INTENT_END_RECONCILIATION_FLAG
                && let Err(err) = server_state.work_db.set_merge_intent_end_reconciliation(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_INTENT_DURABLE_REPAIR_EVIDENCE_FLAG
                && let Err(err) = server_state.work_db.set_merge_intent_durable_repair_evidence(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG
                && let Err(err) = server_state.work_db.set_merge_intent_review_fix_settlement(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::DECLARED_INCOMPLETE_DECISIONS_FLAG
                && let Err(err) = server_state
                    .work_db
                    .set_metadata(&name, if enabled { "true" } else { "false" })
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::MERGE_CONFLICT_ENGINE_OWNED_FLAG
                && let Err(err) = server_state.work_db.set_merge_conflict_engine_owned(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BG_COORDINATOR_EVIDENCE_PARKING_POLICY_FLAG
                && let Err(err) = server_state
                    .work_db
                    .set_metadata(name.as_str(), if enabled { "true" } else { "false" })
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BG_COORDINATOR_WORKSPACE_RETRY_FLAG
                && let Err(err) = server_state.work_db.set_bg_coordinator_workspace_retry(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_review_delivery(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_KEEP_APPROVED_ENTRIES_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_keep_approved_entries(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_VALUE_REVIEW_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_value_review(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_SCOPE_REVIEW_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_scope_review(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::PROJECT_PLAN_MERGE_APPROVAL_FLAG
                && let Err(err) = server_state.work_db.set_project_plan_merge_approval(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            tracing::info!(
                flag = %name,
                enabled,
                previous = ?before,
                was_overridden,
                caller_class,
                source = %source,
                "feature-flags: flag override cleared",
            );
            if name == boss_feature_flags::CROSS_PRODUCT_DEPENDENCIES_FLAG
                && let Err(err) = server_state.work_db.set_cross_product_dependencies_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BG_CROSS_PRODUCT_CREATION_FLAG
                && let Err(err) = server_state.work_db.set_bg_cross_product_creation_enabled(enabled)
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if (name == boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG
                || name == boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG
                || name == boss_feature_flags::DESIGN_PLAN_ANSWER_RESTART_FLAG
                || name == boss_feature_flags::BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG
                || name == boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG
                || name == boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG
                || name == boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG
                || name == boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG
                || name == boss_feature_flags::FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG
                || name == boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG)
                && let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string())
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG
                || name == boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG
                || name == boss_feature_flags::UNPIN_AUTOMATION_TRIAGE_FLAG
                || name == boss_feature_flags::REVIEW_CURRENT_PAIR_FALLBACK_FLAG
                || name == boss_feature_flags::ZERO_SHARE_CAPABILITY_FALLBACK_FLAG
                || name == boss_feature_flags::TRAFFIC_SPLIT_HOST_CAPABILITY_FLAG
                || name == boss_feature_flags::LOCAL_ONLY_DRIVER_HOST_PLACEMENT_FLAG
                || name == boss_feature_flags::RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG
                || name == boss_feature_flags::REVIEW_BATCH_HEAD_FRESHNESS_FLAG
            {
                if let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string()) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_work_db::DRIVER_CREDENTIAL_AVAILABILITY_FLAG {
                if let Err(err) = server_state.work_db.set_driver_credential_availability(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::USAGE_CREDIT_REFUSAL_RECOVERY_FLAG {
                if let Err(err) = server_state.work_db.set_usage_credit_refusal_recovery(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::CLAUDE_CREDIT_AWARE_FLAG {
                if let Err(err) = server_state.work_db.set_claude_credit_aware(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::CODEX_CREDIT_AWARE_FLAG {
                if let Err(err) = server_state.work_db.set_codex_credit_aware(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::DRIVER_SHORT_WINDOW_PACING_FLAG {
                if let Err(err) = server_state.work_db.set_driver_short_window_pacing(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::BEDROCK_CONCURRENCY_CAP_FLAG {
                if let Err(err) = server_state.work_db.set_bedrock_concurrency_cap(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG
                && let Err(err) = server_state.work_db.set_metadata(&name, &enabled.to_string())
            {
                send_work_error(&sink, &request_id, &err);
                return;
            }
            if name == boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG {
                if let Err(err) = server_state.work_db.set_metadata(
                    boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG,
                    &enabled.to_string(),
                ) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.publish_driver_availability_if_changed().await;
            }
            if name == boss_feature_flags::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG {
                if let Err(err) = server_state.work_db.set_bedrock_adaptive_concurrency(enabled) {
                    send_work_error(&sink, &request_id, &err);
                    return;
                }
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            let broadcast_coordinator_config = name == boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG;
            if name == boss_feature_flags::AGY_CREDIT_AWARE_FLAG {
                server_state.execution_coordinator.kick();
                server_state.publish_driver_availability_if_changed().await;
            }
            push_app_consumed_flag(&server_state, &name).await;
            if name == boss_feature_flags::COORDINATOR_THREAD_HIDE_UNTIL_NAMED_FLAG {
                super::coordinator_threads::publish_seed_threads(&server_state).await;
            }
            if name == boss_feature_flags::GITHUB_API_TRAFFIC_FLAG {
                server_state.broadcast_engine_health().await;
            }
            send_response(&sink, &request_id, FrontendEvent::FeatureFlagSet { name, enabled });
            push_feature_flag_replicas(&server_state);
            if broadcast_coordinator_config {
                server_state.broadcast_engine_pool_config().await;
            }
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

/// Client-consumed kill switches must reach the app even when changed by
/// a CLI session. Reuse the initial capability-registration snapshot contract.
async fn push_app_consumed_flag(server_state: &ServerState, name: &str) {
    if matches!(
        name,
        boss_feature_flags::MERGE_REQUEST_STATE_RECONCILIATION_FLAG
            | boss_feature_flags::PAGED_DONE_HISTORY_FLAG
            | boss_feature_flags::NATIVE_DIFF_VIEWER_FLAG
            | boss_feature_flags::MERGE_CLICK_HISTORY_FLAG
            | boss_feature_flags::COORDINATOR_CHAT_BOTTOM_VISIBILITY_FLAG
            | boss_feature_flags::COALESCE_REJECTED_WORK_TREE_REFETCH_FLAG
    ) {
        server_state
            .push_to_app_session(FrontendEvent::FeatureFlagsList {
                flags: feature_flags_snapshot_to_wire(server_state),
                experiments: experiment_listings_to_wire(server_state),
            })
            .await;
    }
}

/// Update the engine's capability registry with the IDs reported by the
/// macOS app and reply with the updated flag list so the debug pane
/// reflects accurate `capability_present` values immediately.
pub(super) async fn handle_register_capabilities(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::RegisterCapabilities { capability_ids } = req else {
        unreachable!()
    };
    if capability_ids.iter().any(|id| id == boss_frame_lanes::CAPABILITY) {
        let flags = server_state.feature_flags.clone();
        sink.interleave
            .negotiate(move || flags.is_enabled(boss_feature_flags::INTERLEAVED_APP_FRAMES_FLAG));
    }
    server_state.capability_registry.replace_all(capability_ids);
    let flags = feature_flags_snapshot_to_wire(&server_state);
    let experiments = experiment_listings_to_wire(&server_state);
    send_response(
        &sink,
        &request_id,
        FrontendEvent::FeatureFlagsList { flags, experiments },
    );
}

fn experiment_listings_to_wire(server_state: &ServerState) -> Vec<boss_protocol::ExperimentListEntry> {
    server_state
        .feature_flags
        .list_experiments()
        .into_iter()
        .map(boss_engine_runtime::cost_report::outcomes::experiment_list_entry)
        .collect()
}

/// Best-effort replica push so already-running remote workers honour the
/// latest override map at their next PreToolUse. No connected hub is a
/// no-op (local workers already read the engine file).
fn push_feature_flag_replicas(server_state: &ServerState) {
    let Some(stream) = server_state.hub_stream() else {
        return;
    };
    let flags = Arc::clone(&server_state.feature_flags);
    boss_task_scope::spawn(async move {
        stream
            .push_feature_flags(move || match flags.snapshot_toml() {
                Ok(snapshot) => Some(snapshot),
                Err(err) => {
                    tracing::warn!(?err, "feature-flags: could not snapshot overrides for remote replicas");
                    None
                }
            })
            .await;
    });
}

/// Build the wire-protocol flag list from the live store + capability
/// registry. Extracted so both `ListFeatureFlags` and
/// `RegisterCapabilities` share the same mapping code.
fn feature_flags_snapshot_to_wire(server_state: &ServerState) -> Vec<boss_protocol::FeatureFlagSnapshot> {
    server_state
        .feature_flags
        .snapshot_all(Some(&server_state.capability_registry))
        .into_iter()
        .map(|snap| boss_protocol::FeatureFlagSnapshot {
            name: snap.name,
            description: snap.description,
            category: snap.category,
            default_enabled: snap.default_enabled,
            enabled: snap.enabled,
            capability_present: snap.capability_present,
            overridden: snap.overridden,
            state_since_epoch_s: snap.state_since_epoch_s,
            state_since_exact: snap.state_since_exact,
        })
        .collect()
}

pub(super) async fn handle_get_settings(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetSettings = req else {
        unreachable!()
    };
    {
        let snapshots = server_state.settings.snapshot_all();
        let throttle = match boss_engine_runtime::worker_throttle::snapshot(&server_state.work_db) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                send_work_error(&sink, &request_id, err.to_string());
                return;
            }
        };
        let settings = snapshots
            .into_iter()
            .map(|snap| boss_protocol::SettingSnapshot {
                key: snap.key,
                description: snap.description,
                default_enabled: snap.default_enabled,
                enabled: snap.enabled,
            })
            .chain(std::iter::once(throttle))
            .collect();
        let string_settings = server_state
            .settings
            .snapshot_string_settings()
            .into_iter()
            .map(|snap| boss_protocol::StringSettingSnapshot {
                key: snap.key,
                description: snap.description,
                default_value: snap.default_value,
                value: snap.value,
                allowed_values: snap.allowed_values,
                allows_custom: snap.allows_custom,
            })
            .collect();
        let coordinators = Some(server_state.coordinators_config_snapshot());
        send_response(
            &sink,
            &request_id,
            FrontendEvent::SettingsList {
                settings,
                string_settings,
                coordinators,
            },
        );
    }
}

fn offsite_wire(
    config: &boss_engine_offsite_backup::OffsiteConfig,
    load_error: Option<String>,
) -> boss_protocol::OffsiteBackupSettings {
    boss_protocol::OffsiteBackupSettings {
        enabled: config.enabled,
        destination: config
            .destination
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        keep_hourly: u32::try_from(config.keep_hourly).unwrap_or(u32::MAX),
        keep_daily: u32::try_from(config.keep_daily).unwrap_or(u32::MAX),
        load_error,
    }
}

pub(super) async fn handle_get_offsite_backup(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetOffsiteBackup = req else {
        unreachable!()
    };
    let settings = match server_state.settings.offsite_config() {
        Ok(config) => offsite_wire(&config, None),
        Err(err) => offsite_wire(
            &boss_engine_offsite_backup::OffsiteConfig::default(),
            Some(format!("{err:#}")),
        ),
    };
    send_response(&sink, &request_id, FrontendEvent::OffsiteBackupSettings { settings });
}

pub(super) async fn handle_set_offsite_backup(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetOffsiteBackup {
        enabled,
        destination,
        keep_hourly,
        keep_daily,
    } = req
    else {
        unreachable!()
    };
    let config = boss_engine_offsite_backup::OffsiteConfig {
        enabled,
        destination: destination
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty())
            .map(std::path::PathBuf::from),
        keep_hourly: keep_hourly as usize,
        keep_daily: keep_daily as usize,
    };
    match server_state.settings.set_offsite_config(&config) {
        Ok(()) => {
            tracing::info!(
                enabled,
                "settings: off-machine backup configured via macOS Settings window"
            );
            send_response(
                &sink,
                &request_id,
                FrontendEvent::OffsiteBackupSettings {
                    settings: offsite_wire(&config, None),
                },
            );
        }
        Err(err) => send_work_error(&sink, &request_id, format!("{err:#}")),
    }
}

pub(super) async fn handle_set_setting(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetSetting { key, enabled, value } = req else {
        unreachable!()
    };
    let is_bool = key == boss_engine_runtime::worker_throttle::SETTING_KEY
        || boss_engine_runtime::settings::SettingsStore::is_bool_setting(&key);
    let is_string = boss_engine_runtime::settings::SettingsStore::is_string_setting(&key);

    if is_bool {
        let Some(flag) = enabled else {
            send_work_error(
                &sink,
                &request_id,
                format!("boolean setting {key:?} requires `enabled`"),
            );
            return;
        };
        if value.is_some() {
            send_work_error(
                &sink,
                &request_id,
                format!("boolean setting {key:?} does not accept a string `value`"),
            );
            return;
        }
        let result = if key == boss_engine_runtime::worker_throttle::SETTING_KEY {
            boss_engine_runtime::worker_throttle::set(&server_state.work_db, flag)
        } else {
            server_state.settings.set(&key, flag)
        };
        match result {
            Ok(()) => {
                tracing::info!(
                    %key,
                    enabled = flag,
                    "settings: toggled via macOS Settings window",
                );
                let coordinators = Some(server_state.coordinators_config_snapshot());
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::SettingSet {
                        key,
                        enabled: flag,
                        value: None,
                        coordinators,
                    },
                );
            }
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
        return;
    }

    if is_string {
        let Some(new_value) = value else {
            send_work_error(&sink, &request_id, format!("string setting {key:?} requires `value`"));
            return;
        };
        if enabled.is_some() {
            send_work_error(
                &sink,
                &request_id,
                format!("string setting {key:?} does not accept a boolean `enabled`"),
            );
            return;
        }
        match server_state.settings.set_string(&key, &new_value) {
            Ok(()) => {
                tracing::info!(
                    %key,
                    value = %new_value,
                    "settings: updated string setting",
                );
                if key == boss_engine_runtime::settings::BG_COORDINATOR_MODEL_SETTING
                    || key == boss_engine_runtime::settings::BG_COORDINATOR_EFFORT_SETTING
                {
                    server_state.wake_bg_coordinator();
                }
                let recover_failed_start = key == boss_engine_runtime::settings::COORDINATOR_DRIVER_SETTING
                    && should_recover_coordinator_after_driver_change(&server_state);
                server_state.broadcast_engine_pool_config().await;
                let coordinators = Some(server_state.coordinators_config_snapshot());
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::SettingSet {
                        key,
                        enabled: false,
                        value: Some(new_value),
                        coordinators,
                    },
                );
                if recover_failed_start && server_state.app_session.lock().await.is_some() {
                    let state = server_state.clone();
                    boss_task_scope::spawn(async move {
                        sessions::attach_coordinator_to_registered_app(state).await;
                    });
                }
            }
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
        return;
    }

    send_work_error(&sink, &request_id, format!("unknown setting: {key}"));
}

pub(super) async fn handle_kick_pr_reconcilers(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::KickPrReconcilers = req else {
        unreachable!()
    };
    {
        server_state.pr_reconciler_kick.notify_one();
        tracing::debug!("merge poller: activation kick received from app");
        send_response(&sink, &request_id, FrontendEvent::PrReconcilersKicked { kicked: true });
    }
}

pub(super) async fn handle_get_dispatch_concurrency(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetDispatchConcurrency = req else {
        unreachable!()
    };
    let limit = server_state.execution_coordinator.max_concurrent_interactive_workers();
    let max = server_state
        .execution_coordinator
        .worker_pool()
        .capacity_sync()
        .min(boss_execution_contracts::MAX_WORKER_POOL_SIZE);
    send_response(
        &sink,
        &request_id,
        FrontendEvent::DispatchConcurrencyResult {
            limit,
            max,
            clamped_from: None,
        },
    );
}

pub(super) async fn handle_set_dispatch_concurrency(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetDispatchConcurrency { limit } = req else {
        unreachable!()
    };
    let coordinator = &server_state.execution_coordinator;
    let previous = coordinator.max_concurrent_interactive_workers();
    let outcome = match coordinator.set_max_concurrent_interactive_workers(limit) {
        Ok(outcome) => outcome,
        Err(message) => {
            send_work_error(&sink, &request_id, message);
            return;
        }
    };
    let max = coordinator
        .worker_pool()
        .capacity_sync()
        .min(boss_execution_contracts::MAX_WORKER_POOL_SIZE);
    // Persist so the cap survives an engine restart — same pattern as
    // `handle_set_dispatch_paused`.
    if let Err(err) = work_db.set_metadata(METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT, &outcome.applied.to_string()) {
        tracing::warn!(
            requested = limit,
            applied = outcome.applied,
            ?err,
            "dispatch_concurrency: failed to persist to state.db — state is \
             applied in-memory but will revert on engine restart",
        );
    }
    if outcome.applied > previous {
        // A bare store on the coordinator doesn't itself wake
        // `drain_ready_queue`; kick it so newly-available capacity is used
        // immediately instead of sitting idle until the next
        // naturally-triggered drain pass.
        coordinator.kick();
        tracing::info!(
            previous,
            applied = outcome.applied,
            "dispatch: interactive concurrency cap raised — scheduler kicked to use new capacity",
        );
    } else {
        tracing::info!(
            previous,
            applied = outcome.applied,
            "dispatch: interactive concurrency cap lowered"
        );
    }
    if let Some(requested) = outcome.clamped_from {
        tracing::warn!(
            requested,
            applied = outcome.applied,
            max,
            "dispatch_concurrency: requested value exceeded the worker-pool ceiling — clamped",
        );
    }
    send_response(
        &sink,
        &request_id,
        FrontendEvent::DispatchConcurrencyResult {
            limit: outcome.applied,
            max,
            clamped_from: outcome.clamped_from,
        },
    );
}

/// Serve the per-driver provider quota snapshot.
///
/// The request loop is sequential, so this handler must not await a probe
/// cycle: it replies immediately with whatever is cached, and if the TTL has
/// expired or a refresh was explicitly requested, a background task runs the
/// cycle and `send_push`es a further `DriverQuotaUsageResult` as each driver's
/// probe lands, then a final one (empty `pending_drivers`) when the cycle ends.
/// Opening Preferences therefore does not stall every other app RPC behind
/// the child-process probes. The figures here are each driver's
/// *provider's* own view — never Boss's internal token accounting, which
/// measures a different thing.
///
/// A driver that cannot be read comes back as an explicit failure entry, not
/// as an omission: the snapshot always describes every implemented driver.
pub(super) async fn handle_get_driver_quota_usage(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetDriverQuotaUsage {
        driver,
        refresh,
        since_epoch_s,
        until_epoch_s,
    } = req
    else {
        unreachable!()
    };
    let lookup = server_state
        .driver_quota
        .lookup_driver(refresh, driver.as_deref())
        .await;
    let mut snapshot = lookup.snapshot;
    match load_quota_history(&work_db, since_epoch_s, until_epoch_s).await {
        Ok(history) => snapshot.history = history,
        Err(err) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: format!("Loading quota history: {err:#}"),
                },
            );
            return;
        }
    }
    snapshot = with_driver_pacing(&work_db, snapshot);
    send_response(&sink, &request_id, FrontendEvent::DriverQuotaUsageResult { snapshot });
    if lookup.should_probe {
        let quota = Arc::clone(&server_state.driver_quota);
        let sink = Arc::clone(&sink);
        let work_db = Arc::clone(&work_db);
        boss_task_scope::spawn(async move {
            // Each driver's result is pushed as its probe lands; the final
            // snapshot (no pending drivers) closes the request. Progress
            // pushes omit history so a landing probe is not a DB scan.
            let progress_sink = Arc::clone(&sink);
            let progress_state = Arc::clone(&server_state);
            let snapshot = quota
                .snapshot_driver_with_progress(refresh, driver.as_deref(), move |snapshot| {
                    apply_quota_availability(&progress_state, &snapshot);
                    let snapshot = with_driver_pacing(&progress_state.work_db, snapshot);
                    send_push(&progress_sink, FrontendEvent::DriverQuotaUsageResult { snapshot });
                })
                .await;
            apply_quota_availability(&server_state, &snapshot);
            server_state.publish_driver_availability_if_changed().await;
            let mut snapshot = snapshot;
            match load_quota_history(&work_db, since_epoch_s, until_epoch_s).await {
                Ok(history) => snapshot.history = history,
                Err(err) => {
                    send_push(
                        &sink,
                        FrontendEvent::WorkError {
                            message: format!("Loading quota history: {err:#}"),
                        },
                    );
                    return;
                }
            }
            snapshot = with_driver_pacing(&work_db, snapshot);
            send_push(&sink, FrontendEvent::DriverQuotaUsageResult { snapshot });
        });
    }
}

pub(super) fn with_driver_pacing(
    work_db: &boss_work_db::WorkDb,
    mut snapshot: boss_protocol::DriverQuotaSnapshot,
) -> boss_protocol::DriverQuotaSnapshot {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if let Err(err) = work_db.annotate_usage_credit_capacity(&mut snapshot) {
        tracing::warn!(?err, "could not annotate usage credit capacity");
    }
    snapshot.pacing = match work_db.driver_pacing_snapshot(now) {
        Ok(pacing) => pacing,
        Err(err) => {
            tracing::warn!(?err, "could not load driver pacing for quota snapshot");
            Vec::new()
        }
    };
    snapshot.dispatch = match work_db.driver_dispatch_statuses() {
        Ok(dispatch) => dispatch,
        Err(err) => {
            tracing::warn!(?err, "could not load driver dispatch status for quota snapshot");
            Vec::new()
        }
    };
    snapshot
}

pub(super) fn apply_quota_availability(server_state: &Arc<ServerState>, snapshot: &boss_protocol::DriverQuotaSnapshot) {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    match server_state.work_db.record_quota_snapshot(snapshot, now) {
        Ok(true) => server_state.execution_coordinator.kick(),
        Ok(false) => {}
        Err(err) => tracing::error!(?err, "could not apply provider quota windows to driver availability"),
    }
}

pub(super) use boss_rpc_reporting::cost::load_quota_history;

/// Persist adapter: the quota cache never depends on the work DB.
pub(super) struct WorkDbQuotaSink {
    pub db: Arc<WorkDb>,
    pub state: std::sync::Weak<ServerState>,
}

impl boss_engine_driver_quota::QuotaSnapshotSink for WorkDbQuotaSink {
    fn persist(&self, entry: &boss_protocol::DriverQuotaEntry) {
        if let Err(err) = self.db.driver_quota_insert(entry) {
            tracing::warn!(?err, driver = %entry.driver, "driver_quota: persist snapshot failed");
        }
        super::quota_calibration::remember_kiro_plan(&self.db, entry);
        if let Some(state) = self.state.upgrade() {
            apply_quota_availability(
                &state,
                &boss_protocol::DriverQuotaSnapshot {
                    entries: vec![entry.clone()],
                    ..Default::default()
                },
            );
            boss_task_scope::spawn(async move {
                state.publish_driver_availability_if_changed().await;
            });
        }
    }
}

/// Installs the persist sink so every probe outcome is stored, then starts the sampler.
pub(super) fn start_driver_quota_history(server_state: &Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    server_state.driver_quota.set_sink(Arc::new(WorkDbQuotaSink {
        db: server_state.work_db.clone(),
        state: Arc::downgrade(server_state),
    }));
    spawn_driver_quota_sampler(Arc::clone(server_state))
}

/// 15-minute token-free quota sample plus retention prune. The flag is a
/// kill switch for the sample; prune still runs so app-driven rows cannot
/// grow without bound. Each tick also refits the quota weight calibration
/// when the stored fit has gone stale.
pub(super) fn spawn_driver_quota_sampler(server_state: Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    boss_task_scope::spawn(async move {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + boss_work_db::DRIVER_QUOTA_SAMPLE_INTERVAL,
            boss_work_db::DRIVER_QUOTA_SAMPLE_INTERVAL,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous = None;
        loop {
            interval.tick().await;
            let registry = server_state.metrics.as_ref();
            boss_engine_runtime::sweep_metrics::DRIVER_QUOTA_SAMPLE.record_tick(registry, &mut previous);
            let pass = boss_engine_runtime::sweep_metrics::DRIVER_QUOTA_SAMPLE.begin();
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            let cutoff = now.saturating_sub(boss_work_db::DRIVER_QUOTA_RETENTION_DAYS.saturating_mul(86_400));
            if let Err(err) = server_state.work_db.driver_quota_prune(cutoff) {
                tracing::warn!(?err, "driver_quota: prune failed");
            }
            let items = if server_state
                .feature_flags
                .is_enabled(boss_feature_flags::DRIVER_QUOTA_BACKGROUND_SAMPLE_FLAG)
            {
                sample_driver_quota(&server_state, &server_state.driver_quota).await
            } else {
                0
            };
            pass.finish(registry, items);
            // After the sample, so a refit reads the reading just stored, and
            // outside the pass so the sample's timing stays the sample's. Not
            // gated on the flag: readings the app requests are fitted too.
            super::quota_calibration::refresh_if_due(&server_state, now).await;
        }
    })
}

pub(super) async fn handle_get_driver_traffic_split(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetDriverTrafficSplit = req else {
        unreachable!()
    };
    if let Err(err) = work_db.get_driver_traffic_split() {
        send_work_error(&sink, &request_id, err);
        return;
    }
    send_response(&sink, &request_id, server_state.traffic_split_event());
}

pub(super) async fn handle_sol_comparison_report(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::GetSolComparisonReport {
        since_epoch_s,
        until_epoch_s,
    } = req
    else {
        unreachable!()
    };
    match ctx
        .work_db
        .sol_comparison_records_in_window(since_epoch_s, until_epoch_s)
    {
        Ok(records) => send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::SolComparisonReport {
                report: boss_engine_runtime::cost_report::sol::build_sol_report(&records),
            },
        ),
        Err(err) => send_work_error(&ctx.sink, &ctx.request_id, &err),
    }
}

pub(super) async fn handle_codex_sol_percentage(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let result = match req {
        FrontendRequest::GetCodexSolPercentage => work_db.get_codex_sol_percentage(),
        FrontendRequest::SetCodexSolPercentage { percentage } => {
            let before = work_db.get_codex_sol_percentage().ok();
            let result = work_db.set_codex_sol_percentage(percentage);
            if let Ok(applied) = &result {
                let caller_class = server_state.flag_change_caller_class(peer_pid, DEFAULT_FLAG_CHANGE_SOURCE);
                boss_engine_runtime::audit::record_event(
                    "codex_sol_percentage_changed",
                    &serde_json::json!({
                        "action": "set",
                        "caller_class": caller_class,
                        "setting": "codex_sol_percentage",
                        "old_value": before,
                        "new_value": applied,
                        "request_id": request_id,
                    }),
                );
            }
            result
        }
        _ => unreachable!(),
    };
    match result {
        Ok(percentage) => send_response(&sink, &request_id, FrontendEvent::CodexSolPercentage { percentage }),
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub(super) async fn handle_get_review_drivers(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetReviewDrivers = req else {
        unreachable!()
    };
    match work_db.get_review_drivers() {
        Ok(current) => send_response(
            &sink,
            &request_id,
            FrontendEvent::ReviewDriversResult {
                current,
                eligible: eligible_review_drivers(),
            },
        ),
        Err(err) => send_work_error(&sink, &request_id, err),
    }
}

pub(super) async fn handle_set_review_drivers(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::SetReviewDrivers { drivers } = req else {
        unreachable!()
    };
    let result = ctx.work_db.set_review_drivers(drivers.clone());
    reply_review_drivers(ctx, drivers, result).await;
}

fn log_review_drivers(pair: &ReviewDrivers, err: Option<&dyn std::fmt::Display>) {
    if let Some(err) = err {
        tracing::warn!(first = %pair.drivers[0], second = %pair.drivers[1], %err, "review_drivers: rejected");
    } else {
        tracing::info!(first = %pair.drivers[0], second = %pair.drivers[1], "review_drivers: updated");
    }
}

async fn reply_review_drivers(ctx: Dispatch, proposed: ReviewDrivers, result: anyhow::Result<ReviewDrivers>) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    match result {
        Ok(current) => {
            log_review_drivers(&current, None);
            let event = FrontendEvent::ReviewDriversResult {
                current: current.clone(),
                eligible: eligible_review_drivers(),
            };
            send_response(&sink, &request_id, event.clone());
            server_state
                .topic_broker
                .publish(boss_protocol::TOPIC_REVIEW_DRIVERS, FrontendEventEnvelope::push(event))
                .await;
        }
        Err(err) => {
            log_review_drivers(&proposed, Some(&err));
            send_work_error(&sink, &request_id, err);
        }
    }
}

pub(super) async fn handle_set_driver_pacing_override(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetDriverPacingOverride { driver, override_mode } = req else {
        unreachable!()
    };
    match work_db.set_driver_pacing_override(&driver, override_mode) {
        Ok(_) => {
            tracing::info!(%driver, ?override_mode, "driver_pacing: override updated");
            server_state.execution_coordinator.kick();
            let event = server_state.publish_and_traffic_split_event().await;
            send_response(&sink, &request_id, event);
        }
        Err(err) => {
            tracing::warn!(%driver, ?override_mode, %err, "driver_pacing: override rejected");
            send_work_error(&sink, &request_id, err);
        }
    }
}

pub(super) async fn handle_set_bedrock_max_workers(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::SetBedrockMaxWorkers { max_workers } = req else {
        unreachable!()
    };
    let caller_class = ctx
        .server_state
        .flag_change_caller_class(ctx.peer_pid, DEFAULT_FLAG_CHANGE_SOURCE);
    match ctx.work_db.set_bedrock_max_workers(max_workers) {
        Ok(previous) => {
            boss_engine_runtime::audit::record_event(
                "bedrock_max_workers_changed",
                &serde_json::json!({
                    "action": "set",
                    "caller_class": caller_class,
                    "setting": "bedrock_max_workers",
                    "old_value": previous,
                    "new_value": max_workers,
                    "request_id": ctx.request_id,
                }),
            );
            ctx.server_state.execution_coordinator.kick();
            let event = ctx.server_state.publish_and_traffic_split_event().await;
            send_response(&ctx.sink, &ctx.request_id, event);
        }
        Err(err) => {
            tracing::warn!(max_workers, error = ?err, "engine: set Bedrock max workers refused");
            send_work_error(&ctx.sink, &ctx.request_id, err);
        }
    }
}

pub(super) async fn handle_set_driver_traffic_split(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::SetDriverTrafficSplit { split } = req else {
        unreachable!()
    };
    let before = ctx.work_db.get_driver_traffic_split().ok();
    let caller_class = ctx
        .server_state
        .flag_change_caller_class(ctx.peer_pid, DEFAULT_FLAG_CHANGE_SOURCE);
    let reset_streaks = ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::ZERO_SHARE_FAILURE_STREAK_RESET_FLAG);
    let result = ctx
        .work_db
        .set_driver_traffic_split_with_streak_reset(split, reset_streaks);
    reply_driver_traffic_split(ctx, split, result, before, caller_class).await;
}

fn driver_traffic_levels_flag_off_error(ctx: &Dispatch) -> bool {
    if ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::DRIVER_TRAFFIC_LEVELS_FLAG)
    {
        return false;
    }
    send_work_error(
        &ctx.sink,
        &ctx.request_id,
        "driver_traffic_levels is off; set exact percentages instead",
    );
    true
}

pub(super) async fn handle_set_driver_traffic_level(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::SetDriverTrafficLevel { driver, level } = req else {
        unreachable!()
    };
    if driver_traffic_levels_flag_off_error(&ctx) {
        return;
    }
    let before = ctx.work_db.get_driver_traffic_split().ok();
    let caller_class = ctx
        .server_state
        .flag_change_caller_class(ctx.peer_pid, DEFAULT_FLAG_CHANGE_SOURCE);
    let reset_streaks = ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::ZERO_SHARE_FAILURE_STREAK_RESET_FLAG);
    let result = ctx
        .work_db
        .set_driver_traffic_level_with_streak_reset(&driver, level, reset_streaks);
    let proposed = result.as_ref().copied().unwrap_or_else(|_| before.unwrap_or_default());
    reply_driver_traffic_split(ctx, proposed, result, before, caller_class).await;
}

pub(super) async fn handle_preview_driver_traffic_level(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::PreviewDriverTrafficLevel { driver, level } = req else {
        unreachable!()
    };
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::DRIVER_TRAFFIC_LEVELS_FLAG)
    {
        send_work_error(
            &sink,
            &request_id,
            "driver_traffic_levels is off; set exact percentages instead",
        );
        return;
    }
    match work_db.preview_driver_traffic_level(&driver, level) {
        Ok((split, levels)) => {
            let mut event = server_state.traffic_split_event();
            if let FrontendEvent::DriverTrafficSplitResult {
                split: configured,
                levels: status,
                ..
            } = &mut event
            {
                *configured = split;
                *status = levels;
            }
            send_response(&sink, &request_id, event);
        }
        Err(err) => send_work_error(&sink, &request_id, err),
    }
}

fn log_driver_traffic_split(split: DriverTrafficSplit, err: Option<&dyn std::fmt::Display>) {
    if let Some(err) = err {
        tracing::warn!(
            grok = split.grok,
            claude = split.claude,
            codex = split.codex,
            agy = split.agy,
            agy_3p = split.agy_3p,
            zero_share_exclusions = ?split.zero_share_exclusions(),
            %err,
            "driver_traffic_split: rejected",
        );
    } else {
        tracing::info!(
            grok = split.grok,
            claude = split.claude,
            codex = split.codex,
            agy = split.agy,
            agy_3p = split.agy_3p,
            zero_share_exclusions = ?split.zero_share_exclusions(),
            "driver_traffic_split: updated",
        );
    }
}

async fn reply_driver_traffic_split(
    ctx: Dispatch,
    proposed: DriverTrafficSplit,
    result: anyhow::Result<DriverTrafficSplit>,
    before: Option<DriverTrafficSplit>,
    caller_class: &'static str,
) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    match result {
        Ok(applied) => {
            log_driver_traffic_split(applied, None);
            boss_engine_runtime::audit::record_event(
                "driver_traffic_split_changed",
                &serde_json::json!({
                    "action": "set",
                    "caller_class": caller_class,
                    "setting": "driver_traffic_split",
                    "old_value": before,
                    "new_value": applied,
                    "request_id": request_id,
                }),
            );
            let event = server_state.publish_and_traffic_split_event().await;
            send_response(&sink, &request_id, event);
        }
        Err(err) => {
            log_driver_traffic_split(proposed, Some(&err));
            send_work_error(&sink, &request_id, err);
        }
    }
}

pub(super) async fn handle_set_dispatch_paused(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetDispatchPaused { paused, reason, scope } = req else {
        unreachable!()
    };
    {
        let coordinator = &server_state.execution_coordinator;
        let current = coordinator.dispatch_pause();
        let scope_changed = paused
            && scope
                .filter(|s| *s == boss_protocol::DispatchPauseScope::AllSpawns)
                .is_some_and(|requested| {
                    current.as_ref().is_some_and(|pause| {
                        pause.scope != requested
                            || pause.origin != boss_execution_contracts::DispatchPauseOrigin::Operator
                    })
                });
        if current.is_some() == paused && !scope_changed {
            // Default and weaker requests preserve existing holds. Only an
            // explicit all-spawns request can widen or take ownership of one.
            tracing::debug!(paused, "set_dispatch_paused: idempotent no-op");
            send_response(&sink, &request_id, dispatch_state_result(current));
            return;
        }
        // A pause with no usable reason is rejected outright — dispatch must
        // never be found paused with no record of who paused it or why.
        // Ignored (never required) when resuming.
        let pause_reason = if paused {
            match reason.and_then(|r| PauseReason::new(r).ok()) {
                Some(reason) => Some(reason),
                None => {
                    send_work_error(
                        &sink,
                        &request_id,
                        "SetDispatchPaused { paused: true } requires a non-empty `reason`".to_owned(),
                    );
                    return;
                }
            }
        } else {
            None
        };
        // Snapshot the pause start (if any) before `resume_dispatch`
        // zeroes it on resume, so a resume's audit record can carry how
        // long the episode actually lasted.
        let paused_since_before = coordinator.dispatch_paused_since_epoch_s();
        let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs() as u64;
        // A human toggling `bossctl dispatch pause` / the app's pause switch
        // is always an operator-originated pause. What it holds is the
        // operator's explicit choice: by default PR-review and review-guide
        // executions — the lifecycle of a change already in flight, not new
        // work — stay exempt; `all_spawns` holds them too. Origin and scope
        // are recorded separately so who paused and what is held stay
        // independently visible. See `DispatchPauseOrigin`.
        let origin = boss_execution_contracts::DispatchPauseOrigin::Operator;
        let scope = scope.unwrap_or_default();
        let reason_str = if paused {
            let pause_reason = pause_reason.expect("validated above");
            let reason_str = pause_reason.as_str().to_owned();
            coordinator.pause_dispatch_scoped(now_epoch_s, origin, scope, pause_reason);
            Some(reason_str)
        } else {
            coordinator.resume_dispatch();
            None
        };
        // Persist the new state to the metadata table so it survives a restart.
        let db_result = if paused {
            work_db
                .set_metadata(METADATA_KEY_DISPATCH_PAUSED, "1")
                .and_then(|()| work_db.set_metadata(METADATA_KEY_DISPATCH_PAUSED_SINCE, &now_epoch_s.to_string()))
                .and_then(|()| work_db.set_metadata(METADATA_KEY_DISPATCH_PAUSE_ORIGIN, origin.as_metadata_str()))
                .and_then(|()| work_db.set_metadata(METADATA_KEY_DISPATCH_PAUSE_SCOPE, scope.as_str()))
                .and_then(|()| {
                    work_db.set_metadata(
                        METADATA_KEY_DISPATCH_PAUSE_REASON,
                        reason_str.as_deref().unwrap_or_default(),
                    )
                })
        } else {
            work_db
                .set_metadata(METADATA_KEY_DISPATCH_PAUSED, "0")
                .and_then(|()| work_db.set_metadata(METADATA_KEY_DISPATCH_PAUSED_SINCE, "0"))
                .and_then(|()| work_db.set_metadata(METADATA_KEY_DISPATCH_PAUSE_REASON, ""))
                .and_then(|()| work_db.set_metadata(METADATA_KEY_DISPATCH_PAUSE_SCOPE, ""))
        };
        if let Err(err) = db_result {
            tracing::warn!(
                paused,
                ?err,
                "dispatch_pause: failed to persist to state.db — state is \
                 applied in-memory but will revert on engine restart",
            );
        }
        if paused && scope.holds_reviews() {
            match work_db.release_unstartable_pre_merge_review_reservations() {
                Ok(released) if !released.is_empty() => tracing::info!(
                    released = released.len(),
                    "dispatch: released never-started pre-merge review reservations held by all-spawns pause"
                ),
                Ok(_) => {}
                Err(err) => tracing::warn!(
                    ?err,
                    "dispatch: failed to release never-started pre-merge review reservations on all-spawns pause"
                ),
            }
        }
        if paused {
            // The line states the scope from the same pause value the
            // admission gate reads (`scope_description`), so the words cannot
            // drift from the behaviour.
            let scope_description = coordinator
                .dispatch_pause()
                .map(|p| p.scope_description())
                .unwrap_or_default();
            tracing::info!(
                reason = reason_str.as_deref().unwrap_or_default(),
                scope = scope.as_str(),
                "dispatch: globally paused (operator, scope {}) — {scope_description}",
                scope.as_str(),
            );
            server_state
                .dispatch_events
                .emit(
                    boss_dispatch_events::DispatchEvent::new(
                        boss_dispatch_events::Stage::DispatchPaused,
                        boss_dispatch_events::Outcome::Ok,
                        "engine",
                    )
                    .with_details(serde_json::json!({
                        "origin": "operator",
                        "actor": "operator",
                        "paused_since_epoch_s": now_epoch_s,
                        "reviews_held": scope.holds_reviews(),
                        "pause_scope": scope.as_str(),
                        "scope": if scope.holds_reviews() {
                            serde_json::json!(["dispatch", "reviews"])
                        } else {
                            serde_json::json!(["dispatch"])
                        },
                        "reason": reason_str,
                    })),
                )
                .await;
        } else {
            // Re-kick the scheduler so anything that queued while paused is
            // drained immediately without waiting for the next external event.
            coordinator.kick();
            tracing::info!("dispatch: resumed — scheduler kicked to drain queued executions");
            let pause_duration_secs = paused_since_before.map(|since| now_epoch_s.saturating_sub(since));
            server_state
                .dispatch_events
                .emit(
                    boss_dispatch_events::DispatchEvent::new(
                        boss_dispatch_events::Stage::DispatchResumed,
                        boss_dispatch_events::Outcome::Ok,
                        "engine",
                    )
                    .with_details(serde_json::json!({
                        "origin": "operator",
                        "actor": "operator",
                        "resumed_at_epoch_s": now_epoch_s,
                        "pause_duration_secs": pause_duration_secs,
                        "reason": "operator requested resume via bossctl dispatch resume / the app's dispatch toggle",
                    })),
                )
                .await;
        }
        send_response(&sink, &request_id, dispatch_state_result(coordinator.dispatch_pause()));
        // NOTE: this handler deliberately does NOT broadcast the new health
        // report itself. `coordinator.pause_dispatch` / `resume_dispatch`
        // above already notified every subscriber of the pause-state
        // transition, and `ServerState::spawn_pause_state_health_broadcaster`
        // turns that into the engine-health push. Broadcasting here would
        // double-push and would tempt the next programmatic pauser to add
        // its own call; the transition subscriber is the single seam.
    }
}

/// Build the wire reply from ONE pause snapshot.
///
/// Every field here describes the same pause episode or none at all. Reading
/// them through four separate accessors instead would let a concurrent
/// pause/resume land between two of them and produce a reply that describes
/// no state the engine was ever actually in — e.g. `paused: false` carrying
/// the previous episode's `reviews_exempt`, which is exactly the stale-scope
/// report this refactor exists to make impossible.
fn dispatch_state_result(pause: Option<boss_execution_contracts::DispatchPause>) -> FrontendEvent {
    FrontendEvent::DispatchStateResult {
        paused: pause.is_some(),
        paused_since_epoch_s: pause.as_ref().map(|p| p.since_epoch_s),
        reviews_exempt: pause.as_ref().is_some_and(|p| !p.reviews_held()),
        reason: pause.as_ref().map(|p| p.reason.clone()),
        scope: pause.as_ref().map(|p| p.scope),
        origin: pause.as_ref().map(|p| p.origin.as_metadata_str().to_owned()),
    }
}

pub(super) async fn handle_get_dispatch_state(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetDispatchState = req else {
        unreachable!()
    };
    let pause = server_state.execution_coordinator.dispatch_pause();
    send_response(&sink, &request_id, dispatch_state_result(pause));
}

pub(super) async fn handle_set_automation_paused(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetAutomationPaused { paused, reason } = req else {
        unreachable!()
    };
    {
        let coordinator = &server_state.execution_coordinator;
        let already = coordinator.is_automation_paused();
        if already == paused {
            // Idempotent: no-op but still respond with the current state.
            let paused_since_epoch_s = coordinator.automation_paused_since_epoch_s();
            tracing::debug!(paused, "set_automation_paused: idempotent no-op");
            send_response(
                &sink,
                &request_id,
                FrontendEvent::AutomationStateResult {
                    paused,
                    paused_since_epoch_s,
                    reason: coordinator.automation_paused_reason(),
                },
            );
            return;
        }
        // A pause with no usable reason is rejected outright — see
        // `handle_set_dispatch_paused` for why. Ignored when resuming.
        let pause_reason = if paused {
            match reason.and_then(|r| PauseReason::new(r).ok()) {
                Some(reason) => Some(reason),
                None => {
                    send_work_error(
                        &sink,
                        &request_id,
                        "SetAutomationPaused { paused: true } requires a non-empty `reason`".to_owned(),
                    );
                    return;
                }
            }
        } else {
            None
        };
        let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs() as u64;
        let reason_str = if paused {
            let pause_reason = pause_reason.expect("validated above");
            let reason_str = pause_reason.as_str().to_owned();
            coordinator.pause_automation(now_epoch_s, pause_reason);
            Some(reason_str)
        } else {
            coordinator.resume_automation();
            None
        };
        let db_result = if paused {
            work_db
                .set_metadata(METADATA_KEY_AUTOMATION_PAUSED, "1")
                .and_then(|()| work_db.set_metadata(METADATA_KEY_AUTOMATION_PAUSED_SINCE, &now_epoch_s.to_string()))
                .and_then(|()| {
                    work_db.set_metadata(
                        METADATA_KEY_AUTOMATION_PAUSE_REASON,
                        reason_str.as_deref().unwrap_or_default(),
                    )
                })
        } else {
            work_db
                .set_metadata(METADATA_KEY_AUTOMATION_PAUSED, "0")
                .and_then(|()| work_db.set_metadata(METADATA_KEY_AUTOMATION_PAUSED_SINCE, "0"))
                .and_then(|()| work_db.set_metadata(METADATA_KEY_AUTOMATION_PAUSE_REASON, ""))
        };
        if let Err(err) = db_result {
            tracing::warn!(
                paused,
                ?err,
                "automation_pause: failed to persist to state.db — state is \
                 applied in-memory but will revert on engine restart",
            );
        }
        // Both transitions publish to the automation scheduler's subscription,
        // which now consults this flag before evaluating anything. Pausing
        // lets it drop straight into its idle sleep instead of finishing out
        // the current interval.
        //
        // Resuming is the load-bearing one: a paused scheduler sleeps up to
        // AUTOMATION_SCHEDULER_MAX_SLEEP_SECS (one hour), so without this
        // publish `bossctl automation resume` would appear to do nothing for
        // up to an hour. `coordinator.kick()` alone is not enough — that
        // wakes the execution dispatcher, which is a different loop.
        server_state
            .event_bus
            .publish(boss_event_bus::Event::AutomationMutation);
        if paused {
            tracing::info!(
                reason = reason_str.as_deref().unwrap_or_default(),
                "automation: globally paused (operator) — the scheduler stops evaluating \
                 occurrences, new triage passes and automation-pool spawns are held; \
                 already-running automation workers finish normally",
            );
        } else {
            // Re-kick the scheduler so anything that queued while paused is
            // drained immediately without waiting for the next external event.
            coordinator.kick();
            tracing::info!("automation: resumed — automation scheduler and execution dispatcher both kicked",);
        }
        let paused_since_epoch_s = coordinator.automation_paused_since_epoch_s();
        send_response(
            &sink,
            &request_id,
            FrontendEvent::AutomationStateResult {
                paused,
                paused_since_epoch_s,
                reason: coordinator.automation_paused_reason(),
            },
        );
        // No broadcast here for the same reason as
        // `handle_set_dispatch_paused`: `coordinator.pause_automation` /
        // `resume_automation` above notified the transition, and the
        // pause-state broadcaster turns that into the health push.
    }
}

pub(super) async fn handle_get_automation_state(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetAutomationState = req else {
        unreachable!()
    };
    {
        let coordinator = &server_state.execution_coordinator;
        let paused = coordinator.is_automation_paused();
        let paused_since_epoch_s = coordinator.automation_paused_since_epoch_s();
        send_response(
            &sink,
            &request_id,
            FrontendEvent::AutomationStateResult {
                paused,
                paused_since_epoch_s,
                reason: coordinator.automation_paused_reason(),
            },
        );
    }
}

fn should_recover_coordinator_after_driver_change(server_state: &ServerState) -> bool {
    if server_state.coordinator_chat_failure_reason().is_none() {
        return false;
    }
    match server_state.work_db.coordinator_tmux_record().ok().flatten() {
        None => true,
        Some(record) => record.spawn_state == "intended",
    }
}

fn should_recover_terminal_after_disabling_chat(server_state: &ServerState) -> bool {
    if server_state.coordinator_chat_failure_reason().is_none() {
        return false;
    }
    let attached = server_state
        .coordinator
        .attached_spawn_token
        .lock()
        .expect("coordinator attached token mutex poisoned")
        .clone();
    let attached_matches_chat_record = match (attached, server_state.work_db.coordinator_tmux_record().ok().flatten()) {
        (Some(token), Some(record)) => {
            token == record.spawn_token && record.backend == boss_protocol::CoordinatorBackend::Chat
        }
        _ => false,
    };
    !attached_matches_chat_record
}

#[cfg(test)]
#[path = "merge_reconciliation_flag_tests.rs"]
mod merge_reconciliation_flag_tests;

#[cfg(test)]
mod coordinator_chat_fallback_tests {
    use super::super::tests::test_server_state;
    use super::*;
    use boss_protocol::{CoordinatorBackend, CoordinatorChatAuthState};

    #[tokio::test]
    async fn recover_terminal_triggers_for_cold_start_and_stale_tokens_but_not_matching_chat_session() {
        let (state, _dir) = test_server_state();
        assert!(!should_recover_terminal_after_disabling_chat(&state));

        state
            .record_coordinator_chat_failure("adapter missing".to_owned(), CoordinatorChatAuthState::Unknown)
            .await;
        // Cold-start failure: no attached token yet.
        assert!(should_recover_terminal_after_disabling_chat(&state));

        // Failed terminal -> chat reset: attached token is the old terminal session while
        // the DB holds the failed chat intent token.
        *state.coordinator.attached_spawn_token.lock().unwrap() = Some("tok-terminal".to_owned());
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_backend(
                "boss-coordinator",
                "tok-chat-intent",
                "opus",
                None,
                CoordinatorBackend::Chat,
                (None, None, None),
            )
            .unwrap();
        assert!(should_recover_terminal_after_disabling_chat(&state));

        // Attached token matches the current chat record: the app confirms replacement
        // explicitly via RecreateCoordinator without racing attach recovery.
        *state.coordinator.attached_spawn_token.lock().unwrap() = Some("tok-chat-intent".to_owned());
        assert!(!should_recover_terminal_after_disabling_chat(&state));

        // Supervisor rotated the DB record after a failed retry: attached token is now
        // stale, so disabling the flag recovers directly.
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_backend(
                "boss-coordinator",
                "tok-chat-retry-2",
                "opus",
                None,
                CoordinatorBackend::Chat,
                (None, None, None),
            )
            .unwrap();
        assert!(should_recover_terminal_after_disabling_chat(&state));
    }
}

/// Background observations feed the same transactional admission path as client refreshes.
pub(super) async fn sample_driver_quota(
    server_state: &Arc<ServerState>,
    quota: &boss_engine_driver_quota::QuotaCache,
) -> usize {
    let items = quota.sample_token_free().await;
    apply_quota_availability(server_state, &quota.cached_snapshot());
    server_state.publish_driver_availability_if_changed().await;
    items
}

#[cfg(test)]
mod credit_sampler_tests {
    use super::*;
    use boss_engine_driver_quota::{DriverQuotaProbe, QuotaCache};
    use boss_protocol::{DriverCreditState, DriverQuotaOutcome, DriverQuotaReading};

    struct CreditProbe;
    #[async_trait::async_trait]
    impl DriverQuotaProbe for CreditProbe {
        fn driver(&self) -> &'static str {
            "agy"
        }
        fn spends_model_tokens(&self) -> bool {
            false
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            let mut reading = DriverQuotaReading::from_windows(
                vec![
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("gemini-weekly")
                        .label("Weekly")
                        .applies_to_dispatch(true)
                        .used_percent(100.0)
                        .window(boss_protocol::DriverQuotaWindow::Weekly)
                        .resets_at_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs() + 271020)
                        .source("fixture")
                        .build(),
                ],
                0,
            );
            reading.credits = Some(DriverCreditState {
                codex: None,
                enabled: Some(true),
                remaining_credits: Some(20000),
                claude: None,
            });
            DriverQuotaOutcome::Reading(reading)
        }
    }

    #[tokio::test]
    async fn background_credit_sample_readmits_parked_execution_without_client_request() {
        use boss_work_db::test_support::{create_ready_chore_execution, create_test_chore, create_test_product};
        let (state, _dir) = super::super::tests::test_server_state_with_fakes();
        // The sample wakes dispatch; keep the recovered row ready for inspection
        // instead of racing the fake runner's claim of the execution.
        state.execution_coordinator.pause_dispatch(
            1_700_000_000,
            boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
            boss_protocol::PauseReason::new("test: inspect quota readmission before dispatch").unwrap(),
        );
        let db = &state.work_db;
        let product = create_test_product(db);
        let task = create_test_chore(db, &product.id, "background credit recovery");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='agy' WHERE id=?1", [&task.id])
            .unwrap();
        let execution = create_ready_chore_execution(db, &task.id);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_driver_exhaustion(
            "agy",
            "old-worker",
            &boss_engine_driver::ProviderLimitSignal {
                provider_message: "HTTP 429 quota exhausted".into(),
                reset_epoch_s: Some(now + 271020),
                kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
                retry_after_secs: None,
            },
            now - 1,
        )
        .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            boss_work_db::DispatchClaimOutcome::Rejected
        );
        let quota = QuotaCache::new(vec![Arc::new(CreditProbe)]);
        assert_eq!(sample_driver_quota(&state, &quota).await, 1);
        assert_eq!(db.get_execution(&execution.id).unwrap().dispatch_not_before, None);
        let conditions = super::super::conditions::build_current_conditions(&state);
        assert!(
            conditions
                .iter()
                .any(|c| c.kind == boss_protocol::ConditionKind::DriverCreditState
                    && c.evidence.contains("Running on AI credits"))
        );
        assert!(
            !conditions
                .iter()
                .any(|c| c.kind == boss_protocol::ConditionKind::DriverQuotaExhausted)
        );
        assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == execution.id));
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .all(|b| b.driver != "agy")
        );
    }
}

#[cfg(test)]
mod github_traffic_pause_tests {
    use super::super::tests::{make_session_sink, test_server_state};
    use super::*;
    use boss_protocol::{
        ConditionKind, ConditionScope, CreateChoreInput, CreateProductInput, GITHUB_TRAFFIC_PAUSED_ISSUE_KIND,
        TOPIC_ENGINE_HEALTH, WorkItemPatch,
    };

    fn make_dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, request_id: &str) -> Dispatch {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("test-caller")
            .request_id(request_id)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    }

    async fn recv_payload(sink: &SessionSink) -> FrontendEvent {
        tokio::time::timeout(std::time::Duration::from_secs(5), sink.next())
            .await
            .expect("timed out waiting for response")
            .expect("sink closed")
            .payload
    }

    #[tokio::test]
    async fn github_api_traffic_flag_controls_gate_health_conditions_and_merge_while_taxonomy_works() {
        let (state, _dir) = test_server_state();
        state
            .feature_flags
            .set(boss_feature_flags::CURRENT_CONDITIONS_FEED_FLAG, true)
            .unwrap();

        let health_sink = make_session_sink();
        state
            .topic_broker
            .register_session("app-health", health_sink.clone())
            .await;
        state
            .topic_broker
            .subscribe("app-health", &[TOPIC_ENGINE_HEALTH.to_owned()])
            .await;

        let rpc_sink = make_session_sink();

        // Pause GitHub traffic via SetFeatureFlag (the RPC behind `bossctl github pause` and Feature Flags UI).
        handle_set_feature_flag(
            make_dispatch(&state, &rpc_sink, "pause-1"),
            FrontendRequest::SetFeatureFlag {
                name: boss_feature_flags::GITHUB_API_TRAFFIC_FLAG.to_owned(),
                enabled: false,
                source: Some("bossctl".to_owned()),
            },
        )
        .await;
        assert!(matches!(
            recv_payload(&rpc_sink).await,
            FrontendEvent::FeatureFlagSet { enabled: false, .. }
        ));
        assert!(state.is_github_traffic_paused());

        // Subscribed app receives an immediate EngineHealthResult carrying `github_traffic_paused`.
        let FrontendEvent::EngineHealthResult { report } = recv_payload(&health_sink).await else {
            panic!("expected broadcast EngineHealthResult");
        };
        assert!(report.is_github_traffic_paused());
        assert!(report.issues.iter().any(|i| i.kind == GITHUB_TRAFFIC_PAUSED_ISSUE_KIND));

        // `GetConditions` reports `github_traffic_paused` on `queue:github`.
        conditions::handle_get_conditions(
            make_dispatch(&state, &rpc_sink, "cond-1"),
            FrontendRequest::GetConditions,
        )
        .await;
        let FrontendEvent::ConditionsResult { enabled, conditions } = recv_payload(&rpc_sink).await else {
            panic!("expected ConditionsResult");
        };
        assert!(enabled);
        assert!(conditions.iter().any(|c| {
            c.kind == ConditionKind::GithubTrafficPaused && c.scope == ConditionScope::Queue("github".to_owned())
        }));

        // Taxonomy CRUD remains usable while GitHub traffic is paused.
        let product = state
            .work_db
            .create_product(
                CreateProductInput::builder()
                    .name("Mono")
                    .description("Monorepo")
                    .repo_remote_url("https://github.com/spinyfin/mono.git")
                    .build(),
            )
            .expect("product creation must succeed while GitHub is paused");
        let chore = state
            .work_db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Test chore")
                    .description("Desc")
                    .autostart(false)
                    .build(),
            )
            .expect("chore creation must succeed while GitHub is paused");
        state
            .work_db
            .update_work_item(
                &chore.id,
                WorkItemPatch {
                    status: Some("in_review".to_owned()),
                    pr_url: Some("https://github.com/spinyfin/mono/pull/99".to_owned()),
                    ..WorkItemPatch::default()
                },
            )
            .unwrap();

        // Pressing Merge while paused returns a clear, non-generic paused message.
        review::handle_merge_when_ready(
            make_dispatch(&state, &rpc_sink, "merge-1"),
            FrontendRequest::MergeWhenReady {
                work_item_id: chore.id.clone(),
                confirmed_revisions: vec![],
            },
        )
        .await;
        match recv_payload(&rpc_sink).await {
            FrontendEvent::WorkError { message } => {
                assert_eq!(message, merge_when_ready::GITHUB_PAUSED_MERGE_MESSAGE);
            }
            other => panic!("expected paused Merge refusal, got {other:?}"),
        }

        // Resume via UnsetFeatureFlag (the RPC behind `bossctl github resume`).
        handle_unset_feature_flag(
            make_dispatch(&state, &rpc_sink, "resume-1"),
            FrontendRequest::UnsetFeatureFlag {
                name: boss_feature_flags::GITHUB_API_TRAFFIC_FLAG.to_owned(),
                source: Some("bossctl".to_owned()),
            },
        )
        .await;
        assert!(matches!(
            recv_payload(&rpc_sink).await,
            FrontendEvent::FeatureFlagSet { enabled: true, .. }
        ));
        assert!(!state.is_github_traffic_paused());

        let FrontendEvent::EngineHealthResult { report: resumed_report } = recv_payload(&health_sink).await else {
            panic!("expected resumed EngineHealthResult");
        };
        assert!(!resumed_report.is_github_traffic_paused());

        conditions::handle_get_conditions(
            make_dispatch(&state, &rpc_sink, "cond-2"),
            FrontendRequest::GetConditions,
        )
        .await;
        let FrontendEvent::ConditionsResult {
            conditions: resumed_conditions,
            ..
        } = recv_payload(&rpc_sink).await
        else {
            panic!("expected resumed ConditionsResult");
        };
        assert!(
            resumed_conditions
                .iter()
                .all(|c| c.kind != ConditionKind::GithubTrafficPaused)
        );
    }
}
