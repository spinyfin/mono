//! Idle fallback uses the real engine state, durable waits and probe transport.
//! Only tmux I/O is replaced. No installed app, provider, or production socket.
use super::*;
use crate::app::probes::ProbeOrigin;
use boss_engine_completion::wait_registry::DeclareWaitInput;
use boss_engine_runtime::events_socket::IncomingHookEvent;
use boss_protocol::{StopReason, WorkerActivity, WorkerEvent};

const SLOT: u8 = 6;
const FLAG: &str = "declared_wait_resume";

struct PausedRead {
    runner: Arc<tmux_stub::RecordingPaneRunner>,
    pause: Arc<tmux_stub::ProbePause>,
    first: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl boss_tmux::CommandRunner for PausedRead {
    async fn run(
        &self,
        program: &std::path::Path,
        args: &[std::ffi::OsString],
        cwd: Option<&std::path::Path>,
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        if self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.pause.entered.notify_one();
            self.pause.resume.notified().await;
        }
        boss_tmux::CommandRunner::run(self.runner.as_ref(), program, args, cwd).await
    }
    async fn run_with_stdin(
        &self,
        program: &std::path::Path,
        args: &[std::ffi::OsString],
        cwd: Option<&std::path::Path>,
        stdin: &[u8],
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        boss_tmux::CommandRunner::run_with_stdin(self.runner.as_ref(), program, args, cwd, stdin).await
    }
}

fn stopped() -> WorkerEvent {
    WorkerEvent::Stop {
        session_id: "wait-session".into(),
        stop_hook_active: false,
        stop_reason: StopReason::Completed,
    }
}

fn prompt(text: &str) -> WorkerEvent {
    WorkerEvent::UserPromptSubmit {
        session_id: "wait-session".into(),
        prompt: text.into(),
    }
}

fn declare(state: &ServerState, run: &str, now: i64, duration: u64, proposal: &str) -> String {
    state
        .wait_registry
        .declare_with(
            DeclareWaitInput::builder()
                .execution_id(run)
                .reason("Bazel or CI result")
                .duration_secs(duration)
                .now_epoch_secs(now)
                .proposal_id(proposal)
                .build(),
        )
        .unwrap()
        .wait_id
        .unwrap()
}

fn fixture() -> (
    Arc<ServerState>,
    tempfile::TempDir,
    String,
    Arc<tmux_stub::RecordingPaneRunner>,
) {
    let (state, dir) = test_server_state_with_fakes();
    let run = register_idle_worker_with_driver(&state, SLOT, Some("codex"));
    let runner = install_live_tmux_delivery(&state, &run, SLOT, "wait-worker");
    state.live_worker_states.apply_event(SLOT, &stopped());
    assert!(state.live_worker_states.wait_resume_token(&run).is_some());
    assert!(state.feature_flags.is_enabled(FLAG));
    (state, dir, run, runner)
}

fn resume_record(state: &ServerState, wait: &str) -> boss_work_db::WaitResumeRecord {
    state.work_db.wait_resume_record(wait).unwrap().expect("wake record")
}

async fn ingress(state: &Arc<ServerState>, run: &str, event: WorkerEvent) {
    dispatch_live_worker_state(state, &IncomingHookEvent::for_test(event, Some(run.into()), None)).await;
}

#[tokio::test(start_paused = true)]
async fn idle_before_expiry_resumes_once_at_the_deadline_without_another_stop() {
    let (state, _dir, run, runner) = fixture();
    let deadline = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&state, &run, deadline - 180, 180, "first");
    state.resume_expired_wait(&run, deadline - 1).await;
    assert!(!runner.wrote_text());
    assert!(state.work_db.wait_resume_record(&wait).unwrap().is_none());
    state.resume_expired_wait(&run, deadline).await;
    assert_eq!(runner.text_writes().len(), 1);
    assert_eq!(runner.escape_presses(), 0);
    assert_eq!(resume_record(&state, &wait).state, "written");
    assert_eq!(
        state.work_db.latest_declared_wait(&run).unwrap().unwrap().expires_at,
        deadline
    );
    state.live_worker_states.reconcile_declared_waits(deadline);
    assert_eq!(
        state.live_worker_states.get(SLOT).unwrap().activity,
        WorkerActivity::WaitOverdue,
        "a pane write is not observed resumption and must not hide overdue status"
    );
    for _ in 0..3 {
        state.resume_expired_wait(&run, deadline).await;
    }
    assert_eq!(runner.text_writes().len(), 1);
    ingress(&state, &run, prompt(&runner.text_writes()[0])).await;
    assert_eq!(resume_record(&state, &wait).state, "resumed");
    ingress(&state, &run, stopped()).await;
    state.resume_expired_wait(&run, deadline).await;
    assert_eq!(runner.text_writes().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn first_idle_observation_after_expiry_prompts_without_a_grace_period() {
    let (state, _dir, run, runner) = fixture();
    state.live_worker_states.apply_event(SLOT, &prompt("work"));
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&state, &run, now - 180, 180, "first-late");
    state.resume_expired_wait(&run, now).await;
    assert!(!runner.wrote_text());
    ingress(&state, &run, stopped()).await;
    assert_eq!(runner.text_writes().len(), 1);
    assert_eq!(resume_record(&state, &wait).state, "written");
}

#[tokio::test(start_paused = true)]
async fn concurrent_sweeps_claim_one_effective_fallback() {
    let (state, _dir, run, runner) = fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&state, &run, now - 120, 120, "concurrent");
    tokio::join!(
        state.resume_expired_wait(&run, now),
        state.resume_expired_wait(&run, now),
        state.resume_expired_wait(&run, now)
    );
    assert_eq!(runner.text_writes().len(), 1);
    assert_eq!(runner.escape_presses(), 0);
    ingress(&state, &run, prompt(&runner.text_writes()[0])).await;
    assert_eq!(resume_record(&state, &wait).state, "resumed");
}

#[tokio::test(start_paused = true)]
async fn a_confirmed_prewrite_failure_retries_the_same_probe_on_the_next_observation() {
    let (state, _dir, run, runner) = fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&state, &run, now - 60, 60, "retry");
    // The session identity probe fails before any key write.
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(tmux_stub::fake_tmux([tmux_stub::failure("injected tmux availability failure")]).0);
    state.resume_expired_wait(&run, now).await;
    let failed = resume_record(&state, &wait);
    assert_eq!(failed.state, "queued");
    assert!(failed.detail.contains("before pane write"));
    assert!(!runner.wrote_text());
    *state.pane.delivery_tmux_override.write().unwrap() = Some(tmux_stub::tmux_with_runner(runner.clone()));
    state.resume_expired_wait(&run, now).await;
    assert_eq!(resume_record(&state, &wait).probe_id, failed.probe_id);
    assert_eq!(runner.text_writes().len(), 1);
    state.resume_expired_wait(&run, now).await;
    assert_eq!(runner.text_writes().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn renewal_invalidates_an_unwritten_fallback_and_keeps_the_new_deadline() {
    let (state, _dir, run, runner) = fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let old = declare(&state, &run, now - 60, 60, "old");
    // No mapped pane is a retryable refusal, not a successful wake.
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(tmux_stub::fake_tmux([tmux_stub::failure("temporarily unavailable")]).0);
    state.resume_expired_wait(&run, now).await;
    let old_probe = resume_record(&state, &old).probe_id.unwrap();
    let new = declare(&state, &run, now, 180, "renewed");
    *state.pane.delivery_tmux_override.write().unwrap() = Some(tmux_stub::tmux_with_runner(runner.clone()));
    state.resume_expired_wait(&run, now).await;
    assert!(!runner.wrote_text());
    assert_eq!(
        state.probe_lifecycle_state(&old_probe),
        Some(ProbeDeliveryState::Dropped)
    );
    assert!(state.work_db.wait_resume_record(&new).unwrap().is_none());
    assert_eq!(
        state.work_db.latest_declared_wait(&run).unwrap().unwrap().expires_at,
        now + 180
    );
}

#[tokio::test(start_paused = true)]
async fn human_input_before_the_sweep_consumes_the_fallback() {
    let (state, _dir, run, runner) = fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&state, &run, now - 60, 60, "human");
    ingress(&state, &run, prompt("are you still waiting?")).await;
    assert_eq!(resume_record(&state, &wait).state, "resumed");
    ingress(&state, &run, stopped()).await;
    state.resume_expired_wait(&run, now).await;
    assert!(!runner.wrote_text());
}

#[tokio::test(start_paused = true)]
async fn held_completed_and_kill_switch_disabled_runs_are_not_prompted() {
    for mode in ["held", "completed", "disabled"] {
        let (state, _dir, run, runner) = fixture();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let wait = declare(&state, &run, now - 60, 60, mode);
        match mode {
            "held" => state.hold_registry.hold(&run, Some("owner inspection".into()), now),
            "completed" => {
                state
                    .work_db
                    .connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                        rusqlite::params![run],
                    )
                    .unwrap();
            }
            _ => state.feature_flags.set(FLAG, false).unwrap(),
        }
        state.resume_expired_wait(&run, now).await;
        assert!(!runner.wrote_text(), "{mode}");
        assert!(state.work_db.wait_resume_record(&wait).unwrap().is_none());
        if mode == "held" {
            state.hold_registry.release(&run);
            state.resume_expired_wait(&run, now).await;
            assert_eq!(runner.text_writes().len(), 1);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_native_wait_or_live_tool_is_never_interrupted() {
    let (state, _dir, run, runner) = fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&state, &run, now - 60, 60, "native");
    state.live_worker_states.apply_event(
        SLOT,
        &WorkerEvent::PreToolUse {
            session_id: "wait-session".into(),
            tool_name: "wait".into(),
            tool_input: serde_json::json!({}),
        },
    );
    state.resume_expired_wait(&run, now).await;
    assert!(runner.calls().is_empty());
    assert!(state.work_db.wait_resume_record(&wait).unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn adopted_idle_checkpoint_and_durable_wait_restore_fallback_eligibility() {
    let (before, _dir, run, _) = fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&before, &run, now - 180, 180, "adopted");
    let checkpoint = before.live_worker_states.semantic_progress_for_slot(SLOT).unwrap();
    let (after, _after_dir) = test_server_state_with_overrides(ServerStateOverrides {
        work_db: Some(before.work_db.as_ref().clone()),
        ..Default::default()
    });
    assert!(after.wait_registry.active(&run, now - 1).is_none());
    after.live_worker_states.register_spawn(SLOT, &run, "codex", 0, None);
    after.live_worker_states.seed_semantic_progress(SLOT, &checkpoint);
    let runner = install_live_tmux_delivery(&after, &run, SLOT, "wait-worker");
    after.resume_expired_wait(&run, now).await;
    assert_eq!(runner.text_writes().len(), 1);
    assert_eq!(resume_record(&after, &wait).state, "written");
    assert_eq!(after.wait_registry.total_granted_secs(&run), 180);
    // Restart during an uncertain write must not blindly submit it again.
    let (again, _again_dir) = test_server_state_with_overrides(ServerStateOverrides {
        work_db: Some(after.work_db.as_ref().clone()),
        ..Default::default()
    });
    again.live_worker_states.register_spawn(SLOT, &run, "codex", 0, None);
    again.live_worker_states.seed_semantic_progress(SLOT, &checkpoint);
    let runner = install_live_tmux_delivery(&again, &run, SLOT, "wait-worker");
    again.resume_expired_wait(&run, now).await;
    assert!(!runner.wrote_text());
}

#[tokio::test(start_paused = true)]
async fn delivery_rechecks_human_input_and_renewal_after_async_preparation() {
    for renew in [false, true] {
        let (state, _dir, run, runner) = fixture();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let wait = declare(&state, &run, now - 60, 60, "racing");
        // Pause the first terminal-liveness read, after the probe is reserved.
        let pause = Arc::new(tmux_stub::ProbePause::default());
        *state.pane.delivery_tmux_override.write().unwrap() = Some(
            boss_tmux::Tmux::with_runner_and_socket(
                "/usr/bin/tmux",
                Arc::new(PausedRead {
                    runner: runner.clone(),
                    pause: pause.clone(),
                    first: std::sync::atomic::AtomicBool::new(true),
                }),
                boss_tmux::TEST_SOCKET_PATH,
            )
            .unwrap(),
        );
        tokio::join!(state.resume_expired_wait(&run, now), async {
            pause.entered.notified().await;
            if renew {
                declare(&state, &run, now, 180, "race-renewed");
            } else {
                ingress(&state, &run, prompt("continue")).await;
            }
            pause.resume.notify_one();
        });
        *state.pane.delivery_tmux_override.write().unwrap() = Some(tmux_stub::tmux_with_runner(runner.clone()));
        state.resume_expired_wait(&run, now).await;
        assert!(!runner.wrote_text());
        let record = resume_record(&state, &wait);
        if !renew {
            assert_eq!(record.state, "resumed");
        }
        // Reservation itself revalidates the renewed deadline/activity token.
        assert!(state.try_reserve_probe_for_delivery(&run, None, 0).is_none());
        assert!(
            !state.has_in_flight_probe(&run),
            "a cancelled preflight must release the delivery slot"
        );
        assert!(!state.has_pending_probe(&run));
    }
}

#[tokio::test(start_paused = true)]
async fn the_existing_completion_recheck_uses_the_idle_fallback() {
    use boss_observation_contracts::CompletionRequests;
    let (state, _dir, run, runner) = fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&state, &run, now - 180, 180, "recheck");
    assert_eq!(
        state.completion_handler.recheck_for_pr(&run).await,
        boss_engine_completion::StopOutcome::AwaitingInput
    );
    // Join the same delivery path rather than waiting on a wall-clock timer.
    state.resume_expired_wait(&run, now).await;
    assert_eq!(runner.text_writes().len(), 1);
    let probe = state
        .probe_record(resume_record(&state, &wait).probe_id.as_deref().unwrap())
        .unwrap();
    assert!(matches!(probe.origin, ProbeOrigin::WaitResume(_)));
}

#[tokio::test(start_paused = true)]
async fn restart_recovers_a_confirmed_unwritten_delivery_without_a_new_stop() {
    let (before, _dir, run, runner) = fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare(&before, &run, now - 60, 60, "restart-unwritten");
    *before.pane.delivery_tmux_override.write().unwrap() =
        Some(tmux_stub::fake_tmux([tmux_stub::failure("availability failed before text write")]).0);
    before.resume_expired_wait(&run, now).await;
    assert_eq!(resume_record(&before, &wait).state, "queued");
    assert!(!runner.wrote_text());
    let checkpoint = before.live_worker_states.semantic_progress_for_slot(SLOT).unwrap();
    let (after, _after_dir) = test_server_state_with_overrides(ServerStateOverrides {
        work_db: Some(before.work_db.as_ref().clone()),
        ..Default::default()
    });
    after.live_worker_states.register_spawn(SLOT, &run, "codex", 0, None);
    after.live_worker_states.seed_semantic_progress(SLOT, &checkpoint);
    let runner = install_live_tmux_delivery(&after, &run, SLOT, "wait-worker");
    after.resume_expired_wait(&run, now).await;
    after.resume_expired_wait(&run, now).await;
    assert_eq!(runner.text_writes().len(), 1);
    assert_eq!(resume_record(&after, &wait).state, "written");
}
