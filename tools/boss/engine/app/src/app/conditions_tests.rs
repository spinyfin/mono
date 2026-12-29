use super::*;
use boss_engine_runtime::pre_start_streak::StreakKey;
use boss_protocol::{CreateChoreInput, DriverQuotaEntry, DriverQuotaReading, DriverQuotaWindow, ExecutionKind};
use boss_work_db::CiFailureClassificationInsertInput;
use boss_work_db::WorkDbTestCreators;

#[tokio::test]
async fn fleet_infrastructure_registry_requires_an_endpoint_outage_with_waiting_work() {
    let (state, _dir) = super::super::tests::test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        &state.work_db,
        "fleet",
        Some("https://github.com/example/repo"),
    );
    let chore = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Waiting build")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let observation = boss_work_db::NetworkObservation::builder()
        .work_item_id(&chore.id)
        .execution_id("fixture_execution")
        .host_id("local")
        .endpoint("https://executor.example")
        .failure_class("remote_execution")
        .failure_excerpt("Worker text must not enter fleet evidence")
        .evidence("Endpoint TCP connection failed; reference endpoint reachable")
        .now(100)
        .build();
    state
        .work_db
        .hold_for_network(&observation, boss_work_db::NetworkVerdict::HostNetworkDegraded)
        .unwrap();
    assert!(
        build_registry_conditions(&state)
            .unwrap()
            .iter()
            .all(|c| c.kind != ConditionKind::InfrastructureUnreachable)
    );
    state
        .work_db
        .hold_for_network(&observation, boss_work_db::NetworkVerdict::EndpointOutage)
        .unwrap();
    let conditions = build_registry_conditions(&state).unwrap();
    let outage = conditions
        .iter()
        .find(|c| c.kind == ConditionKind::InfrastructureUnreachable)
        .unwrap();
    assert_eq!(outage.since_epoch_s, 100);
    assert!(
        matches!(&outage.fleet_evidence, Some(boss_protocol::FleetConditionEvidence::InfrastructureUnreachable { waiting_items: 1, endpoint, .. }) if endpoint == "https://executor.example")
    );
    assert!(!serde_json::to_string(outage).unwrap().contains("Worker text"));
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE progression_network_items SET active = 0 WHERE work_item_id = ?1",
            [&chore.id],
        )
        .unwrap();
    assert!(
        build_registry_conditions(&state)
            .unwrap()
            .iter()
            .all(|c| c.kind != ConditionKind::InfrastructureUnreachable)
    );
}

#[tokio::test]
async fn fleet_merge_stall_registry_preserves_typed_evidence_and_clears() {
    let (state, _dir) = super::super::tests::test_server_state();
    state
        .merge_detection_stall
        .send_replace(Some(boss_engine_merge_poller::DetectionStall {
            consecutive_abandoned: 3,
            first_abandoned_epoch_s: 100,
            latest_abandoned_epoch_s: 1000,
            budget: std::time::Duration::from_secs(180),
            timings: boss_engine_merge_poller::PassTimings {
                interrupted: false,
                total: std::time::Duration::from_secs(180),
                phases: Vec::new(),
                in_flight: None,
                probe_work: Default::default(),
                ci_stall: Default::default(),
            },
        }));
    let conditions = build_registry_conditions(&state).unwrap();
    let stall = conditions
        .iter()
        .find(|c| c.kind == ConditionKind::MergeDetectionStalled)
        .unwrap();
    assert_eq!(stall.since_epoch_s, 100);
    assert!(matches!(
        stall.fleet_evidence,
        Some(boss_protocol::FleetConditionEvidence::MergeDetectionStalled {
            consecutive_abandoned: 3,
            ..
        })
    ));
    state.feature_flags.set(CURRENT_CONDITIONS_FEED_FLAG, false).unwrap();
    assert!(build_current_conditions(&state).is_empty());
    assert!(
        build_registry_conditions(&state)
            .unwrap()
            .iter()
            .any(|c| c.kind == ConditionKind::MergeDetectionStalled)
    );
    state.merge_detection_stall.send_replace(None);
    assert!(
        build_registry_conditions(&state)
            .unwrap()
            .iter()
            .all(|c| c.kind != ConditionKind::MergeDetectionStalled)
    );
}

#[tokio::test]
async fn fleet_episode_sweep_does_not_repopulate_display_since_while_feed_is_off() {
    let (state, _dir) = super::super::tests::test_server_state();
    state
        .work_db
        .record_driver_cli_admission("claude", Some("version mismatch"))
        .unwrap();
    state
        .merge_detection_stall
        .send_replace(Some(boss_engine_merge_poller::DetectionStall {
            consecutive_abandoned: 3,
            first_abandoned_epoch_s: 100,
            latest_abandoned_epoch_s: 1000,
            budget: std::time::Duration::from_secs(180),
            timings: boss_engine_merge_poller::PassTimings {
                interrupted: false,
                total: std::time::Duration::from_secs(180),
                phases: Vec::new(),
                in_flight: None,
                probe_work: Default::default(),
                ci_stall: Default::default(),
            },
        }));

    let live = build_current_conditions(&state);
    assert!(live.iter().any(|c| c.kind == ConditionKind::DriverCliAdmissionRefused));
    assert!(live.iter().any(|c| c.kind == ConditionKind::MergeDetectionStalled));
    let tracked = state.condition_since_tracker.tracked_kinds();
    assert!(tracked.contains(&ConditionKind::DriverCliAdmissionRefused));
    assert!(tracked.contains(&ConditionKind::MergeDetectionStalled));

    record_fleet_episodes(&state).unwrap();
    let tracked = state.condition_since_tracker.tracked_kinds();
    assert!(
        tracked.contains(&ConditionKind::DriverCliAdmissionRefused),
        "fleet sweep must leave display keys in place while the feed is on: {tracked:?}"
    );
    assert!(tracked.contains(&ConditionKind::MergeDetectionStalled));

    state.feature_flags.set(CURRENT_CONDITIONS_FEED_FLAG, false).unwrap();
    assert!(build_current_conditions(&state).is_empty());
    let tracked = state.condition_since_tracker.tracked_kinds();
    assert!(!tracked.contains(&ConditionKind::DriverCliAdmissionRefused));
    assert!(tracked.contains(&ConditionKind::MergeDetectionStalled));

    record_fleet_episodes(&state).unwrap();
    let fleet = build_fleet_registry_conditions(&state).unwrap();
    assert!(fleet.iter().all(|c| is_fleet_review_kind(c.kind)));
    assert!(fleet.iter().any(|c| c.kind == ConditionKind::MergeDetectionStalled));
    assert!(fleet.iter().all(|c| c.kind != ConditionKind::DriverCliAdmissionRefused));
    let tracked = state.condition_since_tracker.tracked_kinds();
    assert!(
        !tracked.contains(&ConditionKind::DriverCliAdmissionRefused),
        "fleet sweep must not restore display keys while the feed is off: {tracked:?}"
    );
    assert!(tracked.contains(&ConditionKind::MergeDetectionStalled));

    let registry = build_registry_conditions(&state).unwrap();
    assert!(registry.iter().any(|c| c.kind == ConditionKind::MergeDetectionStalled));
    assert!(
        registry
            .iter()
            .all(|c| c.kind != ConditionKind::DriverCliAdmissionRefused)
    );

    state.merge_detection_stall.send_replace(None);
    record_fleet_episodes(&state).unwrap();
    let tracked = state.condition_since_tracker.tracked_kinds();
    assert!(!tracked.contains(&ConditionKind::MergeDetectionStalled));
    assert!(!tracked.contains(&ConditionKind::DriverCliAdmissionRefused));
}

fn sample_window(id: &str, label: &str, used_percent: f64, resets_at_epoch_s: i64) -> DriverQuotaLimit {
    DriverQuotaLimit::builder()
        .id(id)
        .label(label)
        .applies_to_dispatch(true)
        .used_percent(used_percent)
        .window(DriverQuotaWindow::from_minutes(300))
        .resets_at_epoch_s(resets_at_epoch_s)
        .source("test-probe")
        .build()
}

#[tokio::test]
async fn quota_exhausted_condition_appears_and_expires_when_quota_recovers() {
    let (state, _dir) = super::super::tests::test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let exhausted = DriverQuotaSnapshot {
        entries: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: now - 60,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                vec![sample_window("claude-5h", "Five-hour", 100.0, now + 1800)],
                0,
            )),
        }],
        generated_at_epoch_s: Some(now - 60),
        ..Default::default()
    };
    super::super::engine_meta::apply_quota_availability(&state, &exhausted);

    let conditions = build_current_conditions(&state);
    assert_eq!(conditions.len(), 1);
    assert_eq!(conditions[0].kind, ConditionKind::DriverQuotaExhausted);
    assert_eq!(conditions[0].scope, ConditionScope::Driver("claude".into()));
    assert!(conditions[0].evidence.contains("Five-hour quota exhausted"));
    assert!(
        conditions[0]
            .recommended_handling
            .contains("No allocated driver is available")
    );

    // With another driver allocated in the split, recommended handling notes rerouting.
    state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit::new(0, 50, 50, 0))
        .unwrap();
    let rerouted = build_current_conditions(&state);
    assert_eq!(rerouted.len(), 1);
    assert!(
        rerouted[0]
            .recommended_handling
            .contains("routes allocated work around")
    );

    let recovered = DriverQuotaSnapshot {
        entries: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: now,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                vec![sample_window("claude-5h", "Five-hour", 12.0, now + 18000)],
                0,
            )),
        }],
        generated_at_epoch_s: Some(now),
        ..Default::default()
    };
    super::super::engine_meta::apply_quota_availability(&state, &recovered);
    assert!(build_current_conditions(&state).is_empty());
}

#[test]
fn quota_near_limit_and_credential_conditions_retain_since_and_expire() {
    let tracker = ConditionSinceTracker::default();
    let empty_map = BTreeMap::new();
    let t0 = 1_796_590_000;

    let snap1 = DriverQuotaSnapshot {
        entries: vec![
            DriverQuotaEntry {
                driver: "claude".into(),
                observed_at_epoch_s: t0,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![sample_window("claude-weekly", "Weekly", 93.5, t0 + 3600)],
                    0,
                )),
            },
            DriverQuotaEntry {
                driver: "codex".into(),
                observed_at_epoch_s: t0,
                outcome: DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::NotAuthenticated,
                    reason: "auth.json missing or expired".into(),
                },
            },
            DriverQuotaEntry {
                driver: "agy-3p".into(),
                observed_at_epoch_s: t0,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![sample_window("3p-5h", "5h", 91.0, t0 + 3600)],
                    0,
                )),
            },
        ],
        generated_at_epoch_s: Some(t0),
        ..Default::default()
    };
    let first = aggregate_conditions(
        ConditionInputs {
            claude_credit_aware: true,
            codex_credit_aware: true,
            agy_credit_aware: true,
            cli_refusals: &BTreeMap::new(),
            availability: None,
            exhaustion_entries: &empty_map,
            quota_snapshot: &snap1,
            spawn_streaks: &[],
            active_ci_infra: &[],
            ci_stall: None,
            bedrock_throttle: None,
        },
        &tracker,
        t0 + 10,
    );
    assert_eq!(first.len(), 5);
    let cred = first
        .iter()
        .find(|c| c.kind == ConditionKind::DriverCredentialFailure)
        .expect("credential condition");
    assert_eq!(cred.scope, ConditionScope::Driver("codex".into()));
    assert_eq!(cred.since_epoch_s, t0);
    assert!(cred.evidence.contains("observation 10s ago"));
    let near = first
        .iter()
        .find(|c| c.kind == ConditionKind::DriverQuotaNearLimit && c.scope == ConditionScope::Driver("claude".into()))
        .expect("claude near-limit condition");
    assert_eq!(near.since_epoch_s, t0);
    assert!(near.evidence.contains("93.5% used"));
    assert!(near.evidence.contains("observation 10s ago"));
    let agy_3p_near = first
        .iter()
        .find(|c| c.kind == ConditionKind::DriverQuotaNearLimit && c.scope == ConditionScope::Driver("agy-3p".into()))
        .expect("cached agy-3p near-limit condition");
    assert_eq!(agy_3p_near.since_epoch_s, t0);
    assert!(agy_3p_near.evidence.contains("91.0% used"));

    let later = aggregate_conditions(
        ConditionInputs {
            claude_credit_aware: true,
            codex_credit_aware: true,
            agy_credit_aware: true,
            cli_refusals: &BTreeMap::new(),
            availability: None,
            exhaustion_entries: &empty_map,
            quota_snapshot: &snap1,
            spawn_streaks: &[],
            active_ci_infra: &[],
            ci_stall: None,
            bedrock_throttle: None,
        },
        &tracker,
        t0 + 15,
    );
    assert_ne!(first[0].evidence, later[0].evidence);
    let availability = boss_work_db::DriverAvailability::builder()
        .configured(DriverTrafficSplit::default())
        .build();
    use super::super::driver_availability::AvailabilityFingerprint;
    assert_eq!(
        AvailabilityFingerprint::of(&availability, &first, Vec::new(), t0 + 10),
        AvailabilityFingerprint::of(&availability, &later, Vec::new(), t0 + 15)
    );

    let mut updated = later.clone();
    updated[0].last_seen_epoch_s += 1;
    assert_ne!(
        AvailabilityFingerprint::of(&availability, &first, Vec::new(), t0 + 10),
        AvailabilityFingerprint::of(&availability, &updated, Vec::new(), t0 + 15)
    );
    updated[0].kind = ConditionKind::CiInfrastructureFailure;
    let before_decision = AvailabilityFingerprint::of(&availability, &updated, Vec::new(), t0 + 15);
    updated[0].evidence.push_str("; decisions: job: fallback_retry_failed");
    assert_ne!(
        before_decision,
        AvailabilityFingerprint::of(&availability, &updated, Vec::new(), t0 + 15)
    );

    // Next refresh keeps `since_epoch_s` at t0 while advancing `last_seen_epoch_s`.
    let snap2 = DriverQuotaSnapshot {
        entries: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: t0 + 300,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                vec![sample_window("claude-weekly", "Weekly", 96.0, t0 + 3600)],
                0,
            )),
        }],
        generated_at_epoch_s: Some(t0 + 300),
        ..Default::default()
    };
    let second = aggregate_conditions(
        ConditionInputs {
            claude_credit_aware: true,
            codex_credit_aware: true,
            agy_credit_aware: true,
            cli_refusals: &BTreeMap::new(),
            availability: None,
            exhaustion_entries: &empty_map,
            quota_snapshot: &snap2,
            spawn_streaks: &[],
            active_ci_infra: &[],
            ci_stall: None,
            bedrock_throttle: None,
        },
        &tracker,
        t0 + 305,
    );
    assert_eq!(second.len(), 1, "no credit read, so only the near-limit warning");
    let near = second
        .iter()
        .find(|c| c.kind == ConditionKind::DriverQuotaNearLimit)
        .unwrap();
    assert_eq!(near.since_epoch_s, t0);
    assert_eq!(near.last_seen_epoch_s, t0 + 300);

    // Once the window reset instant passes, the near-limit condition expires.
    let after_reset = aggregate_conditions(
        ConditionInputs {
            claude_credit_aware: true,
            codex_credit_aware: true,
            agy_credit_aware: true,
            cli_refusals: &BTreeMap::new(),
            availability: None,
            exhaustion_entries: &empty_map,
            quota_snapshot: &snap2,
            spawn_streaks: &[],
            active_ci_infra: &[],
            ci_stall: None,
            bedrock_throttle: None,
        },
        &tracker,
        t0 + 3601,
    );
    assert!(after_reset.is_empty());
}

#[tokio::test]
async fn spawn_failure_streak_and_auth_streak_appear_and_expire_on_success() {
    let (state, _dir) = super::super::tests::test_server_state();
    let tracker = state.execution_coordinator.pre_start_streaks();
    let codex_guide = StreakKey::for_execution(Some("codex"), &ExecutionKind::PrReviewGuide);
    let grok_impl = StreakKey::for_execution(Some("grok"), &ExecutionKind::TaskImplementation);

    tracker.record_failure(codex_guide.clone(), "exec_1", "hook-trust gate refused spawn", 100);
    assert!(
        build_current_conditions(&state).is_empty(),
        "single failure below threshold"
    );

    tracker.record_failure(codex_guide.clone(), "exec_2", "hook-trust gate refused spawn", 160);
    tracker.record_failure(grok_impl.clone(), "exec_3", "401 Unauthorized: invalid api key", 170);
    tracker.record_failure(grok_impl.clone(), "exec_4", "401 Unauthorized: invalid api key", 190);

    let conditions = build_current_conditions(&state);
    assert_eq!(conditions.len(), 2);
    let auth = conditions
        .iter()
        .find(|c| c.kind == ConditionKind::DriverCredentialFailure)
        .expect("auth-classified streak");
    assert_eq!(auth.scope, ConditionScope::Driver("grok".into()));
    assert_eq!(auth.since_epoch_s, 170);
    assert_eq!(auth.last_seen_epoch_s, 190);

    let spawn = conditions
        .iter()
        .find(|c| c.kind == ConditionKind::DriverSpawnFailureStreak)
        .expect("non-auth spawn streak");
    assert_eq!(spawn.scope, ConditionScope::Driver("codex".into()));
    assert_eq!(spawn.since_epoch_s, 100);
    assert_eq!(spawn.last_seen_epoch_s, 160);

    tracker.record_success(&codex_guide);
    tracker.record_success(&grok_impl);
    assert!(build_current_conditions(&state).is_empty());
}

#[tokio::test]
async fn ci_infra_condition_aggregates_by_host_and_honours_kill_switch_flag() {
    let (state, _dir) = super::super::tests::test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        &state.work_db,
        "mono",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let chore_a = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("First PR")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let chore_b = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Second PR")
                .autostart(false)
                .build(),
        )
        .unwrap();
    for (id, pr_num) in [(&chore_a.id, 4310), (&chore_b.id, 4312)] {
        state
            .work_db
            .update_work_item(
                id,
                boss_protocol::WorkItemPatch {
                    status: Some("in_review".into()),
                    pr_url: Some(format!("https://github.com/spinyfin/mono/pull/{pr_num}")),
                    ..Default::default()
                },
            )
            .unwrap();
        state
            .work_db
            .record_ci_failure_classification(
                CiFailureClassificationInsertInput::builder()
                    .product_id(&product.id)
                    .work_item_id(id)
                    .pr_url(format!("https://github.com/spinyfin/mono/pull/{pr_num}"))
                    .head_sha("sha_live")
                    .check_name("buildkite/mono/bazel-build-test")
                    .job_id(format!("job_{pr_num}"))
                    .host("rascal")
                    .verdict("infra")
                    .decision("retried")
                    .matched_signature("disk_full")
                    .signal_label("disk full")
                    .log_excerpt("No space left on device")
                    .build(),
            )
            .unwrap();
    }

    let report = build_engine_health_report(&state);
    assert_eq!(
        report.conditions.len(),
        1,
        "both PRs on rascal aggregate into one host condition"
    );
    assert!(report.conditions_enabled);
    let cond = &report.conditions[0];
    assert_eq!(cond.kind, ConditionKind::CiInfrastructureFailure);
    assert_eq!(cond.scope, ConditionScope::Host("rascal".into()));
    assert!(cond.evidence.contains("2 open PR(s)"));
    assert!(cond.evidence.contains("No space left on device"));
    assert!(cond.recommended_handling.contains("do not escalate"));

    for decision in ["fallback_retry_failed", "fallback_retry_limit"] {
        state
            .work_db
            .update_ci_failure_classification(
                &chore_a.id,
                "sha_live",
                "job_4310",
                boss_work_db::CiFailureClassificationPatch {
                    decision: Some(decision.into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let conditions = build_current_conditions(&state);
        assert_eq!(conditions.len(), 1);
        assert!(conditions[0].evidence.contains(decision));
        assert!(conditions[0].recommended_handling.contains("manual retry is allowed"));
        assert!(conditions[0].recommended_handling.contains("escalate for host repair"));
        assert!(conditions[0].recommended_handling.contains("CI-fix fallback"));
        assert!(!conditions[0].recommended_handling.contains("do not escalate"));
    }

    // Kill switch disables both build_current_conditions and EngineHealthReport.conditions.
    state.feature_flags.set(CURRENT_CONDITIONS_FEED_FLAG, false).unwrap();
    assert!(!conditions_feed_enabled(&state));
    assert!(build_current_conditions(&state).is_empty());
    assert!(build_engine_health_report(&state).conditions.is_empty());
    assert!(!build_engine_health_report(&state).conditions_enabled);

    state.feature_flags.set(CURRENT_CONDITIONS_FEED_FLAG, true).unwrap();
    assert_eq!(build_current_conditions(&state).len(), 1);

    // Archiving both PR chores expires the condition.
    for id in [&chore_a.id, &chore_b.id] {
        state
            .work_db
            .update_work_item(
                id,
                boss_protocol::WorkItemPatch {
                    status: Some("done".into()),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    assert!(build_current_conditions(&state).is_empty());
}

#[tokio::test]
async fn background_confinement_allows_get_conditions_without_active_event() {
    let (state, _dir) = super::super::tests::test_server_state();
    state.set_bg_coordinator_pid(Some(4242));
    assert!(
        state
            .coordinator_denial(
                &PeerClass::BackgroundCoordinator,
                Some(4242),
                &FrontendRequest::GetConditions
            )
            .is_none(),
        "background coordinator must be permitted to read GetConditions at any time"
    );
    assert!(
        state
            .coordinator_denial(&PeerClass::Other, None, &FrontendRequest::GetConditions)
            .is_none(),
        "fallback background classification with unknown peer_pid still allows GetConditions read"
    );
    assert_eq!(
        boss_protocol::request_contract(&FrontendRequest::GetConditions).worker,
        boss_protocol::WorkerAccess::Runtime,
        "worker tier remains denied runtime conditions"
    );
}

#[tokio::test]
async fn auth_refusal_hold_expires_without_suppressing_near_limit() {
    let (state, _dir) = super::super::tests::test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .work_db
        .record_review_driver_refusal_and_park(
            "auth-refusal-test",
            "claude",
            &boss_engine_driver::HardDriverRefusal {
                reason: "HTTP 401 Unauthorized".into(),
                reset_epoch_s: None,
            },
            now,
        )
        .unwrap();
    let active = build_current_conditions(&state);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].kind, ConditionKind::DriverCredentialFailure);
    let availability = state.work_db.driver_availability().unwrap();
    let entries = state.work_db.list_driver_exhaustion().unwrap();
    let snapshot = DriverQuotaSnapshot {
        entries: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: now,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                vec![sample_window("weekly", "Weekly", 95.0, now + 3600)],
                0,
            )),
        }],
        ..Default::default()
    };
    let combined = aggregate_conditions(
        ConditionInputs {
            claude_credit_aware: true,
            codex_credit_aware: true,
            agy_credit_aware: true,
            cli_refusals: &BTreeMap::new(),
            availability: Some(&availability),
            exhaustion_entries: &entries,
            quota_snapshot: &snapshot,
            spawn_streaks: &[],
            active_ci_infra: &[],
            ci_stall: None,
            bedrock_throttle: None,
        },
        &ConditionSinceTracker::default(),
        now,
    );
    assert_eq!(combined.len(), 2);
    assert!(combined.iter().any(|c| c.kind == ConditionKind::DriverQuotaNearLimit));
    assert!(combined.iter().all(|c| c.kind != ConditionKind::DriverQuotaExhausted));
    assert!(state.work_db.clear_driver_refusal("claude").unwrap());
    assert!(build_current_conditions(&state).is_empty());
}

#[test]
fn availability_fingerprint_tracks_quota_health_countdown_buckets() {
    use super::super::driver_availability::AvailabilityFingerprint;

    let t0 = 1_796_590_000;
    let availability = boss_work_db::DriverAvailability::builder()
        .configured(DriverTrafficSplit::default())
        .all_unavailable(true)
        .exclusions(vec!["claude".into()])
        .blocked(vec![
            boss_work_db::ActiveDriverBlock::builder()
                .driver("claude")
                .provider_message("Usage limit reached")
                .until_epoch_s(t0 + 300)
                .probing(false)
                .credentials(false)
                .reset_reported(true)
                .build(),
        ])
        .build();

    // Both timestamps render "in about 5 minutes" in due_phrase.
    assert_eq!(
        AvailabilityFingerprint::of(&availability, &[], Vec::new(), t0),
        AvailabilityFingerprint::of(&availability, &[], Vec::new(), t0 + 20),
    );
    // Crossing into "in about 4 minutes" changes the quota health issue text.
    assert_ne!(
        AvailabilityFingerprint::of(&availability, &[], Vec::new(), t0),
        AvailabilityFingerprint::of(&availability, &[], Vec::new(), t0 + 60),
    );
}

#[test]
fn availability_fingerprint_changes_when_near_limit_window_switches_after_reset() {
    use super::super::driver_availability::AvailabilityFingerprint;

    let tracker = ConditionSinceTracker::default();
    let empty_map = BTreeMap::new();
    let t0 = 1_796_590_000;
    let availability = boss_work_db::DriverAvailability::builder()
        .configured(DriverTrafficSplit::default())
        .build();

    let snapshot = DriverQuotaSnapshot {
        entries: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: t0,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                vec![
                    sample_window("claude-5h", "Five-hour", 95.0, t0 + 600),
                    sample_window("claude-weekly", "Weekly", 92.0, t0 + 3600),
                ],
                0,
            )),
        }],
        generated_at_epoch_s: Some(t0),
        ..Default::default()
    };

    let before_reset_a = aggregate_conditions(
        ConditionInputs {
            claude_credit_aware: true,
            codex_credit_aware: true,
            agy_credit_aware: true,
            cli_refusals: &BTreeMap::new(),
            availability: None,
            exhaustion_entries: &empty_map,
            quota_snapshot: &snapshot,
            spawn_streaks: &[],
            active_ci_infra: &[],
            ci_stall: None,
            bedrock_throttle: None,
        },
        &tracker,
        t0 + 10,
    );
    let before_reset_b = aggregate_conditions(
        ConditionInputs {
            claude_credit_aware: true,
            codex_credit_aware: true,
            agy_credit_aware: true,
            cli_refusals: &BTreeMap::new(),
            availability: None,
            exhaustion_entries: &empty_map,
            quota_snapshot: &snapshot,
            spawn_streaks: &[],
            active_ci_infra: &[],
            ci_stall: None,
            bedrock_throttle: None,
        },
        &tracker,
        t0 + 15,
    );
    assert_eq!(before_reset_a.len(), 1);
    let near = |conditions: &Vec<EngineCondition>| {
        conditions
            .iter()
            .find(|c| c.kind == ConditionKind::DriverQuotaNearLimit)
            .unwrap()
            .clone()
    };
    assert!(near(&before_reset_a).evidence.contains("Five-hour"));
    assert_ne!(near(&before_reset_a).evidence, near(&before_reset_b).evidence);
    assert_eq!(
        AvailabilityFingerprint::of(&availability, &before_reset_a, Vec::new(), t0 + 10),
        AvailabilityFingerprint::of(&availability, &before_reset_b, Vec::new(), t0 + 15),
    );

    // Passing the five-hour reset switches the active window to Weekly on the
    // same cached observation (same kind, scope, since_epoch_s, last_seen_epoch_s).
    let after_first_reset = aggregate_conditions(
        ConditionInputs {
            claude_credit_aware: true,
            codex_credit_aware: true,
            agy_credit_aware: true,
            cli_refusals: &BTreeMap::new(),
            availability: None,
            exhaustion_entries: &empty_map,
            quota_snapshot: &snapshot,
            spawn_streaks: &[],
            active_ci_infra: &[],
            ci_stall: None,
            bedrock_throttle: None,
        },
        &tracker,
        t0 + 601,
    );
    assert_eq!(after_first_reset.len(), 1);
    assert_eq!(near(&after_first_reset).kind, near(&before_reset_a).kind);
    assert_eq!(near(&after_first_reset).scope, near(&before_reset_a).scope);
    assert_eq!(
        near(&after_first_reset).since_epoch_s,
        near(&before_reset_a).since_epoch_s
    );
    assert_eq!(
        near(&after_first_reset).last_seen_epoch_s,
        near(&before_reset_a).last_seen_epoch_s
    );
    assert!(near(&after_first_reset).evidence.contains("Weekly"));
    assert!(near(&after_first_reset).evidence.contains("92.0% used"));
    assert_ne!(
        AvailabilityFingerprint::of(&availability, &before_reset_a, Vec::new(), t0 + 10),
        AvailabilityFingerprint::of(&availability, &after_first_reset, Vec::new(), t0 + 601),
    );
}

#[tokio::test]
async fn cli_admission_condition_preserves_refusal_and_clears_on_recovery() {
    let (state, _dir) = super::super::tests::test_server_state();
    let refusal = "observed kiro-cli 3.8.2; only kiro-cli 3.8.1 / KAS 0.66.145 is admitted";
    state
        .work_db
        .record_driver_cli_admission("claude", Some(refusal))
        .unwrap();
    let conditions = build_current_conditions(&state);
    let condition = conditions
        .iter()
        .find(|c| c.kind == ConditionKind::DriverCliAdmissionRefused)
        .unwrap();
    assert_eq!(condition.scope, ConditionScope::Driver("claude".into()));
    assert_eq!(condition.evidence, refusal);
    assert!(condition.recommended_handling.contains(refusal));
    state.work_db.set_driver_cli_admission_enabled(false).unwrap();
    assert!(
        !build_current_conditions(&state)
            .iter()
            .any(|c| c.kind == ConditionKind::DriverCliAdmissionRefused),
        "a stale refusal must not be reported while admission is off and nothing rechecks it"
    );
    state.work_db.set_driver_cli_admission_enabled(true).unwrap();
    assert!(
        build_current_conditions(&state)
            .iter()
            .any(|c| c.kind == ConditionKind::DriverCliAdmissionRefused)
    );
    state.work_db.record_driver_cli_admission("claude", None).unwrap();
    assert!(
        !build_current_conditions(&state)
            .iter()
            .any(|c| c.kind == ConditionKind::DriverCliAdmissionRefused)
    );
}

#[test]
fn probe_failures_do_not_renew_known_resets() {
    use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    for kind in [
        DriverQuotaFailureKind::Timeout,
        DriverQuotaFailureKind::NotAuthenticated,
        DriverQuotaFailureKind::ProbeFailed,
    ] {
        for reset in [Some(now - 1), Some(now + 3600), None] {
            let db = boss_work_db::WorkDb::open_in_memory().unwrap();
            db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
                .unwrap();
            let observed = now - 300;
            db.record_driver_exhaustion(
                "claude",
                "failed-run",
                &ProviderLimitSignal {
                    kind: ProviderLimitKind::QuotaExhausted,
                    provider_message: "five-hour limit reached".into(),
                    reset_epoch_s: reset,
                    retry_after_secs: None,
                },
                observed,
            )
            .unwrap();
            let snapshot = DriverQuotaSnapshot {
                entries: vec![DriverQuotaEntry {
                    driver: "claude".into(),
                    observed_at_epoch_s: now,
                    outcome: DriverQuotaOutcome::Unavailable {
                        kind,
                        reason: "probe could not run".into(),
                    },
                }],
                ..Default::default()
            };
            db.record_quota_snapshot(&snapshot, now).unwrap();
            let availability = db.driver_availability().unwrap();
            let entries = db.list_driver_exhaustion().unwrap();
            let conditions = aggregate_conditions(
                ConditionInputs {
                    claude_credit_aware: true,
                    codex_credit_aware: true,
                    agy_credit_aware: true,
                    cli_refusals: &BTreeMap::new(),
                    availability: Some(&availability),
                    exhaustion_entries: &entries,
                    quota_snapshot: &snapshot,
                    spawn_streaks: &[],
                    active_ci_infra: &[],
                    ci_stall: None,
                    bedrock_throttle: None,
                },
                &ConditionSinceTracker::default(),
                now,
            );
            let failure = conditions
                .iter()
                .find(|c| c.kind == ConditionKind::DriverQuotaProbeFailure)
                .unwrap();
            assert!(failure.evidence.contains(kind.as_str()));
            assert!(failure.evidence.contains("probe could not run"));
            let held = reset.is_none_or(|reset| reset > now);
            assert_eq!(availability.all_unavailable, held);
            assert_eq!(
                conditions.iter().any(|c| c.kind == ConditionKind::DriverQuotaExhausted),
                held
            );
            assert_eq!(
                entries["claude"].until_epoch_s,
                reset.unwrap_or(observed + boss_work_db::DRIVER_REPROBE_SECS)
            );
            if held {
                assert!(
                    availability
                        .exclusions
                        .iter()
                        .any(|reason| reason.contains("claude excluded:")
                            && reason.contains("quota probe failed")
                            && reason.contains("probe could not run"))
                );
            } else {
                assert_eq!(availability.effective.unwrap().share_for("claude"), Some(100));
            }
        }
    }
}

#[tokio::test]
async fn live_kiro_credit_rate_refusal_is_visible_as_a_driver_condition() {
    let (state, _dir) = super::super::tests::test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let evidence = boss_engine_driver::kiro::credit_rate_limit::MESSAGE;
    state
        .work_db
        .record_live_provider_refusal("kiro", "live-worker", evidence, now + 300, now, true)
        .unwrap();
    let conditions = build_current_conditions(&state);
    let condition = conditions
        .iter()
        .find(|c| c.scope == ConditionScope::Driver("kiro".into()))
        .unwrap();
    assert_eq!(condition.kind, ConditionKind::KiroConcurrencyLimited);
    assert!(condition.evidence.contains(evidence));
    assert!(condition.evidence.contains("limited to"));
    let availability = state.work_db.driver_availability().unwrap();
    assert!(
        availability
            .exclusions
            .iter()
            .all(|line| !line.starts_with("kiro excluded: quota")),
        "{:?}",
        availability.exclusions
    );
    let cap = availability
        .kiro_concurrency
        .expect("Kiro cap after a credit-rate signal");
    assert_eq!(cap.limit, 1);
}

#[tokio::test]
async fn ci_stalled_condition_honours_flag_priority_and_clears_when_signal_drops() {
    use boss_engine_merge_poller::CiStallState;
    use boss_feature_flags::CI_STALL_DETECTION_FLAG;

    let (state, _dir) = super::super::tests::test_server_state();
    assert!(
        !state.feature_flags.is_enabled(CI_STALL_DETECTION_FLAG),
        "ci_stall_detection must ship off"
    );

    let stall = CiStallState {
        waiting_prs: 3,
        since_epoch_s: 1_796_590_000,
        last_seen_epoch_s: 1_796_591_800,
        waiting_pr_urls: vec![
            "https://github.com/spinyfin/mono/pull/101".into(),
            "https://github.com/spinyfin/mono/pull/102".into(),
            "https://github.com/spinyfin/mono/pull/103".into(),
        ],
        auto_retried_prs: 1,
    };
    state.ci_stall.send_replace(Some(stall));

    // With the flag off, the condition is not surfaced on GetConditions or EngineHealthReport.
    assert!(build_current_conditions(&state).is_empty());
    assert!(build_engine_health_report(&state).conditions.is_empty());

    // Turning ci_stall_detection on surfaces CiStalled at priority 0.
    state.feature_flags.set(CI_STALL_DETECTION_FLAG, true).unwrap();
    // Seed a lower-priority condition too to verify CiStalled sorts first.
    state
        .work_db
        .record_driver_cli_admission("claude", Some("version mismatch"))
        .unwrap();
    let conditions = build_current_conditions(&state);
    assert_eq!(conditions.len(), 2);
    assert_eq!(conditions[0].kind, ConditionKind::CiStalled);
    assert_eq!(conditions[0].scope, ConditionScope::Queue("ci".into()));
    assert_eq!(conditions[0].since_epoch_s, 1_796_590_000);
    assert_eq!(conditions[0].last_seen_epoch_s, 1_796_591_800);
    assert!(conditions[0].evidence.contains("3 open PR(s) waiting"));
    assert!(conditions[0].evidence.contains("spinyfin/mono#101"));
    assert!(
        conditions[0]
            .evidence
            .contains("1 waiting PR(s) already had automatic infra retries")
    );
    assert_eq!(conditions[1].kind, ConditionKind::DriverCliAdmissionRefused);

    // Turning ci_stall_detection off withdraws CiStalled immediately without waiting for a poll.
    state.feature_flags.set(CI_STALL_DETECTION_FLAG, false).unwrap();
    let after_flag_off = build_current_conditions(&state);
    assert!(after_flag_off.iter().all(|c| c.kind != ConditionKind::CiStalled));

    // Re-enabling shows it again; clearing the signal withdraws it.
    state.feature_flags.set(CI_STALL_DETECTION_FLAG, true).unwrap();
    assert!(
        build_current_conditions(&state)
            .iter()
            .any(|c| c.kind == ConditionKind::CiStalled)
    );
    state.ci_stall.send_replace(None);
    assert!(
        build_current_conditions(&state)
            .iter()
            .all(|c| c.kind != ConditionKind::CiStalled)
    );
}

#[tokio::test]
async fn claude_credit_condition_replaces_plan_hold_and_rollback_restores_it() {
    use boss_protocol::{ClaudeUsageCredits, DriverCreditState};
    let (state, _dir) = super::super::tests::test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let mut reading =
        DriverQuotaReading::from_windows(vec![sample_window("claude-weekly", "Weekly", 100.0, now + 7200)], 0);
    reading.credits = Some(DriverCreditState {
        codex: None,
        enabled: Some(true),
        remaining_credits: None,
        claude: Some(ClaudeUsageCredits {
            remaining_usd_cents: Some(221005),
            payable: Some(true),
        }),
    });
    let snapshot = DriverQuotaSnapshot {
        entries: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: now,
            outcome: DriverQuotaOutcome::Reading(reading),
        }],
        ..Default::default()
    };
    state.work_db.record_quota_snapshot(&snapshot, now).unwrap();
    for enabled in [true, false, true] {
        state.work_db.set_claude_credit_aware(enabled).unwrap();
        let mut display = snapshot.clone();
        state.work_db.annotate_usage_credit_capacity(&mut display).unwrap();
        let availability = state.work_db.driver_availability().unwrap();
        let conditions = aggregate_conditions(
            ConditionInputs {
                claude_credit_aware: enabled,
                codex_credit_aware: true,
                agy_credit_aware: false,
                cli_refusals: &BTreeMap::new(),
                availability: Some(&availability),
                exhaustion_entries: &state.work_db.list_driver_exhaustion().unwrap(),
                quota_snapshot: &display,
                spawn_streaks: &[],
                active_ci_infra: &[],
                ci_stall: None,
                bedrock_throttle: None,
            },
            &ConditionSinceTracker::default(),
            now,
        );
        assert_eq!(
            conditions.iter().any(|c| c.kind == ConditionKind::DriverQuotaExhausted),
            !enabled
        );
        let credit = conditions
            .iter()
            .find(|c| c.kind == ConditionKind::DriverCreditState)
            .expect("credit observation remains visible with the switch off");
        assert!(credit.evidence.contains("$2210.05 USD monthly headroom remaining"));
        assert_eq!(credit.evidence.contains("Credit-aware dispatch disabled"), !enabled);
    }
}

#[test]
fn availability_fingerprint_detects_bedrock_progress_without_a_limit_change() {
    use super::super::driver_availability::AvailabilityFingerprint;
    let mut availability = boss_work_db::DriverAvailability::builder()
        .configured(DriverTrafficSplit::default())
        .bedrock_concurrency(
            boss_protocol::BedrockConcurrencyLimit::builder()
                .limit(1)
                .max_limit(2)
                .occupancy(1)
                .adaptive_enabled(true)
                .probe_active_secs(0)
                .probe_admitted_requests(0)
                .build(),
        )
        .build();
    let before = AvailabilityFingerprint::of(&availability, &[], Vec::new(), 1000);
    availability.bedrock_concurrency.as_mut().unwrap().probe_active_secs = Some(60);
    let time = AvailabilityFingerprint::of(&availability, &[], Vec::new(), 1060);
    assert_ne!(before, time);
    availability
        .bedrock_concurrency
        .as_mut()
        .unwrap()
        .probe_admitted_requests = Some(10);
    assert_ne!(time, AvailabilityFingerprint::of(&availability, &[], Vec::new(), 1060));
}

#[test]
fn bedrock_budget_emits_near_limit_and_held_conditions_and_clears_when_ok() {
    let now = 1_798_000_000;
    let empty_quota = DriverQuotaSnapshot::default();
    let tracker = ConditionSinceTracker::default();
    let collect = |budget: boss_protocol::BedrockMonthlyBudgetStatus| {
        let availability = boss_work_db::DriverAvailability::builder()
            .configured(DriverTrafficSplit::default())
            .bedrock_budget(budget)
            .build();
        aggregate_conditions(
            ConditionInputs {
                claude_credit_aware: false,
                codex_credit_aware: false,
                agy_credit_aware: false,
                cli_refusals: &BTreeMap::new(),
                availability: Some(&availability),
                exhaustion_entries: &BTreeMap::new(),
                quota_snapshot: &empty_quota,
                spawn_streaks: &[],
                active_ci_infra: &[],
                ci_stall: None,
                bedrock_throttle: None,
            },
            &tracker,
            now,
        )
    };

    let ok = collect(
        boss_protocol::BedrockMonthlyBudgetStatus::builder()
            .month_key("2026-12")
            .limit_usd(200)
            .spent_microusd(10_000_000)
            .state(boss_protocol::BedrockBudgetState::Ok)
            .held(false)
            .resets_at_epoch_s(now + 86_400)
            .build(),
    );
    assert!(ok.is_empty(), "{ok:?}");

    let near = collect(
        boss_protocol::BedrockMonthlyBudgetStatus::builder()
            .month_key("2026-12")
            .limit_usd(200)
            .spent_microusd(185_000_000)
            .state(boss_protocol::BedrockBudgetState::NearLimit)
            .held(false)
            .reason("Bedrock spend is at 92% of the monthly dollar limit ($185.00 / $200.00 estimate at list price, not the AWS bill).")
            .resets_at_epoch_s(now + 86_400)
            .build(),
    );
    assert_eq!(near.len(), 1);
    assert_eq!(near[0].kind, ConditionKind::BedrockBudgetNearLimit);
    assert!(near[0].evidence.contains("estimate at list price, not the AWS bill"));

    let held = collect(
        boss_protocol::BedrockMonthlyBudgetStatus::builder()
            .month_key("2026-12")
            .limit_usd(200)
            .spent_microusd(205_000_000)
            .state(boss_protocol::BedrockBudgetState::LimitReached)
            .held(true)
            .reason(
                "Bedrock monthly dollar limit reached ($205.00 / $200.00 estimate at list price, not the AWS bill).",
            )
            .resets_at_epoch_s(now + 86_400)
            .build(),
    );
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, ConditionKind::BedrockBudgetHeld);
    assert!(held[0].evidence.contains("$205.00 / $200.00"));
    assert!(
        held[0]
            .recommended_handling
            .contains("bossctl dispatch bedrock-budget --set")
    );

    let unavailable = collect(
        boss_protocol::BedrockMonthlyBudgetStatus::builder()
            .month_key("2026-12")
            .limit_usd(200)
            .spend_incomplete(true)
            .state(boss_protocol::BedrockBudgetState::Unavailable)
            .held(true)
            .reason("Bedrock usage capture is off.")
            .resets_at_epoch_s(now + 86_400)
            .build(),
    );
    assert_eq!(unavailable.len(), 1);
    assert_eq!(unavailable[0].kind, ConditionKind::BedrockBudgetHeld);
    assert!(unavailable[0].recommended_handling.contains("fail closed"));
}

#[test]
fn openrouter_budget_emits_near_limit_and_held_conditions_and_clears_when_ok() {
    let now = 1_798_000_000;
    let empty_quota = DriverQuotaSnapshot::default();
    let tracker = ConditionSinceTracker::default();
    let collect = |budget: boss_protocol::OpenRouterWeeklyBudgetStatus| {
        let availability = boss_work_db::DriverAvailability::builder()
            .configured(DriverTrafficSplit::default())
            .openrouter_budget(budget)
            .build();
        aggregate_conditions(
            ConditionInputs {
                claude_credit_aware: false,
                codex_credit_aware: false,
                agy_credit_aware: false,
                cli_refusals: &BTreeMap::new(),
                availability: Some(&availability),
                exhaustion_entries: &BTreeMap::new(),
                quota_snapshot: &empty_quota,
                spawn_streaks: &[],
                active_ci_infra: &[],
                ci_stall: None,
                bedrock_throttle: None,
            },
            &tracker,
            now,
        )
    };

    let ok = collect(
        boss_protocol::OpenRouterWeeklyBudgetStatus::builder()
            .week_key("2026-12-28")
            .limit_usd(10)
            .spent_microusd(1_000_000)
            .reported_microusd(1_000_000)
            .estimated_microusd(0)
            .state(boss_protocol::OpenRouterBudgetState::Ok)
            .held(false)
            .resets_at_epoch_s(now + 86_400)
            .build(),
    );
    assert!(ok.is_empty(), "{ok:?}");

    let near = collect(
        boss_protocol::OpenRouterWeeklyBudgetStatus::builder()
            .week_key("2026-12-28")
            .limit_usd(10)
            .spent_microusd(9_500_000)
            .reported_microusd(9_500_000)
            .estimated_microusd(0)
            .state(boss_protocol::OpenRouterBudgetState::NearLimit)
            .held(false)
            .reason("OpenRouter spend is at 95% of the weekly dollar limit.")
            .resets_at_epoch_s(now + 86_400)
            .build(),
    );
    assert_eq!(near.len(), 1);
    assert_eq!(near[0].kind, ConditionKind::OpenRouterBudgetNearLimit);
    assert!(near[0].recommended_handling.contains("openrouter-budget --set"));

    let held = collect(
        boss_protocol::OpenRouterWeeklyBudgetStatus::builder()
            .week_key("2026-12-28")
            .limit_usd(10)
            .spent_microusd(10_000_000)
            .reported_microusd(10_000_000)
            .estimated_microusd(0)
            .state(boss_protocol::OpenRouterBudgetState::LimitReached)
            .held(true)
            .reason("OpenRouter weekly dollar limit reached.")
            .resets_at_epoch_s(now + 86_400)
            .build(),
    );
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, ConditionKind::OpenRouterBudgetHeld);
    assert!(held[0].recommended_handling.contains("Monday 00:00"));

    let unavailable = collect(
        boss_protocol::OpenRouterWeeklyBudgetStatus::builder()
            .week_key("2026-12-28")
            .limit_usd(10)
            .spend_incomplete(true)
            .state(boss_protocol::OpenRouterBudgetState::Unavailable)
            .held(true)
            .reason("Cannot establish OpenRouter weekly spend.")
            .resets_at_epoch_s(now + 86_400)
            .build(),
    );
    assert_eq!(unavailable.len(), 1);
    assert_eq!(unavailable[0].kind, ConditionKind::OpenRouterBudgetHeld);
    assert!(unavailable[0].recommended_handling.contains("fail closed"));
}
