//! End-to-end tests for `coordinator_autocompact` and `coordinator_size_rotation`
//! (R8 steps 1 and 2) using a fake coordinator usage source for context readings
//! and the injected tmux/inbox runner.

use super::*;
use boss_engine_runtime::coordinator_tmux::inbox::COORDINATOR_AUTO_COMPACT_WINDOW;
use boss_engine_runtime::coordinator_tmux::size_rotation::{
    COORDINATOR_SIZE_ROTATION_FAILURE_BACKOFF, COORDINATOR_SIZE_ROTATION_MIN_INTERVAL,
    COORDINATOR_SIZE_ROTATION_THRESHOLD_TOKENS,
};
use boss_engine_runtime::coordinator_usage::{
    CoordinatorUsageCollection, CoordinatorUsageContext, CoordinatorUsageRecorder, CoordinatorUsageSource,
    LiveCoordinatorContextReading,
};
use boss_feature_flags::{
    COORDINATOR_AUTOCOMPACT_EXPERIMENT, COORDINATOR_SIZE_ROTATION_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG,
};

struct FakeContextUsageSource {
    reading: StdMutex<Option<i64>>,
}

impl FakeContextUsageSource {
    fn new(observed_context_tokens: Option<i64>) -> Self {
        Self {
            reading: StdMutex::new(observed_context_tokens),
        }
    }

    fn set(&self, observed_context_tokens: Option<i64>) {
        *self.reading.lock().unwrap() = observed_context_tokens;
    }
}

#[async_trait::async_trait]
impl CoordinatorUsageSource for FakeContextUsageSource {
    fn source_name(&self) -> &'static str {
        "fake_context_source"
    }

    async fn collect(&self, context: &CoordinatorUsageContext) -> CoordinatorUsageCollection {
        let observed = *self.reading.lock().unwrap();
        let live_context =
            context
                .live_record
                .as_ref()
                .zip(observed)
                .map(|(rec, tokens)| LiveCoordinatorContextReading {
                    spawn_token: rec.spawn_token.clone(),
                    observed_context_tokens: tokens,
                });
        CoordinatorUsageCollection {
            live_context,
            ..CoordinatorUsageCollection::default()
        }
    }
}

#[derive(bon::Builder)]
struct RotationFixture {
    state: TestServer,
    sink: Arc<SessionSink>,
    runner: Arc<LiveCoordinatorRunner>,
    usage_source: Arc<FakeContextUsageSource>,
    session_dir: PathBuf,
    _dir: tempfile::TempDir,
}

async fn rotation_fixture(enrolled_arms: Option<&str>, initial_context: Option<i64>) -> RotationFixture {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let runner = Arc::new(LiveCoordinatorRunner::default());
    let usage_source = Arc::new(FakeContextUsageSource::new(initial_context));
    let recorder = Arc::new(CoordinatorUsageRecorder::new(usage_source.clone()));
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = TestServer::from_runtime_config(
        cfg,
        None,
        None,
        ServerStateOverrides::builder()
            .coordinator_handoff_timeout(Duration::from_secs(2))
            .coordinator_handoff_delivery(runner.clone())
            .coordinator_tmux(
                Tmux::with_runner_and_socket("/usr/bin/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap(),
            )
            .coordinator_working_directory(session_dir.clone())
            .coordinator_usage_recorder(recorder)
            .build(),
    )
    .unwrap();
    // Size rotation and auto-compact apply to the terminal coordinator; pin
    // the native chat flag off so recreate stays on tmux instead of Chat preflight.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG, false)
        .unwrap();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_experiment_arms(
            "boss-coordinator",
            TOKEN,
            "opus",
            None,
            enrolled_arms,
        )
        .unwrap();
    state.work_db.record_coordinator_tmux_session_created(TOKEN).unwrap();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: "/nonexistent/tmux".into(),
        version: boss_tmux::MINIMUM_VERSION,
    };
    let sink = make_session_sink();
    state.register_app_session("session-app".into(), sink.clone()).await;
    RotationFixture {
        state,
        sink,
        runner,
        usage_source,
        session_dir,
        _dir: temp,
    }
}

fn new_session_commands(runner: &LiveCoordinatorRunner) -> Vec<String> {
    runner
        .calls()
        .into_iter()
        .filter(|args| args.get(2).map(String::as_str) == Some("new-session"))
        .filter_map(|args| args.last().cloned())
        .collect()
}

async fn wait_for_prompt_count(runner: &LiveCoordinatorRunner, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while runner.inbox_prompts("[Boss reset request").len() < expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("expected inbox handoff prompt to be delivered");
}

/// Waits for both the correlated `CoordinatorRecreated` reply and the priority
/// `AttachCoordinatorPane` request (which may arrive in either order on the
/// shared test sink) and acknowledges the attach so the detached reset task
/// finishes cleanly.
async fn await_recreate_and_ack_attach(state: &TestServer, sink: &SessionSink, expected_reply_id: &str) -> String {
    let mut completion_seen = false;
    let mut attached_token = None;
    while !completion_seen || attached_token.is_none() {
        let (reply_id, event) = next_event(sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, expected_reply_id);
                completion_seen = true;
            }
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(attach),
            } => {
                state
                    .deliver_app_response(
                        "session-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
                attached_token = Some(attach.spawn_token);
            }
            other => panic!("expected CoordinatorRecreated or AttachCoordinatorPane, got {other:?}"),
        }
    }
    attached_token.unwrap()
}

fn spawn_ack_attach(state: &TestServer, sink: &Arc<SessionSink>) -> tokio::task::JoinHandle<String> {
    let state = state.clone();
    let sink = sink.clone();
    tokio::spawn(async move { acknowledge_attach(&state, &sink).await })
}

#[tokio::test]
async fn manual_reset_applies_coordinator_autocompact_window_and_clears_it_when_disabled() {
    let f = rotation_fixture(Some("{}"), None).await;
    f.state
        .feature_flags
        .set(COORDINATOR_AUTOCOMPACT_EXPERIMENT, true)
        .unwrap();

    // Operator reset applies the flag at once on the replacement session.
    sessions::handle_recreate_coordinator(
        dispatch(&f.state, &f.sink, "reset-on"),
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: TOKEN.into(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;
    let attached_on = await_recreate_and_ack_attach(&f.state, &f.sink, "reset-on").await;

    let cmds = new_session_commands(&f.runner);
    assert_eq!(cmds.len(), 1);
    assert!(
        cmds[0].contains(&format!("--autocompact '{COORDINATOR_AUTO_COMPACT_WINDOW}'")),
        "treated reset must pass --autocompact '150k': {}",
        cmds[0]
    );
    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(attached_on, record.spawn_token);
    assert_eq!(
        record.experiment_arms.as_deref(),
        Some(r#"{"coordinator_autocompact":"treatment"}"#)
    );
    wait_until("first reset finishes", || {
        !f.state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    })
    .await;

    // Turning the flag off and resetting restores the default launch line.
    f.state
        .feature_flags
        .set(COORDINATOR_AUTOCOMPACT_EXPERIMENT, false)
        .unwrap();
    sessions::handle_recreate_coordinator(
        dispatch(&f.state, &f.sink, "reset-off"),
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: record.spawn_token,
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;
    let attached_off = await_recreate_and_ack_attach(&f.state, &f.sink, "reset-off").await;

    let cmds = new_session_commands(&f.runner);
    assert_eq!(cmds.len(), 2);
    assert!(
        !cmds[1].contains("--autocompact"),
        "control reset must omit --autocompact: {}",
        cmds[1]
    );
    let restored = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(attached_off, restored.spawn_token);
    assert_eq!(restored.experiment_arms.as_deref(), Some("{}"));
}

#[tokio::test]
async fn size_rotation_rotates_through_handoff_when_fake_context_passes_threshold_and_respects_min_interval() {
    let f = rotation_fixture(
        Some(r#"{"coordinator_size_rotation":"treatment"}"#),
        Some(COORDINATOR_SIZE_ROTATION_THRESHOLD_TOKENS),
    )
    .await;
    f.state
        .feature_flags
        .set(COORDINATOR_SIZE_ROTATION_EXPERIMENT, true)
        .unwrap();
    let tmux = f.state.tmux_from_program("/usr/bin/tmux".into()).unwrap();

    // At exactly 150,000 tokens (not strictly past threshold): must not rotate.
    f.state.sync_coordinator_usage_best_effort(None).await;
    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let min_secs = COORDINATOR_SIZE_ROTATION_MIN_INTERVAL.as_secs() as i64;
    // Past the live session's minimum age, so only the threshold decides.
    let t0 = record.spawned_at.unwrap() + min_secs;
    assert!(
        sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux.clone(), &record, t0).is_none(),
        "context at 150k must not rotate"
    );

    // Fake context passes 150k: triggers handoff rotation with ContextSizeRotation.
    f.usage_source.set(Some(COORDINATOR_SIZE_ROTATION_THRESHOLD_TOKENS + 1));
    f.state.sync_coordinator_usage_best_effort(None).await;
    let handle = sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux.clone(), &record, t0)
        .expect("context past 150k must start rotation");

    // Wait for the inbox handoff prompt, then simulate the coordinator writing a fresh handoff.
    wait_for_prompt_count(&f.runner, 1).await;
    let prompts = f.runner.inbox_prompts("[Boss reset request");
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("context size passed the rotation threshold"),
        "handoff prompt must name context-size rotation: {}",
        prompts[0]
    );
    f.state
        .work_db
        .set_coordinator_reset_notes(
            "kept across size rotation",
            TOKEN,
            boss_work_db::MAIN_COORDINATOR_INSTANCE_ID,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
    f.state.coordinator.handoff_written.notify_waiters();

    // Acknowledge the AttachCoordinatorPane pushed for the replacement session.
    let attach_task = spawn_ack_attach(&f.state, &f.sink);

    handle.await.unwrap();
    let attached_token = attach_task.await.unwrap();
    let rotated = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_ne!(rotated.spawn_token, TOKEN, "session must be replaced");
    assert_eq!(attached_token, rotated.spawn_token);
    assert_eq!(
        rotated.experiment_arms.as_deref(),
        Some(r#"{"coordinator_size_rotation":"treatment"}"#)
    );
    let brief = std::fs::read_to_string(f.session_dir.join(".claude/handoff-brief.txt")).unwrap();
    assert!(brief.contains("HANDOFF PRESENT"), "{brief}");
    assert!(brief.contains("kept across size rotation"), "{brief}");
    assert!(
        brief.contains("context size passed the rotation threshold"),
        "start brief must record the context-size rotation reason: {brief}"
    );
    assert!(
        !new_session_commands(&f.runner)[0].contains("--autocompact"),
        "size-rotation session must not pass --autocompact"
    );

    // Even if the replacement immediately reports >150k, min_interval blocks a loop.
    f.usage_source.set(Some(200_000));
    f.state.sync_coordinator_usage_best_effort(None).await;
    assert!(
        sessions::maybe_rotate_coordinator_for_context_size_at(
            f.state.clone(),
            tmux.clone(),
            &rotated,
            t0 + min_secs - 1,
        )
        .is_none(),
        "must not rotate again before min_interval elapses"
    );

    // Once min_interval has elapsed, another rotation is allowed.
    let second =
        sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux.clone(), &rotated, t0 + min_secs)
            .expect("rotation allowed after min_interval");
    wait_for_prompt_count(&f.runner, 2).await;
    f.state
        .work_db
        .set_coordinator_reset_notes(
            "second handoff",
            &rotated.spawn_token,
            boss_work_db::MAIN_COORDINATOR_INSTANCE_ID,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
    f.state.coordinator.handoff_written.notify_waiters();
    let second_attach = spawn_ack_attach(&f.state, &f.sink);
    second.await.unwrap();
    let second_attached = second_attach.await.unwrap();
    let third = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_ne!(third.spawn_token, rotated.spawn_token);
    assert_eq!(second_attached, third.spawn_token);
}

#[tokio::test]
async fn size_rotation_applies_at_next_session_honors_kill_switch_and_backs_off_on_delivery_failure() {
    // Session launched while flag was off (`{}`): flipping the flag on does not
    // rotate the pre-existing session until a manual reset enrolls the next one.
    let f = rotation_fixture(Some("{}"), Some(200_000)).await;
    f.state
        .feature_flags
        .set(COORDINATOR_SIZE_ROTATION_EXPERIMENT, true)
        .unwrap();
    f.state.sync_coordinator_usage_best_effort(None).await;
    let tmux = f.state.tmux_from_program("/usr/bin/tmux".into()).unwrap();
    let pre_existing = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert!(
        sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux.clone(), &pre_existing, 20_000)
            .is_none(),
        "turning coordinator_size_rotation on must not rotate an already-running unenrolled session"
    );

    // Manual reset enrolls the replacement session immediately.
    sessions::handle_recreate_coordinator(
        dispatch(&f.state, &f.sink, "enroll-reset"),
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: TOKEN.into(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;
    let attached_enrolled = await_recreate_and_ack_attach(&f.state, &f.sink, "enroll-reset").await;
    wait_until("enroll reset finishes", || {
        !f.state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    })
    .await;
    let enrolled = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(attached_enrolled, enrolled.spawn_token);
    assert_eq!(
        enrolled.experiment_arms.as_deref(),
        Some(r#"{"coordinator_size_rotation":"treatment"}"#)
    );
    f.state.sync_coordinator_usage_best_effort(None).await;
    let t1 = enrolled.spawned_at.unwrap() + COORDINATOR_SIZE_ROTATION_MIN_INTERVAL.as_secs() as i64;

    // Kill switch (master flag or experiment flag or lane preemption) halts rotation at once.
    f.state
        .feature_flags
        .set(COORDINATOR_AUTOCOMPACT_EXPERIMENT, true)
        .unwrap();
    assert!(
        sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux.clone(), &enrolled, t1).is_none(),
        "enabling coordinator_autocompact takes the lane and stops size rotation"
    );
    f.state
        .feature_flags
        .set(COORDINATOR_AUTOCOMPACT_EXPERIMENT, false)
        .unwrap();
    f.state.feature_flags.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
    assert!(
        sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux.clone(), &enrolled, t1).is_none(),
        "master switch stops size rotation immediately"
    );
    f.state.feature_flags.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();

    // Inbox delivery failure leaves the running session alive and engages failure backoff.
    f.runner.faults.lock().unwrap().fail = Some("coordinator mid-turn".into());
    let failed = sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux.clone(), &enrolled, t1)
        .expect("enrolled session with active flag attempts rotation");
    failed.await.unwrap();
    let still_alive = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(
        still_alive.spawn_token, enrolled.spawn_token,
        "delivery failure must leave the coordinator session running"
    );

    let backoff_secs = COORDINATOR_SIZE_ROTATION_FAILURE_BACKOFF.as_secs() as i64;
    assert!(
        sessions::maybe_rotate_coordinator_for_context_size_at(
            f.state.clone(),
            tmux.clone(),
            &enrolled,
            t1 + backoff_secs - 1,
        )
        .is_none(),
        "failure backoff must suppress immediate retries"
    );

    // Clearing the fault after backoff allows the retry to succeed.
    f.runner.faults.lock().unwrap().fail = None;
    let retried = sessions::maybe_rotate_coordinator_for_context_size_at(
        f.state.clone(),
        tmux.clone(),
        &enrolled,
        t1 + backoff_secs,
    )
    .expect("retry allowed after failure backoff");
    wait_for_prompt_count(&f.runner, 1).await;
    f.state
        .work_db
        .set_coordinator_reset_notes(
            "after backoff",
            &enrolled.spawn_token,
            boss_work_db::MAIN_COORDINATOR_INSTANCE_ID,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
    f.state.coordinator.handoff_written.notify_waiters();
    let retry_attach = spawn_ack_attach(&f.state, &f.sink);
    retried.await.unwrap();
    let retry_attached = retry_attach.await.unwrap();
    let replaced = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_ne!(replaced.spawn_token, enrolled.spawn_token);
    assert_eq!(retry_attached, replaced.spawn_token);
}

#[tokio::test]
async fn size_rotation_leaves_the_session_running_when_no_handoff_is_written() {
    let f = rotation_fixture(
        Some(r#"{"coordinator_size_rotation":"treatment"}"#),
        Some(COORDINATOR_SIZE_ROTATION_THRESHOLD_TOKENS + 1),
    )
    .await;
    f.state
        .feature_flags
        .set(COORDINATOR_SIZE_ROTATION_EXPERIMENT, true)
        .unwrap();
    f.state.sync_coordinator_usage_best_effort(None).await;
    let tmux = f.state.tmux_from_program("/usr/bin/tmux".into()).unwrap();
    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let t0 = record.spawned_at.unwrap() + COORDINATOR_SIZE_ROTATION_MIN_INTERVAL.as_secs() as i64;

    // The coordinator receives the handoff request but never writes a handoff.
    let handle = sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux.clone(), &record, t0)
        .expect("context past 150k starts rotation");
    handle.await.unwrap();

    let after = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(
        after.spawn_token, TOKEN,
        "an unattended rotation must not replace a coordinator that wrote no handoff"
    );
    assert!(
        new_session_commands(&f.runner).is_empty(),
        "no replacement session may be launched"
    );

    // The failure engages the backoff rather than retrying every tick.
    let backoff_secs = COORDINATOR_SIZE_ROTATION_FAILURE_BACKOFF.as_secs() as i64;
    assert!(
        sessions::maybe_rotate_coordinator_for_context_size_at(
            f.state.clone(),
            tmux.clone(),
            &record,
            t0 + backoff_secs - 1
        )
        .is_none(),
        "failure backoff must suppress immediate retries"
    );
}

#[tokio::test]
async fn size_rotation_waits_out_the_minimum_interval_after_the_session_was_spawned() {
    // The gate's in-memory cooldown is empty (as after an engine restart), but
    // the live record was spawned moments ago, so rotation is still blocked.
    let f = rotation_fixture(
        Some(r#"{"coordinator_size_rotation":"treatment"}"#),
        Some(COORDINATOR_SIZE_ROTATION_THRESHOLD_TOKENS + 1),
    )
    .await;
    f.state
        .feature_flags
        .set(COORDINATOR_SIZE_ROTATION_EXPERIMENT, true)
        .unwrap();
    f.state.sync_coordinator_usage_best_effort(None).await;
    let tmux = f.state.tmux_from_program("/usr/bin/tmux".into()).unwrap();
    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let spawned = record.spawned_at.unwrap();
    let min_secs = COORDINATOR_SIZE_ROTATION_MIN_INTERVAL.as_secs() as i64;
    assert!(
        sessions::maybe_rotate_coordinator_for_context_size_at(
            f.state.clone(),
            tmux.clone(),
            &record,
            spawned + min_secs - 1
        )
        .is_none(),
        "a session younger than the minimum interval must not rotate"
    );
    let handle =
        sessions::maybe_rotate_coordinator_for_context_size_at(f.state.clone(), tmux, &record, spawned + min_secs)
            .expect("rotation allowed once the session is old enough");
    handle.abort();
}
