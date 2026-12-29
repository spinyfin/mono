use super::super::*;
use boss_engine_runtime::test_support::create_test_product_with_repo;
use boss_engine_runtime::test_support::request_manual_execution;
use boss_protocol::CreateChoreInput;
use boss_work_db::DispatchClaimOutcome;
use boss_work_db::WorkDbTestCreators;

#[test]
fn credential_banner_requires_sign_in_and_clears_only_after_probe_recovery() {
    let (state, _dir) = test_server_state();
    boss_work_db::test_support::record_driver_credential_failure(
        &state.work_db,
        &boss_work_db::DriverCredentialsUnavailable::new("agy", "CLI requested sign-in"),
    )
    .unwrap();
    let issues = state.quota_health_issues();
    let issue = issues
        .iter()
        .find(|issue| issue.kind == "driver_credentials_unavailable")
        .unwrap();
    assert!(issue.title.contains("sign in on the host"));
    assert!(issue.body.contains("automatically after a successful probe"));
    let generation = state.work_db.driver_credential_failures().unwrap()["agy"]
        .generation
        .clone();
    state
        .work_db
        .clear_driver_credential_failure("agy", &generation)
        .unwrap();
    assert!(
        state
            .quota_health_issues()
            .iter()
            .all(|issue| issue.kind != "driver_credentials_unavailable")
    );
}

#[tokio::test]
async fn fresh_quota_windows_update_routing_and_publish_one_shared_notice() {
    let (state, _dir) = test_server_state();
    let subscriber = make_session_sink();
    state
        .topic_broker
        .register_session("quota-reader", subscriber.clone())
        .await;
    state
        .topic_broker
        .subscribe("quota-reader", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let split = boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50);
    state.work_db.set_driver_traffic_split(split).unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let snapshot = boss_protocol::DriverQuotaSnapshot {
        entries: vec![boss_protocol::DriverQuotaEntry {
            driver: "agy".into(),
            observed_at_epoch_s: now,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                vec![
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("gemini-5h")
                        .label("Five-hour")
                        .model_group("Gemini Models")
                        .applies_to_dispatch(true)
                        .used_percent(100.0)
                        .window(boss_protocol::DriverQuotaWindow::from_minutes(300))
                        .resets_at_epoch_s(now + 6662)
                        .source("agy --print /usage")
                        .build(),
                ],
                0,
            )),
        }],
        generated_at_epoch_s: Some(now),
        ..Default::default()
    };
    for _ in 0..3 {
        engine_meta::apply_quota_availability(&state, &snapshot);
    }
    state.publish_driver_availability_if_changed().await;
    let envelope = subscriber.next().await.unwrap();
    let FrontendEvent::DriverTrafficSplitResult {
        split: configured,
        routing,
        ..
    } = envelope.payload
    else {
        panic!("split")
    };
    assert_eq!(configured, split);
    assert_eq!(routing.effective.unwrap().claude, 100);
    let availability = state.work_db.driver_availability().unwrap();
    let issues = driver_availability::quota_health_issues(&availability, now);
    assert_eq!(issues.len(), 1);
    assert!(issues[0].body.contains("Gemini Models: Five-hour quota exhausted"));
    assert_eq!(availability.blocked[0].until_epoch_s, now + 6662);
}

async fn next_split(sink: &SessionSink, request_id: Option<&str>) -> boss_protocol::DriverTrafficSplit {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), request_id);
    match envelope.payload {
        FrontendEvent::DriverTrafficSplitResult { split, .. } => split,
        other => panic!("expected split result, got {other:?}"),
    }
}

#[tokio::test]
async fn set_driver_traffic_split_replies_and_publishes_to_subscribers() {
    let (state, _dir) = test_server_state();
    let caller = make_session_sink();
    let subscriber = make_session_sink();
    let unrelated = make_session_sink();
    for (id, sink) in [
        ("caller", &caller),
        ("subscriber", &subscriber),
        ("unrelated", &unrelated),
    ] {
        state.topic_broker.register_session(id, sink.clone()).await;
    }
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let dispatch = |request_id: &str| state.dispatch_ctx(&caller, "caller", request_id);

    let incoming = boss_protocol::DriverTrafficSplit {
        kiro: 5,
        bedrock: 5,
        ..boss_protocol::DriverTrafficSplit::with_agy_3p(0, 30, 30, 20, 10)
    };
    engine_meta::handle_set_driver_traffic_split(
        dispatch("shares"),
        FrontendRequest::SetDriverTrafficSplit { split: incoming },
    )
    .await;
    let applied = next_split(&caller, Some("shares")).await;
    assert_eq!(applied, incoming);
    assert_eq!(next_split(&subscriber, None).await, applied);
    assert_eq!(state.work_db.get_driver_traffic_split().unwrap(), applied);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), unrelated.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn set_bedrock_max_workers_replies_publishes_and_refuses_values_out_of_bounds() {
    let (state, _dir) = test_server_state();
    let caller = make_session_sink();
    let subscriber = make_session_sink();
    for (id, sink) in [("caller", &caller), ("subscriber", &subscriber)] {
        state.topic_broker.register_session(id, sink.clone()).await;
    }
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let set = |request_id: &str, max_workers: u32| {
        engine_meta::handle_set_bedrock_max_workers(
            state.dispatch_ctx(&caller, "caller", request_id),
            FrontendRequest::SetBedrockMaxWorkers { max_workers },
        )
    };
    let reported = |event: FrontendEvent| match event {
        FrontendEvent::DriverTrafficSplitResult { routing, .. } => routing.bedrock_max_workers.unwrap().max_workers,
        other => panic!("expected split result, got {other:?}"),
    };

    set("raise", 4).await;
    assert_eq!(reported(next_split_event(&caller, Some("raise")).await), 4);
    assert_eq!(reported(next_split_event(&subscriber, None).await), 4);

    set("too-high", boss_work_db::BEDROCK_MAX_WORKERS_UPPER_BOUND + 1).await;
    match next_split_event(&caller, Some("too-high")).await {
        FrontendEvent::WorkError { message } => assert!(message.contains("between 1 and 8"), "{message}"),
        other => panic!("expected refusal, got {other:?}"),
    }
    assert_eq!(state.work_db.bedrock_concurrency_status().unwrap().max_limit, 4);
}

#[tokio::test]
async fn set_bedrock_routing_mode_replies_publishes_and_follows_its_kill_switch() {
    let (state, _dir) = test_server_state();
    let caller = make_session_sink();
    let subscriber = make_session_sink();
    for (id, sink) in [("caller", &caller), ("subscriber", &subscriber)] {
        state.topic_broker.register_session(id, sink.clone()).await;
    }
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let reported = |event: FrontendEvent| match event {
        FrontendEvent::DriverTrafficSplitResult { routing, .. } => routing.bedrock_routing.unwrap(),
        other => panic!("expected split result, got {other:?}"),
    };

    bedrock_routing::handle_set_mode(
        state.dispatch_ctx(&caller, "caller", "overflow"),
        FrontendRequest::SetBedrockRoutingMode {
            mode: boss_protocol::BedrockRoutingMode::OverflowOnly,
        },
    )
    .await;
    assert!(reported(next_split_event(&caller, Some("overflow")).await).overflow_only());
    assert!(reported(next_split_event(&subscriber, None).await).overflow_only());

    engine_meta::handle_set_feature_flag(
        state.dispatch_ctx(&caller, "caller", "kill"),
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG.to_owned(),
            enabled: false,
            source: None,
        },
    )
    .await;
    let setting = state.work_db.bedrock_routing_setting().unwrap();
    assert_eq!(setting.mode, boss_protocol::BedrockRoutingMode::OverflowOnly);
    assert!(!setting.overflow_only());
}

fn quota_signal(reset: i64) -> boss_engine_driver::ProviderLimitSignal {
    boss_engine_driver::ProviderLimitSignal {
        kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
        provider_message: "429: quota exhausted".into(),
        reset_epoch_s: Some(reset),
        retry_after_secs: None,
    }
}

async fn next_split_event(sink: &SessionSink, request_id: Option<&str>) -> FrontendEvent {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), request_id);
    envelope.payload
}

#[tokio::test]
async fn get_driver_traffic_split_reports_effective_routing_without_editing_configured() {
    let (state, _dir) = test_server_state();
    let configured = boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50);
    state.work_db.set_driver_traffic_split(configured).unwrap();
    let reset = boss_engine_utils::epoch_time::now_epoch_secs() + 3600;
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_quota", &quota_signal(reset), reset - 3600)
        .unwrap();

    let caller = make_session_sink();
    engine_meta::handle_get_driver_traffic_split(
        state.dispatch_ctx(&caller, "caller", "get-split"),
        FrontendRequest::GetDriverTrafficSplit,
    )
    .await;
    match next_split_event(&caller, Some("get-split")).await {
        FrontendEvent::DriverTrafficSplitResult { split, routing, .. } => {
            assert_eq!(split, configured);
            assert_eq!(split, state.work_db.get_driver_traffic_split().unwrap());
            assert_eq!(
                routing.effective,
                Some(boss_protocol::DriverTrafficSplit::new(0, 100, 0, 0))
            );
            assert!(!routing.all_unavailable);
            assert!(
                routing
                    .exclusions
                    .iter()
                    .any(|line| line.starts_with("agy excluded: quota exhausted until ")),
                "{:?}",
                routing.exclusions
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn exhaustion_publishes_health_and_effective_split_to_subscribers() {
    let (state, _dir) = test_server_state();
    state
        .work_db
        .set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25))
        .unwrap();
    let health = make_session_sink();
    let split = make_session_sink();
    state.topic_broker.register_session("health", health.clone()).await;
    state.topic_broker.register_session("split", split.clone()).await;
    state
        .topic_broker
        .subscribe("health", &[boss_protocol::TOPIC_ENGINE_HEALTH.to_owned()])
        .await;
    state
        .topic_broker
        .subscribe("split", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;

    let reset = boss_engine_utils::epoch_time::now_epoch_secs() + 3600;
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_quota", &quota_signal(reset), reset - 3600)
        .unwrap();
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_quota_again", &quota_signal(reset), reset - 3600)
        .unwrap();
    state.publish_driver_availability_if_changed().await;

    match tokio::time::timeout(std::time::Duration::from_secs(10), health.next())
        .await
        .unwrap()
        .unwrap()
        .payload
    {
        FrontendEvent::EngineHealthResult { report } => {
            let quota: Vec<_> = report
                .issues
                .iter()
                .filter(|issue| issue.kind == boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND)
                .collect();
            assert_eq!(quota.len(), 1, "{:?}", report.issues);
            assert!(quota[0].body.contains("429: quota exhausted"));
            assert!(quota[0].title.contains("Antigravity"));
        }
        other => panic!("{other:?}"),
    }
    match next_split_event(&split, None).await {
        FrontendEvent::DriverTrafficSplitResult { split, routing, .. } => {
            assert_eq!(split, boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25));
            assert_eq!(routing.effective.unwrap().agy, 0);
            assert!(!routing.all_unavailable);
        }
        other => panic!("{other:?}"),
    }

    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [boss_engine_utils::epoch_time::now_epoch_secs() - 1],
        )
        .unwrap();
    state.publish_driver_availability_if_changed().await;
    match tokio::time::timeout(std::time::Duration::from_secs(10), health.next())
        .await
        .unwrap()
        .unwrap()
        .payload
    {
        FrontendEvent::EngineHealthResult { report } => {
            assert!(
                report
                    .issues
                    .iter()
                    .all(|issue| issue.kind != boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND),
                "{:?}",
                report.issues
            );
        }
        other => panic!("{other:?}"),
    }
}

fn quota_issues(report: &boss_protocol::EngineHealthReport) -> Vec<boss_protocol::EngineHealthIssue> {
    report
        .issues
        .iter()
        .filter(|issue| issue.kind == boss_protocol::DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND)
        .cloned()
        .collect()
}

/// Next health push whose quota issues satisfy `accept`; other pushes are skipped.
async fn health_where(
    sink: &SessionSink,
    accept: impl Fn(&[boss_protocol::EngineHealthIssue]) -> bool,
) -> Vec<boss_protocol::EngineHealthIssue> {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let envelope = sink.next().await.unwrap();
            if let FrontendEvent::EngineHealthResult { report } = envelope.payload {
                let issues = quota_issues(&report);
                if accept(&issues) {
                    return issues;
                }
            }
        }
    })
    .await
    .expect("expected health push never arrived")
}

/// Next traffic-split push whose routing satisfies `accept`.
async fn split_where(
    sink: &SessionSink,
    accept: impl Fn(&boss_protocol::DriverEffectiveRouting) -> bool,
) -> (boss_protocol::DriverTrafficSplit, boss_protocol::DriverEffectiveRouting) {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let envelope = sink.next().await.unwrap();
            if let FrontendEvent::DriverTrafficSplitResult { split, routing, .. } = envelope.payload
                && accept(&routing)
            {
                return (split, routing);
            }
        }
    })
    .await
    .expect("expected split push never arrived")
}

#[tokio::test]
async fn broadcaster_pushes_exhaustion_expiry_probe_and_clear_to_subscribers() {
    let (state, _dir) = test_server_state();
    let configured = boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100);
    state.work_db.set_driver_traffic_split(configured).unwrap();
    let health = make_session_sink();
    let split = make_session_sink();
    state.topic_broker.register_session("health", health.clone()).await;
    state.topic_broker.register_session("split", split.clone()).await;
    state
        .topic_broker
        .subscribe("health", &[boss_protocol::TOPIC_ENGINE_HEALTH.to_owned()])
        .await;
    state
        .topic_broker
        .subscribe("split", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    state
        .timer_wheel()
        .get_or_init(|| Arc::new(boss_timer_wheel::TimerWheel::spawn(state.event_bus.clone())));
    let _broadcaster = state.spawn_driver_availability_broadcaster();

    // Baseline: nothing exhausted.
    health_where(&health, |issues| issues.is_empty()).await;
    split_where(&split, |routing| !routing.all_unavailable).await;

    // Exhaustion with a provider-reported reset a couple of seconds out.
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .work_db
        .record_driver_exhaustion("agy", "exec_quota", &quota_signal(now + 2), now - 3600)
        .unwrap();
    state.event_bus.publish(boss_event_bus::Event::ExecutionStatusChanged {
        execution_id: "exec_quota".into(),
        task_id: "task".into(),
        status: "failed".into(),
    });
    let issues = health_where(&health, |issues| issues.len() == 1).await;
    assert!(issues[0].body.contains("429: quota exhausted"), "{}", issues[0].body);
    assert!(issues[0].body.contains("Quota resets"), "{}", issues[0].body);
    let (shown, routing) = split_where(&split, |routing| routing.all_unavailable).await;
    assert_eq!(shown, configured);
    assert_eq!(routing.effective, None);

    // Automatic expiry: only the reset timer can announce this.
    health_where(&health, |issues| issues.is_empty()).await;
    let (shown, routing) = split_where(&split, |routing| !routing.all_unavailable).await;
    assert_eq!(shown, configured);
    assert_eq!(routing.effective, Some(configured));

    // Unknown resets still reserve a probe when their retry interval expires.
    let mut unknown_reset = quota_signal(now);
    unknown_reset.reset_epoch_s = None;
    state
        .work_db
        .record_driver_exhaustion(
            "agy",
            "exec_unknown_quota",
            &unknown_reset,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [boss_engine_utils::epoch_time::now_epoch_secs() - 1],
        )
        .unwrap();

    // Probe reservation made while claiming dispatch work.
    let product = create_test_product_with_repo(&state.work_db, "Probe", Some("git@example.com:probe/repo.git"));
    let chore = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("probe owner")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let execution = request_manual_execution(&state.work_db, chore.id.clone());
    assert_eq!(
        state.work_db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    let issues = health_where(&health, |issues| issues.len() == 1).await;
    assert!(issues[0].body.contains("re-probe"), "{}", issues[0].body);
    let (shown, routing) = split_where(&split, |routing| routing.all_unavailable).await;
    assert_eq!(shown, configured);
    assert!(routing.exclusions.iter().any(|line| line.contains("quota probe")));

    // The probe's worker started and the hold elapsed: the block clears.
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status='running' WHERE id=?1",
            [&execution.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [boss_engine_utils::epoch_time::now_epoch_secs() - 1],
        )
        .unwrap();
    }
    state.event_bus.publish(boss_event_bus::Event::ExecutionStatusChanged {
        execution_id: execution.id.clone(),
        task_id: chore.id.clone(),
        status: "running".into(),
    });
    health_where(&health, |issues| issues.is_empty()).await;
    split_where(&split, |routing| !routing.all_unavailable).await;
    assert_eq!(state.work_db.get_driver_traffic_split().unwrap(), configured);
}

#[test]
fn quota_issue_without_a_reported_reset_says_it_will_be_checked_again() {
    let now = 1_000;
    let availability = boss_work_db::DriverAvailability::builder()
        .configured(boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25))
        .effective(boss_protocol::DriverTrafficSplit::new(34, 33, 33, 0))
        .blocked(vec![
            boss_work_db::ActiveDriverBlock::builder()
                .driver("agy")
                .provider_message("429")
                .until_epoch_s(now + 900)
                .probing(false)
                .credentials(false)
                .reset_reported(false)
                .build(),
        ])
        .build();
    let issues = driver_availability::quota_health_issues(&availability, now);
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].body.contains("checked again in about 15 minutes"),
        "{}",
        issues[0].body
    );
    assert!(!issues[0].body.contains("Quota resets"), "{}", issues[0].body);
}

#[test]
fn slot_saturation_does_not_raise_quota_error_severity() {
    let now = 1_000;
    let availability = boss_work_db::DriverAvailability::builder()
        .configured(boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50))
        .effective(boss_protocol::DriverTrafficSplit::new(0, 100, 0, 0))
        .all_unavailable(false)
        .blocked(vec![
            boss_work_db::ActiveDriverBlock::builder()
                .driver("agy")
                .provider_message("Gemini Models: Weekly quota exhausted")
                .until_epoch_s(now + 3600)
                .probing(false)
                .credentials(false)
                .reset_reported(true)
                .build(),
        ])
        .exclusions(vec!["claude paced: 1 max (1 active)".to_owned()])
        .build();
    let issues = driver_availability::quota_health_issues(&availability, now);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].severity, "warning");
    assert!(
        !issues[0].body.contains("No allocated driver remains available"),
        "{}",
        issues[0].body
    );
}

#[tokio::test]
async fn bedrock_allocation_flag_updates_live_routing_and_unset_restores_it() {
    let (state, _dir) = test_server_state();
    let configured = boss_protocol::DriverTrafficSplit {
        bedrock: 50,
        ..boss_protocol::DriverTrafficSplit::new(0, 50, 0, 0)
    };
    state.work_db.set_driver_traffic_split(configured).unwrap();
    let caller = make_session_sink();
    let dispatch = || state.dispatch_ctx(&caller, "caller", "flag");
    engine_meta::handle_set_feature_flag(
        dispatch(),
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG.to_owned(),
            enabled: false,
            source: None,
        },
    )
    .await;
    assert_eq!(
        state.work_db.driver_availability().unwrap().effective.unwrap().bedrock,
        0
    );
    assert_eq!(state.work_db.get_driver_traffic_split().unwrap(), configured);
    engine_meta::handle_unset_feature_flag(
        dispatch(),
        FrontendRequest::UnsetFeatureFlag {
            name: boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG.to_owned(),
            source: None,
        },
    )
    .await;
    assert_eq!(
        state.work_db.driver_availability().unwrap().effective.unwrap().bedrock,
        50
    );
}

#[tokio::test]
async fn set_driver_pacing_override_updates_routing_and_publishes_to_subscribers() {
    let (state, _dir) = test_server_state();
    let caller = make_session_sink();
    let subscriber = make_session_sink();
    for (id, sink) in [("caller", &caller), ("subscriber", &subscriber)] {
        state.topic_broker.register_session(id, sink.clone()).await;
    }
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let dispatch = |request_id: &str| state.dispatch_ctx(&caller, "caller", request_id);

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let snapshot = boss_protocol::DriverQuotaSnapshot {
        entries: vec![boss_protocol::DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: now,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                vec![
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("five_hour")
                        .label("Current session")
                        .applies_to_dispatch(true)
                        .used_percent(96.0)
                        .window(boss_protocol::DriverQuotaWindow::from_minutes(300))
                        .resets_at_epoch_s(now + 3600)
                        .source("claude -p /usage")
                        .build(),
                ],
                0,
            )),
        }],
        generated_at_epoch_s: Some(now),
        ..Default::default()
    };
    engine_meta::apply_quota_availability(&state, &snapshot);
    state.publish_driver_availability_if_changed().await;
    let initial_push = subscriber.next().await.unwrap();
    let FrontendEvent::DriverTrafficSplitResult { routing, .. } = initial_push.payload else {
        panic!("expected split push");
    };
    let claude = routing.pacing.iter().find(|p| p.driver == "claude").unwrap();
    assert_eq!(claude.cap, Some(0));

    // The initial dispatch projection also publishes a quota snapshot on this
    // topic. Consume it before checking the subsequent override's split push.
    let initial_quota = subscriber.next().await.unwrap();
    let FrontendEvent::DriverQuotaUsageResult { snapshot } = initial_quota.payload else {
        panic!("expected initial quota snapshot push");
    };
    let claude_dispatch = snapshot
        .dispatch
        .iter()
        .find(|status| status.driver == "claude")
        .unwrap();
    assert_eq!(claude_dispatch.state, boss_protocol::DriverDispatchState::PacingHeld);

    engine_meta::handle_set_driver_pacing_override(
        dispatch("override-cap"),
        FrontendRequest::SetDriverPacingOverride {
            driver: "claude".into(),
            override_mode: boss_protocol::DriverPacingOverride::Cap { max_workers: 4 },
        },
    )
    .await;
    let reply = caller.next().await.unwrap();
    assert_eq!(reply.request_id.as_deref(), Some("override-cap"));
    let FrontendEvent::DriverTrafficSplitResult {
        routing: reply_routing, ..
    } = reply.payload
    else {
        panic!("expected split reply");
    };
    let claude_reply = reply_routing.pacing.iter().find(|p| p.driver == "claude").unwrap();
    assert_eq!(claude_reply.cap, Some(4));
    assert_eq!(
        claude_reply.override_mode,
        boss_protocol::DriverPacingOverride::Cap { max_workers: 4 }
    );

    let sub_push = subscriber.next().await.unwrap();
    let FrontendEvent::DriverTrafficSplitResult {
        routing: sub_routing, ..
    } = sub_push.payload
    else {
        panic!("expected subscriber split push");
    };
    assert_eq!(sub_routing.pacing, reply_routing.pacing);
}

#[tokio::test]
async fn set_driver_pacing_override_and_traffic_split_share_snapshot_across_clock_tick() {
    let (state, _dir) = test_server_state();
    let caller = make_session_sink();
    let subscriber = make_session_sink();
    for (id, sink) in [("caller", &caller), ("subscriber", &subscriber)] {
        state.topic_broker.register_session(id, sink.clone()).await;
    }
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let dispatch = |request_id: &str| state.dispatch_ctx(&caller, "caller", request_id);

    let base_now = 1_700_000_000;
    let clock = boss_engine_utils::epoch_time::NowGuard::set(base_now);
    let snapshot = boss_protocol::DriverQuotaSnapshot {
        entries: vec![boss_protocol::DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: base_now,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                vec![
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("five_hour")
                        .label("Current session")
                        .applies_to_dispatch(true)
                        .used_percent(96.0)
                        .window(boss_protocol::DriverQuotaWindow::from_minutes(300))
                        .resets_at_epoch_s(base_now + 3600)
                        .source("claude -p /usage")
                        .build(),
                ],
                0,
            )),
        }],
        generated_at_epoch_s: Some(base_now),
        ..Default::default()
    };
    engine_meta::apply_quota_availability(&state, &snapshot);
    state.publish_driver_availability_if_changed().await;
    let _initial_split = subscriber.next().await.unwrap();
    let _initial_quota = subscriber.next().await.unwrap();

    // Advance the clock by one second on every read so separate availability
    // queries for broadcast and reply would observe different remaining_secs.
    drop(clock);
    let ticking = boss_engine_utils::epoch_time::NowGuard::set_advancing(base_now, 1);

    engine_meta::handle_set_driver_pacing_override(
        dispatch("override-tick"),
        FrontendRequest::SetDriverPacingOverride {
            driver: "claude".into(),
            override_mode: boss_protocol::DriverPacingOverride::Cap { max_workers: 4 },
        },
    )
    .await;
    let reply = caller.next().await.unwrap();
    let FrontendEvent::DriverTrafficSplitResult {
        routing: reply_routing, ..
    } = reply.payload
    else {
        panic!("expected split reply");
    };
    let sub_push = subscriber.next().await.unwrap();
    let FrontendEvent::DriverTrafficSplitResult {
        routing: sub_routing, ..
    } = sub_push.payload
    else {
        panic!("expected subscriber split push");
    };
    assert_eq!(sub_routing.pacing, reply_routing.pacing);
    let _override_quota = next_quota_snapshot(&subscriber).await;

    // Exercise reply_driver_traffic_split under the same advancing clock.
    let updated_split = boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25);
    engine_meta::handle_set_driver_traffic_split(
        dispatch("split-tick"),
        FrontendRequest::SetDriverTrafficSplit { split: updated_split },
    )
    .await;
    let split_reply = caller.next().await.unwrap();
    let FrontendEvent::DriverTrafficSplitResult {
        split: reply_split,
        routing: split_reply_routing,
        ..
    } = split_reply.payload
    else {
        panic!("expected split reply");
    };
    assert_eq!(reply_split, updated_split);
    let split_sub_push = subscriber.next().await.unwrap();
    let FrontendEvent::DriverTrafficSplitResult {
        routing: split_sub_routing,
        ..
    } = split_sub_push.payload
    else {
        panic!("expected subscriber split push");
    };
    assert_eq!(split_sub_routing.pacing, split_reply_routing.pacing);

    // Repeating the same override at a pinned instant must not publish another
    // split event, while still returning the current reply to the caller.
    drop(ticking);
    let _pinned = boss_engine_utils::epoch_time::NowGuard::set(base_now + 10);
    engine_meta::handle_set_driver_pacing_override(
        dispatch("override-noop-1"),
        FrontendRequest::SetDriverPacingOverride {
            driver: "claude".into(),
            override_mode: boss_protocol::DriverPacingOverride::Cap { max_workers: 4 },
        },
    )
    .await;
    let _ = caller.next().await.unwrap();
    let _ = subscriber.next().await.unwrap();

    engine_meta::handle_set_driver_pacing_override(
        dispatch("override-noop-2"),
        FrontendRequest::SetDriverPacingOverride {
            driver: "claude".into(),
            override_mode: boss_protocol::DriverPacingOverride::Cap { max_workers: 4 },
        },
    )
    .await;
    let noop_reply = caller.next().await.unwrap();
    assert_eq!(noop_reply.request_id.as_deref(), Some("override-noop-2"));
    let FrontendEvent::DriverTrafficSplitResult {
        routing: noop_routing, ..
    } = noop_reply.payload
    else {
        panic!("expected split reply");
    };
    let claude = noop_routing.pacing.iter().find(|p| p.driver == "claude").unwrap();
    assert_eq!(claude.cap, Some(4));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), subscriber.next())
            .await
            .is_err(),
        "unchanged state must not broadcast a duplicate split event"
    );
}

async fn next_quota_snapshot(sink: &SessionSink) -> boss_protocol::DriverQuotaSnapshot {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let FrontendEvent::DriverQuotaUsageResult { snapshot } = sink.next().await.unwrap().payload {
                return snapshot;
            }
        }
    })
    .await
    .expect("a quota snapshot push")
}

#[tokio::test]
async fn dispatch_projection_change_publishes_quota_snapshot_without_credit_conditions() {
    let (state, _dir) = test_server_state();
    let subscriber = make_session_sink();
    state
        .topic_broker
        .register_session("quota-reader", subscriber.clone())
        .await;
    state
        .topic_broker
        .subscribe("quota-reader", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let snapshot = boss_protocol::DriverQuotaSnapshot {
        entries: vec![boss_protocol::DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: now,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                vec![
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("weekly")
                        .label("weekly")
                        .applies_to_dispatch(true)
                        .used_percent(40.0)
                        .window(boss_protocol::DriverQuotaWindow::Weekly)
                        .resets_at_epoch_s(now + 4 * 86_400)
                        .source("claude -p /usage")
                        .build(),
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("five_hour")
                        .label("Current session")
                        .applies_to_dispatch(true)
                        .used_percent(96.0)
                        .window(boss_protocol::DriverQuotaWindow::from_minutes(300))
                        .resets_at_epoch_s(now + 3600)
                        .source("claude -p /usage")
                        .build(),
                ],
                0,
            )),
        }],
        generated_at_epoch_s: Some(now),
        ..Default::default()
    };
    engine_meta::apply_quota_availability(&state, &snapshot);
    state.publish_driver_availability_if_changed().await;
    let first = next_quota_snapshot(&subscriber).await;
    let held = first.dispatch.iter().find(|status| status.driver == "claude").unwrap();
    assert_eq!(held.state, boss_protocol::DriverDispatchState::PacingHeld);
    assert!(held.state.holds_dispatch());
    assert!(
        conditions::build_current_conditions(&state)
            .iter()
            .all(|condition| condition.kind != boss_protocol::ConditionKind::DriverCreditState),
        "fixture must not introduce credit-state conditions"
    );

    engine_meta::handle_set_driver_pacing_override(
        state.dispatch_ctx(&make_session_sink(), "caller", "lift-pacing"),
        FrontendRequest::SetDriverPacingOverride {
            driver: "claude".into(),
            override_mode: boss_protocol::DriverPacingOverride::Cap { max_workers: 4 },
        },
    )
    .await;
    let lifted = next_quota_snapshot(&subscriber).await;
    let paced = lifted.dispatch.iter().find(|status| status.driver == "claude").unwrap();
    assert_eq!(paced.state, boss_protocol::DriverDispatchState::Paced);
    assert!(!paced.state.holds_dispatch());
}

fn seed_zero_share_and_funded_post_start_streaks(db_path: &std::path::Path) -> Vec<String> {
    use boss_protocol::{CreateExecutionInput, DriverTrafficSplit, ExecutionKind, ExecutionStatus};

    let db = boss_work_db::test_support::open_with_cached_schema(db_path.to_path_buf()).unwrap();
    let product = boss_engine_runtime::test_support::create_test_product(&db).id;
    let item_a = boss_engine_runtime::test_support::create_test_chore_manual(&db, &product, "Item A").id;
    let item_b = boss_engine_runtime::test_support::create_test_chore_manual(&db, &product, "Item B").id;

    let mut bedrock_exec_ids = Vec::new();
    for driver in ["bedrock", "codex"] {
        for (idx, item) in [&item_a, &item_b, &item_a, &item_b, &item_a].iter().enumerate() {
            let exec = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(*item)
                        .kind(ExecutionKind::Progression)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            db.start_progression_run_on_local_host(
                &exec.id,
                &format!("progression-{driver}-{idx}"),
                "/tmp/scratch",
                true,
            )
            .unwrap();
            db.record_execution_launch_config(&exec.id, driver, "test-model", None)
                .unwrap();
            db.fail_progression_execution(&exec.id, &format!("{driver} failure {idx}"))
                .unwrap();
            if driver == "bedrock" {
                bedrock_exec_ids.push(exec.id);
            }
        }
    }
    db.set_driver_traffic_split_with_streak_reset(DriverTrafficSplit::new(0, 0, 100, 0), false)
        .unwrap();
    assert_eq!(db.active_post_start_failure_streaks().unwrap().len(), 2);
    bedrock_exec_ids
}

#[test]
fn startup_clears_zero_share_post_start_streaks_but_preserves_funded_driver() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let bedrock_exec_ids = seed_zero_share_and_funded_post_start_streaks(&db_path);

    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(db_path)
            .build(),
        None,
    ));
    let state = TestServer::from_config(cfg, ServerStateOverrides::default());

    let active = state.work_db.active_post_start_failure_streaks().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].driver, "codex");

    let report = build_engine_health_report(&state);
    assert_eq!(report.spawn_failure_streaks.len(), 1);
    assert_eq!(report.spawn_failure_streaks[0].driver, "codex");

    for id in bedrock_exec_ids {
        assert_eq!(
            state.work_db.get_execution(&id).unwrap().status,
            boss_protocol::ExecutionStatus::Failed
        );
    }
}

#[test]
fn startup_preserves_zero_share_post_start_streaks_when_kill_switch_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    seed_zero_share_and_funded_post_start_streaks(&db_path);

    let flags_store =
        boss_feature_flags::FeatureFlagsStore::new(boss_feature_flags::FeatureFlagsStore::default_path(dir.path()));
    flags_store
        .set(boss_feature_flags::ZERO_SHARE_FAILURE_STREAK_RESET_FLAG, false)
        .unwrap();

    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(db_path)
            .build(),
        None,
    ));
    let state = TestServer::from_config(cfg, ServerStateOverrides::default());

    let mut drivers: Vec<String> = state
        .work_db
        .active_post_start_failure_streaks()
        .unwrap()
        .into_iter()
        .map(|s| s.driver)
        .collect();
    drivers.sort();
    assert_eq!(drivers, vec!["bedrock", "codex"]);

    let mut report_drivers: Vec<String> = build_engine_health_report(&state)
        .spawn_failure_streaks
        .into_iter()
        .map(|s| s.driver)
        .collect();
    report_drivers.sort();
    assert_eq!(report_drivers, vec!["bedrock", "codex"]);
}
