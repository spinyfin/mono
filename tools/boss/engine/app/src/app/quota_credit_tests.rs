//! Exercise the same token-free cache/sink path as the unattended sampler.
use super::tests::make_session_sink;
use super::*;
use boss_engine_driver_quota::{DriverQuotaProbe, QuotaCache};
use boss_protocol::{DriverQuotaEntry, DriverQuotaOutcome, DriverQuotaSnapshot};
use std::collections::BTreeMap;

struct Probe(std::sync::Mutex<DriverQuotaOutcome>);
#[async_trait::async_trait]
impl DriverQuotaProbe for Probe {
    fn driver(&self) -> &'static str {
        "claude"
    }
    fn spends_model_tokens(&self) -> bool {
        false
    }
    async fn probe(&self) -> DriverQuotaOutcome {
        self.0.lock().unwrap().clone()
    }
}

fn scenario(now: i64, variant: &str) -> DriverQuotaOutcome {
    let mut body = serde_json::json!({
        "seven_day": {"utilization": 100},
        "seven_day_fable": {"utilization": 91},
        "extra_usage": {
            "is_enabled": true, "monthly_limit": 500000, "used_credits": 278995,
            "currency": "USD", "decimal_places": 2, "credits_can_pay": "yes",
            "user_disabled": false, "spend_limit_reached": false, "disabled_reason": null
        }
    });
    match variant {
        "exhausted" => body["extra_usage"]["used_credits"] = serde_json::json!(500000),
        "absent" => {
            body.as_object_mut().unwrap().remove("extra_usage");
        }
        "disabled" => body["extra_usage"]["is_enabled"] = serde_json::json!(false),
        "healthy" => body["seven_day"]["utilization"] = serde_json::json!(20),
        _ => {}
    }
    // The CLI supplies plan windows; OAuth supplies credit evidence in production.
    let report = format!(
        "Current week (all models): {}% used\nCurrent week (Fable): {}% used\n",
        body["seven_day"]["utilization"], body["seven_day_fable"]["utilization"]
    );
    let mut outcome = boss_engine_driver_quota::parse::parse_claude_usage_report(&report, now);
    let DriverQuotaOutcome::Reading(reading) = &mut outcome else {
        panic!("usage report must parse")
    };
    for window in &mut reading.windows {
        window.resets_at_epoch_s = Some(now + 7200);
    }
    reading.credits = Some(boss_engine_driver_quota::probes::claude::parse_usage_credits(&body));
    assert!(reading.windows.iter().any(|w| w.used_percent == 91.0));
    assert!(
        reading
            .windows
            .iter()
            .any(|w| w.used_percent == if variant == "healthy" { 20.0 } else { 100.0 })
    );
    outcome
}

#[tokio::test]
async fn sampler_activates_refreshes_and_revokes_credit_coverage_without_app_requests() {
    let (state, _dir) = tests::test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let funded = scenario(now, "available");
    let probe = Arc::new(Probe(std::sync::Mutex::new(funded.clone())));
    let cache = QuotaCache::new(vec![probe.clone()]);
    cache.set_sink(Arc::new(engine_meta::WorkDbQuotaSink {
        db: state.work_db.clone(),
        state: Arc::downgrade(&state),
    }));
    let held = || {
        state
            .work_db
            .driver_availability()
            .unwrap()
            .blocked
            .iter()
            .any(|b| b.driver == "claude")
    };
    state
        .work_db
        .record_quota_snapshot(
            &DriverQuotaSnapshot {
                entries: vec![DriverQuotaEntry {
                    driver: "claude".into(),
                    observed_at_epoch_s: now - boss_work_db::CLAUDE_CREDIT_FRESH_SECS - 1,
                    outcome: funded,
                }],
                ..Default::default()
            },
            now - boss_work_db::CLAUDE_CREDIT_FRESH_SECS - 1,
        )
        .unwrap();
    assert!(held());
    cache.sample_token_free().await;
    assert!(!held(), "background observation refreshes expired credit coverage");
    for variant in ["available", "exhausted", "absent", "disabled", "available"] {
        tokio::time::sleep(Duration::from_secs(1)).await;
        *probe.0.lock().unwrap() = scenario(now, variant);
        cache.sample_token_free().await;
        assert_eq!(held(), variant != "available", "{variant}");
        let snapshot = cache.cached_snapshot();
        let DriverQuotaOutcome::Reading(reading) = &snapshot.entries[0].outcome else {
            panic!()
        };
        if variant == "available" {
            assert_eq!(
                reading.credits.unwrap().claude.unwrap().remaining_usd_cents,
                Some(221005)
            );
        } else if variant == "exhausted" {
            assert_eq!(reading.credits.unwrap().claude.unwrap().remaining_usd_cents, Some(0));
        }
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    *probe.0.lock().unwrap() = DriverQuotaOutcome::Unavailable {
        kind: boss_protocol::DriverQuotaFailureKind::Timeout,
        reason: "probe timeout".into(),
    };
    cache.sample_token_free().await;
    assert!(held(), "failed background observation revokes the previous grant");
}

#[tokio::test]
async fn credit_conditions_report_every_state_and_publish_spend_updates() {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    for enabled in [true, false] {
        for variant in ["available", "exhausted", "absent", "disabled", "healthy"] {
            let (state, _dir) = tests::test_server_state();
            state.work_db.set_claude_credit_aware(enabled).unwrap();
            let mut snapshot = DriverQuotaSnapshot {
                entries: vec![DriverQuotaEntry {
                    driver: "claude".into(),
                    observed_at_epoch_s: now,
                    outcome: scenario(now, variant),
                }],
                ..Default::default()
            };
            state.work_db.record_quota_snapshot(&snapshot, now).unwrap();
            state.work_db.annotate_usage_credit_capacity(&mut snapshot).unwrap();
            let availability = state.work_db.driver_availability().unwrap();
            let conditions = conditions::aggregate_conditions(
                conditions::ConditionInputs {
                    claude_credit_aware: enabled,
                    codex_credit_aware: false,
                    agy_credit_aware: false,
                    cli_refusals: &BTreeMap::new(),
                    availability: Some(&availability),
                    exhaustion_entries: &state.work_db.list_driver_exhaustion().unwrap(),
                    quota_snapshot: &snapshot,
                    spawn_streaks: &[],
                    active_ci_infra: &[],
                    ci_stall: None,
                    bedrock_throttle: None,
                },
                &conditions::ConditionSinceTracker::default(),
                now,
            );
            let credit = conditions
                .iter()
                .find(|c| c.kind == boss_protocol::ConditionKind::DriverCreditState)
                .expect("credit state remains visible for every plan and switch state");
            assert_eq!(credit.evidence.contains("Credit-aware dispatch disabled"), !enabled);
            assert_eq!(
                credit.evidence.contains("Running on usage credits"),
                enabled && variant == "available"
            );
            let mut later = conditions.clone();
            let condition = later
                .iter_mut()
                .find(|c| c.kind == boss_protocol::ConditionKind::DriverCreditState)
                .unwrap();
            condition.evidence = "$2200.00 USD monthly headroom remaining".into();
            condition.last_seen_epoch_s += 900;
            assert_ne!(
                driver_availability::AvailabilityFingerprint::of(&availability, &conditions, Vec::new(), now),
                driver_availability::AvailabilityFingerprint::of(&availability, &later, Vec::new(), now)
            );
        }
    }
}

/// Reports `used` percent once per permit, so a test can hold a cycle open.
struct GatedProbe {
    driver: &'static str,
    used: f64,
    credit_cents: Option<u64>,
    permits: Arc<tokio::sync::Semaphore>,
}
#[async_trait::async_trait]
impl DriverQuotaProbe for GatedProbe {
    fn driver(&self) -> &'static str {
        self.driver
    }
    fn spends_model_tokens(&self) -> bool {
        false
    }
    async fn probe(&self) -> DriverQuotaOutcome {
        self.permits.acquire().await.unwrap().forget();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut reading = boss_protocol::DriverQuotaReading::builder()
            .used_percent(self.used)
            .window(boss_protocol::DriverQuotaWindow::Weekly)
            .resets_at_epoch_s(now + 7200)
            .source("fixture")
            .build();
        reading.credits = self.credit_cents.map(|cents| boss_protocol::DriverCreditState {
            codex: None,
            enabled: Some(true),
            remaining_credits: None,
            claude: Some(boss_protocol::ClaudeUsageCredits {
                remaining_usd_cents: Some(cents),
                payable: Some(true),
            }),
        });
        DriverQuotaOutcome::Reading(reading)
    }
}

/// A server whose quota cache answers Claude at once and holds Codex at the gate.
fn gated_server(codex_used: f64) -> (Arc<ServerState>, tempfile::TempDir, Arc<tokio::sync::Semaphore>) {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let cache = QuotaCache::new(vec![
        Arc::new(GatedProbe {
            driver: "claude",
            used: 20.0,
            credit_cents: Some(221005),
            permits: Arc::new(tokio::sync::Semaphore::new(tokio::sync::Semaphore::MAX_PERMITS)),
        }),
        Arc::new(GatedProbe {
            driver: "codex",
            used: codex_used,
            credit_cents: None,
            permits: gate.clone(),
        }),
    ]);
    let (state, dir) = tests::test_server_state_with_overrides(ServerStateOverrides {
        driver_quota: Some(Arc::new(cache)),
        ..Default::default()
    });
    (state, dir, gate)
}

async fn wait_for_claude_with_codex_pending(cache: &QuotaCache) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = cache.cached_snapshot();
            if snapshot.pending_drivers == ["codex"] && snapshot.entries.iter().any(|e| e.driver == "claude") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("claude lands while codex is held");
}

async fn next_pending_drivers(sink: &SessionSink) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let FrontendEvent::DriverQuotaUsageResult { snapshot } = sink.next().await.unwrap().payload {
                return snapshot.pending_drivers;
            }
        }
    })
    .await
    .expect("a quota snapshot push")
}

#[tokio::test]
async fn published_progress_is_followed_by_a_snapshot_with_nothing_pending() {
    let (state, _dir, gate) = gated_server(20.0);
    let subscriber = make_session_sink();
    state.topic_broker.register_session("quota", subscriber.clone()).await;
    state
        .topic_broker
        .subscribe("quota", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    let sampler = tokio::spawn({
        let state = state.clone();
        async move { engine_meta::sample_driver_quota(&state, &state.driver_quota).await }
    });
    wait_for_claude_with_codex_pending(&state.driver_quota).await;
    state.publish_driver_availability_if_changed().await;
    assert_eq!(next_pending_drivers(&subscriber).await, ["codex"]);

    // Codex adds no condition, so the availability fingerprint does not move.
    gate.add_permits(1);
    sampler.await.unwrap();
    assert!(next_pending_drivers(&subscriber).await.is_empty());
}

#[tokio::test]
async fn conditions_keep_the_previous_observation_of_an_in_flight_driver() {
    let (state, _dir, gate) = gated_server(95.0);
    let codex_near_limit = || {
        conditions::build_current_conditions(&state).into_iter().find(|c| {
            c.kind == boss_protocol::ConditionKind::DriverQuotaNearLimit
                && c.scope == boss_protocol::ConditionScope::Driver("codex".into())
        })
    };
    gate.add_permits(1);
    state.driver_quota.sample_token_free().await;
    let before = codex_near_limit().expect("first cycle reports codex");

    let cache = state.driver_quota.clone();
    let cycle = tokio::spawn(async move { cache.sample_token_free().await });
    wait_for_claude_with_codex_pending(&state.driver_quota).await;
    let during = codex_near_limit().expect("still reported mid-cycle");
    assert_eq!(during.since_epoch_s, before.since_epoch_s);
    assert_eq!(during.last_seen_epoch_s, before.last_seen_epoch_s);
    gate.add_permits(1);
    cycle.await.unwrap();
}
