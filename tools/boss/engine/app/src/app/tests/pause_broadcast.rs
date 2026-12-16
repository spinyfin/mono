// Regression coverage for engine→app dispatch-pause and spawn-failure health reports.
//
// The macOS app's pause banner is driven entirely by `engine.health`
// pushes. These tests deliberately drive a **programmatic** pauser
// (`trip_spawn_capability_circuit` / `resume_dispatch_after_breaker_recovery`)
// rather than the CLI verb, because a fix wired only into the RPC handler
// would pass a CLI-path test and still leave breaker-originated pauses
// invisible. They assert on what a subscribed frontend actually receives,
// not on internal coordinator state.

use super::*;

use boss_engine_runtime::pre_start_streak::{PRE_START_FAILURE_STREAK_ISSUE_KIND, StreakKey};
use boss_engine_runtime::spawn_health::{
    TripSignal, resume_dispatch_after_breaker_recovery, trip_spawn_capability_circuit,
};

const TEST_SESSION: &str = "session-engine-health";

/// Epoch seconds used as the pause timestamp. Any fixed value works; a real
/// one keeps the rendered "paused since" phrasing realistic.
const PAUSED_AT_EPOCH_S: i64 = 1_786_385_816;

/// A session sink registered with the topic broker and subscribed to
/// `engine.health` — exactly what the macOS app does on connect
/// (`ChatViewModel.desiredWorkTopics`).
async fn subscribed_health_session(state: &Arc<ServerState>) -> Arc<SessionSink> {
    let sink = make_session_sink();
    state.topic_broker.register_session(TEST_SESSION, sink.clone()).await;
    let added = state
        .topic_broker
        .subscribe(TEST_SESSION, &[TOPIC_ENGINE_HEALTH.to_owned()])
        .await;
    assert_eq!(
        added,
        vec![TOPIC_ENGINE_HEALTH.to_owned()],
        "fixture precondition: the session must actually hold the engine.health topic",
    );
    sink
}

/// The next engine-health report pushed to `sink`. Bounded, so a broadcast
/// that never fires fails loudly here instead of hanging the suite — which
/// is the exact failure this file exists to catch.
async fn next_health_report(sink: &SessionSink) -> boss_protocol::EngineHealthReport {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .expect("no engine.health push arrived within 10s — the running app would show nothing")
        .expect("sink closed before the engine.health push arrived");
    match envelope.payload {
        FrontendEvent::EngineHealthResult { report } => report,
        other => panic!("expected EngineHealthResult on engine.health, got {other:?}"),
    }
}

#[tokio::test]
async fn intentional_outcomes_set_and_unset_push_health_without_terminal_events() {
    let (state, _dir) = test_server_state();
    let health_sink = subscribed_health_session(&state).await;
    let reply_sink = make_session_sink();
    let dispatch = |request_id: &str| {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(reply_sink.clone())
            .session_id("caller")
            .request_id(request_id)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    };
    let name = boss_feature_flags::POST_START_STREAK_INTENTIONAL_OUTCOMES_FLAG;
    crate::app::engine_meta::handle_set_feature_flag(
        dispatch("set"),
        FrontendRequest::SetFeatureFlag {
            name: name.into(),
            enabled: false,
            source: None,
        },
    )
    .await;
    let _ = next_health_report(&health_sink).await;
    crate::app::engine_meta::handle_unset_feature_flag(
        dispatch("unset"),
        FrontendRequest::UnsetFeatureFlag {
            name: name.into(),
            source: None,
        },
    )
    .await;
    let _ = next_health_report(&health_sink).await;
}

/// The `dispatch_paused` issue from a report, if present. This is the entry
/// `EngineHealthBanner` keys its headline and its Unpause button off.
fn dispatch_paused_issue(report: &boss_protocol::EngineHealthReport) -> Option<&boss_protocol::EngineHealthIssue> {
    report.issues.iter().find(|issue| issue.kind == "dispatch_paused")
}

/// The `automation_paused` issue from a report, if present.
fn automation_paused_issue(report: &boss_protocol::EngineHealthReport) -> Option<&boss_protocol::EngineHealthIssue> {
    report.issues.iter().find(|issue| issue.kind == "automation_paused")
}

/// Trip the spawn-capability circuit breaker — a pauser that never goes
/// anywhere near a `FrontendRequest` handler.
async fn trip_breaker(state: &Arc<ServerState>) {
    trip_spawn_capability_circuit(
        &state.work_db,
        &state.execution_coordinator,
        state.dispatch_events.as_ref(),
        &state.spawn_health,
        TripSignal {
            tripping_execution_id: "exec-spawn-capability-under-test",
            tripping_work_item_id: "work-item-spawn-capability-under-test",
            distinct_work_items: 3,
            now_epoch_secs: PAUSED_AT_EPOCH_S,
        },
    )
    .await;
    assert!(
        state.execution_coordinator.is_dispatch_paused(),
        "fixture precondition: the breaker must actually have paused dispatch",
    );
}

/// The bug, stated as a test: a breaker-originated pause must reach a
/// running app. No RPC handler runs here at all.
#[tokio::test]
async fn breaker_pause_pushes_engine_health_to_a_running_app() {
    let (state, _dir) = test_server_state();
    let sink = subscribed_health_session(&state).await;
    let _broadcaster = state.spawn_pause_state_health_broadcaster();

    let initial = next_health_report(&sink).await;
    assert!(
        !initial.dispatch_paused,
        "fixture precondition: dispatch starts unpaused, got {initial:?}",
    );

    trip_breaker(&state).await;

    let report = next_health_report(&sink).await;
    assert!(
        report.dispatch_paused,
        "a breaker-originated pause must push a paused health report, got {report:?}",
    );
    let issue = dispatch_paused_issue(&report).expect("a paused report must carry a dispatch_paused issue");
    assert!(
        issue.body.contains("spawn-capability circuit breaker tripped"),
        "the banner must carry the reason, not just the paused fact — otherwise the \
         banner shows a pause with no reason and the cause is only discoverable from the CLI: {}",
        issue.body,
    );
}

/// The other direction: a breaker auto-resume must clear the banner live
/// too. This is the path the half-open recovery probe takes, and it is likewise not an RPC handler.
#[tokio::test]
async fn breaker_auto_resume_pushes_a_cleared_engine_health_to_a_running_app() {
    let (state, _dir) = test_server_state();
    let sink = subscribed_health_session(&state).await;
    let _broadcaster = state.spawn_pause_state_health_broadcaster();

    let _initial = next_health_report(&sink).await;
    trip_breaker(&state).await;
    let paused = next_health_report(&sink).await;
    assert!(paused.dispatch_paused, "fixture precondition: got {paused:?}");

    let resumed = resume_dispatch_after_breaker_recovery(
        &state.work_db,
        &state.execution_coordinator,
        state.dispatch_events.as_ref(),
        Some("exec-spawn-capability-under-test"),
        "test recovery",
    )
    .await;
    assert!(resumed, "fixture precondition: the breaker pause must be resumable");

    let report = next_health_report(&sink).await;
    assert!(
        !report.dispatch_paused,
        "a programmatic resume must push a cleared health report so the banner \
         disappears without an app restart, got {report:?}",
    );
    assert!(
        dispatch_paused_issue(&report).is_none(),
        "a cleared report must not still carry a dispatch_paused issue: {report:?}",
    );
}

/// An app attaching while a pause is already in force must see it. The
/// broadcaster's start-up reconcile pass covers the engine side of that
/// (the app also asks directly via `get_engine_health` on connect), so a
/// pause restored from `state.db` at boot — before any subscriber exists —
/// is not silently invisible.
#[tokio::test]
async fn broadcaster_start_pushes_a_pause_that_was_already_in_force() {
    let (state, _dir) = test_server_state();
    // Pause BEFORE anything is listening, the way engine boot restores a
    // persisted pause.
    trip_breaker(&state).await;

    let sink = subscribed_health_session(&state).await;
    let _broadcaster = state.spawn_pause_state_health_broadcaster();

    let report = next_health_report(&sink).await;
    assert!(
        report.dispatch_paused,
        "the first push after a subscriber attaches must already report the \
         in-force pause, got {report:?}",
    );
    assert!(
        dispatch_paused_issue(&report).is_some_and(|issue| issue.body.contains("Reason:")),
        "an already-in-force pause must surface its reason too: {report:?}",
    );
}

/// A `SetDispatchPaused` RPC pause reaches a running app: the handler does
/// not push health itself — the pause-state transition it causes does.
#[tokio::test]
async fn operator_pause_rpc_still_pushes_engine_health() {
    let (state, _dir) = test_server_state();
    let sink = subscribed_health_session(&state).await;
    let _broadcaster = state.spawn_pause_state_health_broadcaster();

    let _initial = next_health_report(&sink).await;

    let request_sink = make_session_sink();
    crate::app::engine_meta::handle_set_dispatch_paused(
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(request_sink.clone())
            .session_id("session-operator")
            .request_id("req-pause")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build(),
        FrontendRequest::SetDispatchPaused {
            paused: true,
            reason: Some("operator is rebooting the build host".to_owned()),
            scope: None,
        },
    )
    .await;

    let report = next_health_report(&sink).await;
    assert!(
        report.dispatch_paused,
        "an operator pause must still reach a running app, got {report:?}",
    );
    assert!(
        dispatch_paused_issue(&report).is_some_and(|issue| issue.body.contains("operator is rebooting the build host")),
        "the operator's own reason must reach the banner: {report:?}",
    );
}

/// Automation pause/resume must also push `engine.health` live. Change
/// detection on this path is hand-rolled (flag / since / reason), not a
/// single `PartialEq` snapshot comparison, so a silent regression there
/// would leave the automation banner stale on a running app.
#[tokio::test]
async fn automation_pause_and_resume_push_engine_health_to_a_running_app() {
    let (state, _dir) = test_server_state();
    let sink = subscribed_health_session(&state).await;
    let _broadcaster = state.spawn_pause_state_health_broadcaster();

    let initial = next_health_report(&sink).await;
    assert!(
        !initial.automation_paused,
        "fixture precondition: automation starts unpaused, got {initial:?}",
    );

    state.execution_coordinator.pause_automation(
        PAUSED_AT_EPOCH_S as u64,
        boss_protocol::PauseReason::new("operator is holding automation while debugging triage").unwrap(),
    );

    let paused = next_health_report(&sink).await;
    assert!(
        paused.automation_paused,
        "an automation pause must push a paused health report, got {paused:?}",
    );
    assert!(
        !paused.dispatch_paused,
        "pausing automation must not flip the independent dispatch_paused flag, got {paused:?}",
    );
    let issue = automation_paused_issue(&paused).expect("a paused report must carry an automation_paused issue");
    assert!(
        issue
            .body
            .contains("operator is holding automation while debugging triage"),
        "the automation pause reason must reach the banner, not just the paused fact: {}",
        issue.body,
    );

    state.execution_coordinator.resume_automation();

    let resumed = next_health_report(&sink).await;
    assert!(
        !resumed.automation_paused,
        "an automation resume must push a cleared health report so the banner \
         disappears without an app restart, got {resumed:?}",
    );
    assert!(
        automation_paused_issue(&resumed).is_none(),
        "a cleared report must not still carry an automation_paused issue: {resumed:?}",
    );
}

// Pre-start spawn-failure streak alerts on the engine-health surface.
//
// These tests verify active alerts reach both app-facing surfaces: the health report (what `get_engine_health`
// and `bossctl state` read, as JSON) carries the alert, and a running app
// receives it as an `engine.health` push on raise, update and resolve
// without asking.

const REFUSAL: &str = "codex hook-trust gate refused the spawn:\nhooks/list returned no hook entries";

fn codex_review_guide() -> StreakKey {
    StreakKey::for_execution(Some("codex"), &boss_protocol::ExecutionKind::PrReviewGuide)
}

fn fail_guide_spawn(state: &Arc<ServerState>, execution_id: &str, at_epoch_s: i64) {
    state.execution_coordinator.pre_start_streaks().record_failure(
        codex_review_guide(),
        execution_id,
        REFUSAL,
        at_epoch_s,
    );
}

/// The alert appears in the health JSON — both as a structured
/// `spawn_failure_streaks` entry and as the banner issue the app renders —
/// and is listed first.
#[tokio::test]
async fn engine_health_json_carries_the_active_streak_alert() {
    let (state, _dir) = test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    fail_guide_spawn(&state, "exec_guide_1", now - 600);
    let report = build_engine_health_report(&state);
    assert!(
        report.spawn_failure_streaks.is_empty()
            && !report
                .issues
                .iter()
                .any(|issue| issue.kind == PRE_START_FAILURE_STREAK_ISSUE_KIND),
        "one failure is below the threshold and must not appear: {report:?}"
    );

    fail_guide_spawn(&state, "exec_guide_2", now - 60);
    let report = build_engine_health_report(&state);
    let json = serde_json::to_value(FrontendEvent::EngineHealthResult { report }).unwrap();

    let streaks = json["report"]["spawn_failure_streaks"]
        .as_array()
        .expect("spawn_failure_streaks must be a JSON array");
    assert_eq!(streaks.len(), 1, "{json}");
    assert_eq!(streaks[0]["driver"], "codex");
    assert_eq!(streaks[0]["worker_kind"], "review-guide");
    assert_eq!(streaks[0]["consecutive_failures"], 2);
    assert_eq!(streaks[0]["first_failure_epoch_s"], now - 600);
    assert_eq!(streaks[0]["latest_failure_epoch_s"], now - 60);
    assert_eq!(streaks[0]["latest_error"], REFUSAL);
    assert_eq!(streaks[0]["latest_execution_id"], "exec_guide_2");

    let first_issue = &json["report"]["issues"][0];
    assert_eq!(
        first_issue["kind"], PRE_START_FAILURE_STREAK_ISSUE_KIND,
        "the streak alert must lead the issue list so it is the banner headline: {json}"
    );
    assert_eq!(first_issue["severity"], "error");
    let title = first_issue["title"].as_str().unwrap();
    assert!(title.contains("codex review-guide"), "{title}");
    assert!(title.contains("2 consecutive failures"), "{title}");
    let body = first_issue["body"].as_str().unwrap();
    assert!(
        body.contains(REFUSAL),
        "the banner body must carry the full latest error: {body}"
    );
    assert!(body.contains("exec_guide_2"), "{body}");
}

/// A resolved streak leaves the report entirely.
#[tokio::test]
async fn engine_health_report_drops_the_alert_once_a_spawn_succeeds() {
    let (state, _dir) = test_server_state();
    fail_guide_spawn(&state, "exec_guide_1", 1_000);
    fail_guide_spawn(&state, "exec_guide_2", 1_100);
    assert_eq!(build_engine_health_report(&state).spawn_failure_streaks.len(), 1);

    state
        .execution_coordinator
        .pre_start_streaks()
        .record_success(&codex_review_guide());

    let report = build_engine_health_report(&state);
    assert!(report.spawn_failure_streaks.is_empty(), "{report:?}");
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.kind == PRE_START_FAILURE_STREAK_ISSUE_KIND),
        "{report:?}"
    );
}

/// A running app is pushed the alert when it is raised, pushed again with
/// the new count when another failure lands, and pushed a cleared report
/// when a spawn succeeds — no poll, no RPC.
#[tokio::test]
async fn streak_alert_changes_push_engine_health_to_a_running_app() {
    let (state, _dir) = test_server_state();
    let sink = subscribed_health_session(&state).await;
    let _broadcaster = state.spawn_spawn_streak_health_broadcaster();

    let initial = next_health_report(&sink).await;
    assert!(
        initial.spawn_failure_streaks.is_empty(),
        "fixture precondition: no streak at start, got {initial:?}"
    );

    fail_guide_spawn(&state, "exec_guide_1", 1_000);
    fail_guide_spawn(&state, "exec_guide_2", 1_100);
    let raised = next_health_report(&sink).await;
    assert_eq!(raised.spawn_failure_streaks.len(), 1, "{raised:?}");
    assert_eq!(raised.spawn_failure_streaks[0].consecutive_failures, 2);
    assert_eq!(raised.issues[0].kind, PRE_START_FAILURE_STREAK_ISSUE_KIND);

    fail_guide_spawn(&state, "exec_guide_3", 1_200);
    let updated = next_health_report(&sink).await;
    assert_eq!(
        updated.spawn_failure_streaks[0].consecutive_failures, 3,
        "a further failure must push the live count, not leave the banner at the raise-time value: {updated:?}"
    );
    assert_eq!(updated.spawn_failure_streaks[0].latest_execution_id, "exec_guide_3");
    assert!(
        updated.issues[0].title.contains("3 consecutive failures"),
        "{:?}",
        updated.issues[0]
    );

    state
        .execution_coordinator
        .pre_start_streaks()
        .record_success(&codex_review_guide());
    let cleared = next_health_report(&sink).await;
    assert!(cleared.spawn_failure_streaks.is_empty(), "{cleared:?}");
    assert!(
        !cleared
            .issues
            .iter()
            .any(|issue| issue.kind == PRE_START_FAILURE_STREAK_ISSUE_KIND),
        "a success must clear the banner issue: {cleared:?}"
    );
}

/// Post-start driver failure streaks surface through the exact same
/// `spawn_failure_streaks` field and banner headline as pre-start streaks,
/// push live on `ExecutionTerminal` when raised/updated/cleared, and do not
/// broadcast for sub-threshold failures.
#[tokio::test]
async fn post_start_streak_alert_surfaces_in_health_report_and_pushes_on_terminal_events() {
    use boss_engine_runtime::pre_start_streak::POST_START_FAILURE_STREAK_ISSUE_KIND;
    use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, FailureStreakPhase};

    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db).id;
    let item_a = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, &product, "Item A").id;
    let item_b = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, &product, "Item B").id;

    let sink = subscribed_health_session(&state).await;
    let _broadcaster = state.spawn_spawn_streak_health_broadcaster();
    let initial = next_health_report(&sink).await;
    assert!(initial.spawn_failure_streaks.is_empty(), "{initial:?}");

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let record_failed = |item: &str, error: &str| -> String {
        let exec = state
            .work_db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(item)
                    .kind(ExecutionKind::Progression)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .start_progression_run_on_local_host(&exec.id, "progression-1", "/tmp/scratch", true)
            .unwrap();
        state
            .work_db
            .record_execution_launch_config(&exec.id, "agy", "gemini-4-carbon-low", None)
            .unwrap();
        state.work_db.fail_progression_execution(&exec.id, error).unwrap();
        exec.id
    };

    // 4 failures: below threshold -> no alert yet.
    for item in [&item_a, &item_b, &item_a, &item_b] {
        record_failed(item, "no disposition");
    }
    assert!(
        build_engine_health_report(&state).spawn_failure_streaks.is_empty(),
        "4 post-start failures must remain below threshold"
    );

    // 5th failure: `fail_progression_execution` publishes `ExecutionTerminal`,
    // waking the broadcaster and pushing the alert.
    let fifth = record_failed(&item_a, "no disposition");
    let raised = next_health_report(&sink).await;
    assert_eq!(raised.spawn_failure_streaks.len(), 1, "{raised:?}");
    let streak = &raised.spawn_failure_streaks[0];
    assert_eq!(streak.driver, "agy");
    assert_eq!(streak.worker_kind, "progression");
    assert_eq!(streak.phase, FailureStreakPhase::PostStart);
    assert_eq!(streak.consecutive_failures, 5);
    assert_eq!(streak.distinct_work_items, Some(2));
    assert_eq!(streak.latest_execution_id, fifth);
    assert_eq!(streak.latest_error, "no disposition");
    assert_eq!(raised.issues[0].kind, POST_START_FAILURE_STREAK_ISSUE_KIND);
    assert_eq!(raised.issues[0].severity, "error");
    assert!(
        raised.issues[0].title.contains("agy progression"),
        "{}",
        raised.issues[0].title
    );
    assert!(
        raised.issues[0].body.contains("no disposition"),
        "{}",
        raised.issues[0].body
    );

    // 6th failure pushes the updated count and newest error.
    let sixth = record_failed(&item_b, "allowlist denied tool");
    let updated = next_health_report(&sink).await;
    assert_eq!(updated.spawn_failure_streaks[0].consecutive_failures, 6);
    assert_eq!(updated.spawn_failure_streaks[0].latest_execution_id, sixth);
    assert_eq!(updated.spawn_failure_streaks[0].latest_error, "allowlist denied tool");

    // A successful run on `(agy, progression)` clears the alert and pushes.
    let ok_exec = state
        .work_db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&item_a)
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    state
        .work_db
        .start_progression_run_on_local_host(&ok_exec.id, "progression-1", "/tmp/scratch", true)
        .unwrap();
    state
        .work_db
        .record_execution_launch_config(&ok_exec.id, "agy", "gemini-4-carbon-low", None)
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', finished_at = ?2 WHERE id = ?1",
            rusqlite::params![ok_exec.id, (now + 10).to_string()],
        )
        .unwrap();
    state.event_bus.publish(boss_event_bus::Event::ExecutionTerminal {
        execution_id: ok_exec.id,
        task_id: item_a,
        host_id: "local".to_owned(),
        pool_claim: None,
    });
    let cleared = next_health_report(&sink).await;
    assert!(cleared.spawn_failure_streaks.is_empty(), "{cleared:?}");
    assert!(
        !cleared
            .issues
            .iter()
            .any(|issue| issue.kind == POST_START_FAILURE_STREAK_ISSUE_KIND),
        "{cleared:?}"
    );
}
