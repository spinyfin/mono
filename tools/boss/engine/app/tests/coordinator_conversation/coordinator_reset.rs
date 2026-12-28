// Tests for `FrontendRequest::RecreateCoordinator`: the handoff wait must be
// detached from the connection's read loop, wired to the same `Notify` the
// handoff writer fires, and report a missing handoff on the original request
// id before replacing the session when the grace period expires.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use boss_tmux::{CommandOutput, CommandRunner, Tmux};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::app::{coordinator_handoff, sessions};
use boss_protocol::CoordinatorRecreateReason;

const TOKEN: &str = "token";

mod authorization;
mod chat;
mod chat_parity;
mod codex_switch;
mod device_instances;
mod latency;
mod size_rotation;
mod startup_attach;

/// Models a live coordinator tmux server: answers the read-only probes,
/// records every call, and adopts the spawn token of a `new-session` so a
/// replacement is observable the way a real server would show it.
#[derive(bon::Builder)]
struct LiveCoordinatorRunner {
    #[builder(default = StdMutex::new(std::process::id().to_string()))]
    pane_pid: StdMutex<String>,
    #[builder(default = StdMutex::new(TOKEN.to_owned()))]
    token: StdMutex<String>,
    #[builder(default)]
    options: StdMutex<BTreeMap<String, String>>,
    #[builder(default)]
    calls: StdMutex<Vec<Vec<String>>>,
    #[builder(default)]
    faults: StdMutex<DeliveryFaults>,
    /// `list-sessions` rows reported beside the main coordinator's.
    #[builder(default)]
    extra_sessions: StdMutex<String>,
}

/// Inbox delivery failure modes the runner can be told to simulate.
#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct DeliveryFaults {
    /// Every inbox delivery fails with this reason, the way a missing
    /// registration or an expired delivery deadline would.
    fail: Option<String>,
    /// `deliver_accepted` accepts the frame but its confirmation never
    /// resolves, the way a held or lost frame would.
    hold_confirmation: bool,
    authorization_turn_end: Arc<tokio::sync::Notify>,
    confirmation_failure: bool,
    /// How long any command addressed to the retired `-L boss` server hangs.
    legacy_delay: Duration,
    legacy_absent: bool,
    /// Every pane reports as exited, the way `remain-on-exit` leaves it.
    pane_dead: bool,
    /// Override the raw `#{pane_dead}` output (e.g. to simulate an unexpected value).
    pane_dead_value: Option<String>,
    socket_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

impl Default for LiveCoordinatorRunner {
    fn default() -> Self {
        Self::builder().build()
    }
}

#[async_trait::async_trait]
impl CommandRunner for LiveCoordinatorRunner {
    async fn run(&self, _: &Path, args: &[OsString], _: Option<&Path>) -> std::io::Result<CommandOutput> {
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        self.calls.lock().unwrap().push(args.clone());
        let mut success = true;
        let mut stderr = String::new();
        if args.first().map(String::as_str) == Some("-L") {
            let delay = self.faults.lock().unwrap().legacy_delay;
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        if args.first().map(String::as_str) == Some("-L") && self.faults.lock().unwrap().legacy_absent {
            return Ok(CommandOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "no server running".into(),
            });
        }
        let gate = if args.first().map(String::as_str) == Some("-S") {
            self.faults.lock().unwrap().socket_gate.take()
        } else {
            None
        };
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        let stdout = match args.get(2).map(String::as_str) {
            Some("list-sessions") => format!("boss-coordinator\t\n{}", self.extra_sessions.lock().unwrap()),
            Some("show-environment") => format!("BOSS_SPAWN_TOKEN={}\n", self.token.lock().unwrap()),
            Some("display-message") => match args.last().map(String::as_str) {
                Some("#{pane_pid}") => self.pane_pid.lock().unwrap().clone(),
                Some("#{pane_id}") => "%7\n".to_owned(),
                Some("#{pane_dead}") => {
                    let faults = self.faults.lock().unwrap();
                    if let Some(value) = faults.pane_dead_value.clone() {
                        format!("{value}\n")
                    } else if faults.pane_dead {
                        "1\n".to_owned()
                    } else {
                        "0\n".to_owned()
                    }
                }
                _ => "0\n".to_owned(),
            },
            Some("new-session") => {
                if let Some(token) = args.windows(2).find_map(|pair| {
                    pair[0]
                        .eq("-e")
                        .then(|| pair[1].strip_prefix("BOSS_SPAWN_TOKEN="))
                        .flatten()
                }) {
                    *self.token.lock().unwrap() = token.to_owned();
                }
                String::new()
            }
            Some("show-options") => {
                let key = match args.get(3).map(String::as_str) {
                    Some("-s") => format!("server:{}", args[5]),
                    Some("-v") => format!("session:{}:{}", args[5], args[6]),
                    other => panic!("unexpected show-options scope: {other:?}, args={args:?}"),
                };
                match self.options.lock().unwrap().get(&key) {
                    Some(value) => format!("{value}\n"),
                    None => {
                        success = false;
                        stderr = "invalid option".to_owned();
                        String::new()
                    }
                }
            }
            Some("set-option") => {
                let mut index = 2;
                let mut options = self.options.lock().unwrap();
                while index < args.len() {
                    let (key, value_index) = match args.get(index + 1).map(String::as_str) {
                        Some("-s") => (format!("server:{}", args[index + 2]), index + 3),
                        Some("-t") => (format!("session:{}:{}", args[index + 2], args[index + 3]), index + 4),
                        Some("-g") => (format!("global:{}", args[index + 2]), index + 3),
                        other => panic!("unexpected set-option scope: {other:?}, args={args:?}"),
                    };
                    options.insert(key, args[value_index].clone());
                    index = value_index + 1;
                    if index < args.len() {
                        index += 1;
                    }
                }
                String::new()
            }
            _ => String::new(),
        };
        Ok(CommandOutput {
            success,
            code: Some(if success { 0 } else { 1 }),
            stdout,
            stderr,
        })
    }

    async fn run_with_stdin(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        _: &[u8],
    ) -> std::io::Result<CommandOutput> {
        self.run(program, args, cwd).await
    }
}

#[async_trait::async_trait]
impl boss_engine_runtime::coordinator_tmux::inbox::HandoffDelivery for LiveCoordinatorRunner {
    async fn deliver(&self, _: &Tmux, _: &boss_work_db::CoordinatorTmuxRecord, prompt: &str) -> anyhow::Result<()> {
        if let Some(reason) = self.faults.lock().unwrap().fail.clone() {
            self.calls
                .lock()
                .unwrap()
                .push(vec!["inbox".into(), prompt.into(), "failed".into()]);
            anyhow::bail!("{reason}");
        }
        self.calls
            .lock()
            .unwrap()
            .push(vec!["inbox".into(), prompt.into(), "delivered".into()]);
        Ok(())
    }

    async fn deliver_accepted<'a>(
        &'a self,
        tmux: &'a Tmux,
        record: &'a boss_work_db::CoordinatorTmuxRecord,
        prompt: &str,
        guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> anyhow::Result<boss_engine_runtime::coordinator_tmux::inbox::PendingConfirmation> {
        self.deliver(tmux, record, prompt).await?;
        drop(guard);
        if self.faults.lock().unwrap().hold_confirmation {
            return Ok(Box::pin(std::future::pending()));
        }
        let faults = self.faults.lock().unwrap();
        if faults.confirmation_failure {
            return Ok(Box::pin(async { anyhow::bail!("inbox refused delivery") }));
        }
        let ended = faults.authorization_turn_end.clone();
        Ok(Box::pin(async move {
            Ok(Box::pin(async move { ended.notified().await })
                as boss_engine_runtime::coordinator_tmux::inbox::PendingTurnEnd)
        }))
    }
}

impl LiveCoordinatorRunner {
    /// Delivered inbox prompts that begin with `marker`.
    fn inbox_prompts(&self, marker: &str) -> Vec<String> {
        self.calls()
            .iter()
            .filter(|c| c.first().map(String::as_str) == Some("inbox") && c[2] == "delivered")
            .map(|c| c[1].clone())
            .filter(|prompt| prompt.starts_with(marker))
            .collect()
    }

    /// The reset request reached the coordinator's inbox.
    fn prompted(&self) -> bool {
        !self.inbox_prompts("[Boss reset request").is_empty()
    }

    /// The handoff write credential reached the coordinator's inbox.
    fn credential_prompted(&self) -> bool {
        !self.inbox_prompts("[Boss handoff authorization").is_empty()
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    fn position(&self, verb: &str) -> Option<usize> {
        self.calls()
            .iter()
            .position(|c| c.get(2).map(String::as_str) == Some(verb))
    }
}

struct Fixture {
    state: TestServer,
    sink: Arc<SessionSink>,
    runner: Arc<LiveCoordinatorRunner>,
    session_dir: PathBuf,
    _dir: tempfile::TempDir,
}

async fn fixture(timeout: Duration) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let runner = Arc::new(LiveCoordinatorRunner::default());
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
            .coordinator_handoff_timeout(timeout)
            .coordinator_handoff_delivery(runner.clone())
            .coordinator_tmux(
                Tmux::with_runner_and_socket("/usr/bin/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap(),
            )
            .coordinator_working_directory(session_dir.clone())
            .build(),
    )
    .unwrap();
    // These tests exercise the terminal backend, so pin the native chat flag off.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG, false)
        .unwrap();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", TOKEN, "opus", None)
        .unwrap();
    state.work_db.record_coordinator_tmux_session_created(TOKEN).unwrap();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: "/nonexistent/tmux".into(),
        version: boss_tmux::MINIMUM_VERSION,
    };
    let sink = make_session_sink();
    state.register_app_session("session-app".into(), sink.clone()).await;
    Fixture {
        state,
        sink,
        runner,
        session_dir,
        _dir: temp,
    }
}

#[tokio::test]
async fn coordinator_pid_refresh_works_without_app_and_clears_stale_pid() {
    let f = fixture(Duration::from_secs(1)).await;
    f.state.clear_app_session().await;
    f.state.clear_boss_pid();
    let tmux = f.state.tmux_from_program("/usr/bin/tmux".into()).unwrap();
    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    sessions::refresh_coordinator_pid(&f.state, &tmux, &record).await;
    assert_eq!(f.state.current_boss_pid(), Some(std::process::id() as libc::pid_t));
    let mut ctx = dispatch(&f.state, &f.sink, "write-without-app");
    ctx.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_set_coordinator_handoff(
        ctx,
        FrontendRequest::SetCoordinatorHandoff {
            body: "preserve context while the app is closed".to_owned(),
            authorization: f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap(),
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&f.sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));
    *f.runner.pane_pid.lock().unwrap() = "0".to_owned();
    sessions::refresh_coordinator_pid(&f.state, &tmux, &record).await;
    assert_eq!(f.state.current_boss_pid(), None);
}

#[tokio::test]
async fn handoff_show_only_reads_without_minting_or_delivering_authorization() {
    let f = fixture(Duration::from_secs(1)).await;
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    f.state.work_db.clear_coordinator_handoff_authorization().unwrap();
    f.state
        .work_db
        .set_coordinator_handoff("rolling brief", TOKEN, 1)
        .unwrap();
    for _ in 0..4 {
        let mut ctx = dispatch(&f.state, &f.sink, "read-handoff");
        ctx.peer_pid = Some(std::process::id() as libc::pid_t);
        coordinator_handoff::handle_get_coordinator_handoff(
            ctx,
            FrontendRequest::GetCoordinatorHandoff { redeliver: false },
        )
        .await;
        let (_, response) = next_event(&f.sink).await;
        let FrontendEvent::CoordinatorHandoffResult {
            handoff: Some(handoff),
            authorization_delivery: None,
            ..
        } = response
        else {
            panic!("expected a read without a delivery report, got {response:?}");
        };
        assert_eq!(handoff.body, "rolling brief");
        assert!(f.state.work_db.coordinator_handoff_authorization().unwrap().is_none());
        assert!(
            f.runner.calls().is_empty(),
            "a read must not call the delivery transport"
        );
        assert!(
            f.state
                .coordinator
                .authorization_delivery_pending
                .lock()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn handoff_show_recovers_authorization_only_through_main_session_inbox() {
    let f = fixture(Duration::from_secs(1)).await;
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let authorization = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    let mut ctx = dispatch(&f.state, &f.sink, "read-handoff");
    ctx.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_get_coordinator_handoff(
        ctx,
        FrontendRequest::GetCoordinatorHandoff { redeliver: true },
    )
    .await;
    let (_, response) = next_event(&f.sink).await;
    let FrontendEvent::CoordinatorHandoffResult {
        handoff: None,
        authorization_delivery: Some(delivery),
        ..
    } = &response
    else {
        panic!("expected an empty handoff with a delivery report, got {response:?}");
    };
    assert!(delivery.requested, "{delivery:?}");
    assert!(
        delivery.detail.contains("written to the main session's inbox socket"),
        "{delivery:?}"
    );
    assert!(!format!("{response:?}").contains(&authorization));
    wait_for_credential_prompt(&f.runner).await;
    assert!(
        f.runner
            .calls()
            .iter()
            .any(|call| call.first().is_some_and(|v| v == "inbox") && call[1].contains(&authorization))
    );
    let prompt = &f.runner.inbox_prompts("[Boss handoff authorization")[0];
    let id = authorization_id_from_prompt(prompt).to_owned();
    assert!(
        authorization::verify(&f.state, &id, true).await,
        "delivered authorization id must verify"
    );
    assert!(!verify_pending(&f.state, "forged").await);
}

fn authorization_id_from_prompt(prompt: &str) -> &str {
    prompt
        .strip_prefix("[Boss handoff authorization id=")
        .and_then(|rest| rest.split(']').next())
        .expect("authorization prompt must carry an id")
}

fn request_id_from_reset_prompt(prompt: &str) -> &str {
    prompt
        .strip_prefix("[Boss reset request id=")
        .and_then(|rest| rest.split(']').next())
        .expect("reset request prompt must carry an id")
}

async fn verify_pending(state: &TestServer, pending_id: &str) -> bool {
    let sink = make_session_sink();
    let mut ctx = dispatch(state, &sink, "verify");
    ctx.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_verify_coordinator_reset_request(
        ctx,
        FrontendRequest::VerifyCoordinatorResetRequest {
            authorization: false,
            request_id: pending_id.to_owned(),
        },
    )
    .await;
    match next_event(&sink).await.1 {
        FrontendEvent::CoordinatorResetRequestStatus { pending } => pending,
        other => panic!("expected CoordinatorResetRequestStatus, got {other:?}"),
    }
}

fn dispatch(state: &TestServer, sink: &Arc<SessionSink>, request_id: &str) -> Dispatch {
    state.dispatch_ctx(sink, "session-app", request_id)
}

fn reset_request() -> FrontendRequest {
    FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::OperatorReset,
        force_without_handoff: false,
    }
}

async fn next_event(sink: &SessionSink) -> (String, FrontendEvent) {
    let envelope = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .expect("an event must arrive")
        .expect("sink must stay open");
    (envelope.request_id.unwrap_or_default(), envelope.payload)
}

async fn wait_for_prompt(runner: &LiveCoordinatorRunner) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runner.prompted() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the reset must send its handoff prompt");
}

async fn wait_for_credential_prompt(runner: &LiveCoordinatorRunner) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runner.credential_prompted() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the credential must reach the coordinator's inbox");
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

/// Answers the app-side attach request a coordinator attach sends, so the
/// attach flow under test completes the way it does with a live app.
async fn acknowledge_attach(state: &TestServer, sink: &SessionSink) -> String {
    let (request_id, event) = next_event(sink).await;
    let FrontendEvent::EngineRequest {
        request_id,
        request: EngineToAppRequest::AttachCoordinatorPane(attach),
    } = event
    else {
        panic!("expected the coordinator attach request (reply {request_id}), got {event:?}")
    };
    state
        .deliver_app_response(
            "session-app",
            &request_id,
            EngineToAppResponse::AttachCoordinatorPane {
                result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
            },
        )
        .await;
    attach.spawn_token
}

#[tokio::test]
async fn surviving_coordinator_without_authorization_can_reset_with_fresh_handoff() {
    let Fixture {
        state,
        sink,
        runner,
        session_dir,
        _dir,
    } = fixture(Duration::from_secs(30)).await;
    state.work_db.clear_coordinator_handoff_authorization().unwrap();
    assert!(state.work_db.coordinator_handoff_authorization().unwrap().is_none());

    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "reset-1"), reset_request()).await;
    wait_for_prompt(&runner).await;
    let authorization = state
        .work_db
        .coordinator_handoff_authorization()
        .unwrap()
        .expect("reset must mint a credential when the surviving record has none");
    assert!(
        runner
            .calls()
            .iter()
            .any(|call| call.first().is_some_and(|v| v == "inbox") && call[1].contains(&authorization)),
        "the reset request must carry the minted credential"
    );

    let write_sink = make_session_sink();
    state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&state, &write_sink, "write-1");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- facts preserved across the upgrade".to_owned(),
            authorization,
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));

    let mut completion_seen = false;
    let (request_id, request) = loop {
        let (reply_id, event) = next_event(&sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, "reset-1");
                completion_seen = true;
            }
            FrontendEvent::EngineRequest { request_id, request } => break (request_id, request),
            other => panic!("expected the coordinator attach request, got {other:?}"),
        }
    };
    let EngineToAppRequest::AttachCoordinatorPane(attach) = request else {
        panic!("expected AttachCoordinatorPane, got {request:?}")
    };
    assert_ne!(attach.spawn_token, TOKEN);
    let brief = std::fs::read_to_string(
        session_dir
            .join(".claude")
            .join(boss_engine_runtime::coordinator_handoff::START_BRIEF_FILENAME),
    )
    .unwrap();
    assert!(brief.contains("- facts preserved across the upgrade"), "{brief}");
    state
        .deliver_app_response(
            "session-app",
            &request_id,
            EngineToAppResponse::AttachCoordinatorPane {
                result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
            },
        )
        .await;
    if !completion_seen {
        let (reply_id, event) = next_event(&sink).await;
        assert!(matches!(event, FrontendEvent::CoordinatorRecreated), "got {event:?}");
        assert_eq!(reply_id, "reset-1");
    }
}

#[tokio::test]
async fn handoff_show_mints_authorization_for_a_surviving_pre_auth_coordinator() {
    let f = fixture(Duration::from_secs(1)).await;
    f.state.work_db.clear_coordinator_handoff_authorization().unwrap();
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut ctx = dispatch(&f.state, &f.sink, "read-handoff");
    ctx.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_get_coordinator_handoff(
        ctx,
        FrontendRequest::GetCoordinatorHandoff { redeliver: true },
    )
    .await;
    assert!(matches!(
        next_event(&f.sink).await.1,
        FrontendEvent::CoordinatorHandoffResult {
            handoff: None,
            authorization_delivery: Some(boss_protocol::CoordinatorHandoffAuthorizationDelivery {
                requested: true,
                ..
            }),
            ..
        }
    ));
    wait_for_credential_prompt(&f.runner).await;
    let authorization = f
        .state
        .work_db
        .coordinator_handoff_authorization()
        .unwrap()
        .expect("show from coordinator ancestry must mint a missing credential");
    wait_until("confirmed delivery must be recorded against the live session", || {
        f.state
            .work_db
            .coordinator_handoff_authorization_delivered_to(TOKEN)
            .unwrap()
    })
    .await;
    assert!(
        f.runner
            .calls()
            .iter()
            .any(|call| call.first().is_some_and(|v| v == "inbox") && call[1].contains(&authorization))
    );

    let write_sink = make_session_sink();
    let mut write_dispatch = dispatch(&f.state, &write_sink, "write-after-show");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- bootstrapped after show".to_owned(),
            authorization,
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));
}

#[tokio::test]
async fn timeout_is_reported_on_the_original_request_without_blocking_the_handler() {
    let Fixture {
        state,
        sink,
        runner,
        _dir,
        ..
    } = fixture(Duration::from_millis(300)).await;

    // The handler must return while the handoff wait is still pending.
    tokio::time::timeout(
        Duration::from_millis(200),
        sessions::handle_recreate_coordinator(dispatch(&state, &sink, "reset-1"), reset_request()),
    )
    .await
    .expect("the handler must not await the handoff wait inline");
    wait_for_prompt(&runner).await;

    // A duplicate reset is refused instead of stacking another wait.
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "reset-2"), reset_request()).await;
    let (request_id, event) = next_event(&sink).await;
    assert_eq!(request_id, "reset-2");
    let FrontendEvent::Error { message } = event else {
        panic!("expected Error, got {event:?}")
    };
    assert!(
        message.starts_with("recreate_coordinator:") && message.contains("already in progress"),
        "{message}"
    );

    // Engine requests have priority in SessionSink, so the attachment may
    // overtake the warning. Both must be delivered, with their own identities.
    let first = next_event(&sink).await;
    let second = next_event(&sink).await;
    let (warning, attachment) = if matches!(first.1, FrontendEvent::Error { .. }) {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(warning.0, "reset-1");
    let FrontendEvent::Error { message } = warning.1 else {
        panic!("missing timeout warning");
    };
    assert!(message.contains("no fresh handoff was written"), "{message}");
    let FrontendEvent::EngineRequest {
        request_id,
        request: EngineToAppRequest::AttachCoordinatorPane(attach),
    } = attachment.1
    else {
        panic!("expected replacement attachment");
    };
    assert_ne!(attach.spawn_token, TOKEN);
    assert!(runner.position("if-shell").unwrap() < runner.position("new-session").unwrap());
    assert!(
        runner.position("send-keys").is_none(),
        "the composer must stay untouched"
    );
    state
        .deliver_app_response(
            "session-app",
            &request_id,
            EngineToAppResponse::AttachCoordinatorPane {
                result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
            },
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("reset must finish after attachment");
}

#[tokio::test]
async fn handoff_write_through_the_handler_replaces_the_coordinator() {
    let Fixture {
        state,
        sink,
        runner,
        session_dir,
        _dir,
    } = fixture(Duration::from_secs(30)).await;
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "reset-1"), reset_request()).await;
    wait_for_prompt(&runner).await;
    // The wait must still be pending: nothing is reported yet.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), sink.next())
            .await
            .is_err(),
        "no reply may precede the handoff write"
    );
    assert!(runner.position("new-session").is_none());

    let write_sink = make_session_sink();
    state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&state, &write_sink, "write-1");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- fresh facts".to_owned(),
            authorization: state.work_db.coordinator_handoff_authorization().unwrap().unwrap(),
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;

    // The replacement is attached through the app: the only frame the app sees
    // is the attach request for the new session, never an Error.
    // The reset also gets a correlated completion reply (so the app settles its
    // retry ledger); its order relative to the attach request is not fixed.
    let mut completion_seen = false;
    let (request_id, request) = loop {
        let (reply_id, event) = next_event(&sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, "reset-1", "completion must echo the request id");
                completion_seen = true;
            }
            FrontendEvent::EngineRequest { request_id, request } => break (request_id, request),
            other => panic!("expected the coordinator attach request, got {other:?}"),
        }
    };
    let EngineToAppRequest::AttachCoordinatorPane(attach) = request else {
        panic!("expected AttachCoordinatorPane, got {request:?}")
    };
    assert_ne!(
        attach.spawn_token, TOKEN,
        "the replacement must mint a fresh spawn token"
    );
    let record = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(record.spawn_token, attach.spawn_token);
    assert_eq!(record.spawn_state, "created");
    assert_eq!(attach.session_name, "boss-coordinator");

    // Old session killed, then the replacement created.
    let kill = runner.position("if-shell").expect("the old session is killed");
    let new = runner.position("new-session").expect("a replacement is created");
    assert!(
        kill < new,
        "the old session must be killed before the replacement exists"
    );

    // The replacement's start brief carries the handoff that just landed.
    let brief = std::fs::read_to_string(
        session_dir
            .join(".claude")
            .join(boss_engine_runtime::coordinator_handoff::START_BRIEF_FILENAME),
    )
    .unwrap();
    assert!(brief.contains("- fresh facts"), "{brief}");
    assert!(
        runner
            .calls()
            .iter()
            .any(|c| c.iter().any(|a| a.contains("coordinator-input'/initial-prompt.py"))),
        "the new session must be launched with the brief as its initial prompt"
    );

    let delivered = std::fs::read_to_string(
        session_dir
            .with_extension("coordinator-input")
            .join("initial-prompt.txt"),
    )
    .unwrap();
    assert!(delivered.starts_with(&brief));
    let authorization = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    assert!(delivered.contains(&authorization));
    assert!(!brief.contains(&authorization));

    // The app acknowledging the viewer completes the reset, with no error.
    state
        .deliver_app_response(
            "session-app",
            &request_id,
            EngineToAppResponse::AttachCoordinatorPane {
                result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
            },
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.coordinator.attached_spawn_token.lock().unwrap().as_deref() != Some(attach.spawn_token.as_str()) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the new session must be recorded as attached");
    if !completion_seen {
        let (reply_id, event) = next_event(&sink).await;
        assert!(matches!(event, FrontendEvent::CoordinatorRecreated), "got {event:?}");
        assert_eq!(reply_id, "reset-1", "completion must echo the request id");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), sink.next())
            .await
            .is_err(),
        "a successful reset sends no further frame after its completion reply"
    );
}

/// Reads frames until `matches` accepts one, within five seconds.
async fn read_frame_where(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    matches: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0, "connection closed");
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            if matches(&frame) {
                return frame;
            }
        }
    })
    .await
    .expect("expected frame must arrive")
}

async fn send_frame(writer: &mut tokio::net::unix::OwnedWriteHalf, request_id: &str, payload: serde_json::Value) {
    let line = serde_json::json!({ "request_id": request_id, "payload": payload }).to_string();
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.write_all(b"\n").await.unwrap();
    writer.flush().await.unwrap();
}

/// A pending reset must not stall the connection's read loop: an independent
/// request is answered and the app's reply to an engine-to-app request is
/// routed while the handoff wait is still running.
#[tokio::test]
async fn pending_reset_does_not_stall_the_connection_read_loop() {
    let Fixture {
        state, runner, _dir, ..
    } = fixture(Duration::from_millis(1500)).await;
    let (engine_side, app_side) = tokio::net::UnixStream::pair().unwrap();
    let conn = tokio::spawn(handle_frontend_connection(engine_side, state.clone(), None));
    let (read_half, mut writer) = app_side.into_split();
    let mut reader = BufReader::new(read_half);

    send_frame(
        &mut writer,
        "register",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;
    read_frame_where(&mut reader, |f| f["payload"]["type"] == "app_session_registered").await;

    // An engine-to-app request is outstanding on this connection.
    let pending = tokio::spawn({
        let state = state.clone();
        async move {
            state
                .send_to_app(
                    EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
                        run_id: "run-test".into(),
                        slot_id: 1,
                    }),
                    Duration::from_secs(10),
                )
                .await
        }
    });
    let outstanding = read_frame_where(&mut reader, |f| {
        f["payload"]["type"] == "engine_request" && f["payload"]["request"]["kind"] == "detach_worker_pane"
    })
    .await;
    let outstanding_id = outstanding["payload"]["request_id"].as_str().unwrap().to_owned();

    let started = std::time::Instant::now();
    send_frame(&mut writer, "reset-1", serde_json::to_value(reset_request()).unwrap()).await;
    wait_for_prompt(&runner).await;
    eprintln!("isolated reset RPC to prompt: {}ms", started.elapsed().as_millis());
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(
        state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    );

    // A second, independent request is served while the reset waits.
    send_frame(
        &mut writer,
        "version-check",
        serde_json::json!({"type": "get_engine_version"}),
    )
    .await;
    read_frame_where(&mut reader, |f| {
        f["request_id"] == "version-check" && f["payload"]["type"] == "engine_version_result"
    })
    .await;

    // The app's reply to the outstanding engine request is routed too.
    send_frame(
        &mut writer,
        "app-reply",
        serde_json::to_value(FrontendRequest::EngineResponse {
            request_id: outstanding_id,
            response: EngineToAppResponse::DetachWorkerPane {
                result: Ok(boss_protocol::DetachWorkerPaneResult {}),
            },
        })
        .unwrap(),
    )
    .await;
    let response = tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .expect("the engine response must reach the waiting send_to_app")
        .unwrap();
    assert!(response.is_ok(), "{response:?}");

    // All of that happened before the reset gave up.
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert!(
        state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    );

    // The reset still reports on its own request id once the wait times out.
    let reply = read_frame_where(&mut reader, |f| f["request_id"] == "reset-1").await;
    assert_eq!(reply["payload"]["type"], "error");
    let message = reply["payload"]["message"].as_str().unwrap();
    assert!(message.contains("no fresh handoff was written"), "{message}");

    drop(writer);
    let _ = tokio::time::timeout(Duration::from_secs(2), conn).await;
}

/// A coordinator session that outlived the deploy introducing handoff
/// authorization (or any engine restart) has no credential and was never
/// briefed with one. Re-association at app registration must mint and deliver
/// it, exactly once, and a later reset request must carry that same
/// credential so the surviving session can write a fresh handoff.
#[tokio::test]
async fn adopted_coordinator_from_before_authorization_receives_its_credential_and_reset_requests() {
    let Fixture {
        state,
        sink,
        runner,
        session_dir,
        _dir,
    } = fixture(Duration::from_secs(30)).await;
    // The record predates authorization: no credential row, nothing briefed.
    state.work_db.clear_coordinator_handoff_authorization().unwrap();
    assert!(state.work_db.coordinator_handoff_authorization().unwrap().is_none());
    assert!(
        !state
            .work_db
            .coordinator_handoff_authorization_delivered_to(TOKEN)
            .unwrap()
    );

    // The engine restarted and the app registered: the live session is adopted.
    let attach = tokio::spawn(sessions::attach_coordinator_to_registered_app(state.clone()));
    assert_eq!(
        acknowledge_attach(&state, &sink).await,
        TOKEN,
        "adoption keeps the surviving session"
    );
    attach.await.unwrap();
    wait_for_credential_prompt(&runner).await;
    let authorization = state
        .work_db
        .coordinator_handoff_authorization()
        .unwrap()
        .expect("adoption must mint a credential for a pre-authorization session");
    let credential_prompts = runner.inbox_prompts("[Boss handoff authorization");
    assert_eq!(credential_prompts.len(), 1, "{credential_prompts:?}");
    assert!(credential_prompts[0].contains(&authorization));
    assert!(
        runner.position("send-keys").is_none(),
        "the credential never goes through the composer"
    );
    wait_until("confirmed delivery must be recorded against the live session", || {
        state
            .work_db
            .coordinator_handoff_authorization_delivered_to(TOKEN)
            .unwrap()
    })
    .await;

    // A second registration (app relaunch) re-adopts the same session and
    // must not queue the credential again.
    let attach = tokio::spawn(sessions::attach_coordinator_to_registered_app(state.clone()));
    assert_eq!(acknowledge_attach(&state, &sink).await, TOKEN);
    attach.await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(runner.inbox_prompts("[Boss handoff authorization").len(), 1);

    // A reset is requested: the request carries the credential the session already holds.
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "reset-1"), reset_request()).await;
    wait_for_prompt(&runner).await;
    let reset_prompts = runner.inbox_prompts("[Boss reset request");
    assert_eq!(reset_prompts.len(), 1, "{reset_prompts:?}");
    assert!(
        reset_prompts[0].contains(&format!("--authorization {authorization} -")),
        "{reset_prompts:?}"
    );
    let reset_id = request_id_from_reset_prompt(&reset_prompts[0]).to_owned();
    assert!(verify_pending(&state, &reset_id).await, "pending reset id must verify");
    assert!(!verify_pending(&state, "forged").await);
    assert_eq!(
        state.work_db.coordinator_handoff_authorization().unwrap().unwrap(),
        authorization,
        "the reset must not rotate the credential the session was briefed with"
    );

    // The surviving session writes with it and the reset proceeds on that write.
    let write_sink = make_session_sink();
    state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&state, &write_sink, "write-1");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- facts from the session that outlived the upgrade".to_owned(),
            authorization,
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));
    let mut completion_seen = false;
    let replacement = loop {
        let (reply_id, event) = next_event(&sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, "reset-1");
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
                break attach.spawn_token;
            }
            other => panic!("expected the replacement attach request, got {other:?}"),
        }
    };
    assert_ne!(replacement, TOKEN);
    let brief = std::fs::read_to_string(
        session_dir
            .join(".claude")
            .join(boss_engine_runtime::coordinator_handoff::START_BRIEF_FILENAME),
    )
    .unwrap();
    assert!(
        brief.contains("- facts from the session that outlived the upgrade"),
        "{brief}"
    );
    // The replacement was briefed with its own credential, so adopting it
    // later must not redeliver either.
    assert!(
        state
            .work_db
            .coordinator_handoff_authorization_delivered_to(&replacement)
            .unwrap()
    );
    if !completion_seen {
        let (reply_id, event) = next_event(&sink).await;
        assert!(matches!(event, FrontendEvent::CoordinatorRecreated), "got {event:?}");
        assert_eq!(reply_id, "reset-1");
    }
}

/// When the request cannot be delivered, the app's error must say which step
/// failed and why, verbatim from the engine, rather than
/// only "could not deliver" and a forced reset.
#[tokio::test]
async fn reset_delivery_failure_names_the_failing_step_and_reason() {
    let Fixture {
        state,
        sink,
        runner,
        _dir,
        ..
    } = fixture(Duration::from_secs(30)).await;
    runner.faults.lock().unwrap().fail =
        Some("no Claude inbox registration under coordinator pane process 4242".to_owned());
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "reset-1"), reset_request()).await;
    let (request_id, event) = next_event(&sink).await;
    assert_eq!(request_id, "reset-1");
    let FrontendEvent::Error { message } = event else {
        panic!("expected Error, got {event:?}")
    };
    assert_eq!(
        message,
        "recreate_coordinator: coordinator did not receive the handoff request: inbox delivery failed: \
         no Claude inbox registration under coordinator pane process 4242. The coordinator session is still running."
    );
    assert!(
        runner.position("if-shell").is_none(),
        "the session must be left running"
    );
    assert!(runner.position("new-session").is_none());
    wait_until("a failed delivery must release the reset", || {
        !state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    })
    .await;
    // The step label distinguishes a transport failure from a credential one.
    assert!(!message.contains("could not be minted"));
}

/// `boss handoff show --redeliver` is the coordinator's on-demand credential path. Its
/// response must say the redelivery failed and why, not silently log it, and
/// a later attempt must be able to try again.
#[tokio::test]
async fn handoff_show_reports_a_failed_credential_redelivery() {
    let f = fixture(Duration::from_secs(1)).await;
    f.state.work_db.clear_coordinator_handoff_authorization().unwrap();
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    f.runner.faults.lock().unwrap().fail = Some(
        "coordinator prompt delivery deadline (15s) expired while connecting to the coordinator's inbox socket"
            .to_owned(),
    );
    for attempt in 0..2 {
        let mut ctx = dispatch(&f.state, &f.sink, "read-handoff");
        ctx.peer_pid = Some(std::process::id() as libc::pid_t);
        coordinator_handoff::handle_get_coordinator_handoff(
            ctx,
            FrontendRequest::GetCoordinatorHandoff { redeliver: true },
        )
        .await;
        let (_, response) = next_event(&f.sink).await;
        let FrontendEvent::CoordinatorHandoffResult {
            handoff: None,
            authorization_delivery: Some(delivery),
            ..
        } = &response
        else {
            panic!("attempt {attempt}: expected a delivery report, got {response:?}");
        };
        assert!(!delivery.requested, "attempt {attempt}: {delivery:?}");
        assert!(
            delivery
                .detail
                .contains("delivering the credential to the coordinator's inbox"),
            "attempt {attempt}: {delivery:?}"
        );
        assert!(
            delivery.detail.contains("expired while connecting"),
            "attempt {attempt}: {delivery:?}"
        );
        let authorization = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
        assert!(!format!("{response:?}").contains(&authorization));
        assert!(
            !f.state
                .work_db
                .coordinator_handoff_authorization_delivered_to(TOKEN)
                .unwrap()
        );
    }
    // A human terminal without coordinator ancestry gets no delivery report.
    let mut ctx = dispatch(&f.state, &f.sink, "read-handoff-human");
    ctx.peer_pid = None;
    coordinator_handoff::handle_get_coordinator_handoff(
        ctx,
        FrontendRequest::GetCoordinatorHandoff { redeliver: true },
    )
    .await;
    assert!(matches!(
        next_event(&f.sink).await.1,
        FrontendEvent::CoordinatorHandoffResult {
            handoff: None,
            authorization_delivery: None,
            ..
        }
    ));
}

/// A predecessor's unconfirmed credential delivery must not suppress the
/// replacement session's own: the pending state is keyed to the session it
/// targets, not global.
#[tokio::test]
async fn a_pending_delivery_to_a_replaced_session_does_not_suppress_its_replacement() {
    let f = fixture(Duration::from_secs(1)).await;
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    f.runner.faults.lock().unwrap().hold_confirmation = true;
    let show = |request_id: &'static str| {
        let mut ctx = dispatch(&f.state, &f.sink, request_id);
        ctx.peer_pid = Some(std::process::id() as libc::pid_t);
        coordinator_handoff::handle_get_coordinator_handoff(
            ctx,
            FrontendRequest::GetCoordinatorHandoff { redeliver: true },
        )
    };
    show("show-a").await;
    next_event(&f.sink).await;
    assert_eq!(f.runner.inbox_prompts("[Boss handoff authorization").len(), 1);

    // A repeat for the same session within the window coalesces.
    show("show-a-again").await;
    let (_, response) = next_event(&f.sink).await;
    let FrontendEvent::CoordinatorHandoffResult {
        authorization_delivery: Some(delivery),
        ..
    } = &response
    else {
        panic!("expected a delivery report, got {response:?}");
    };
    assert!(
        delivery.requested && delivery.detail.contains("already pending"),
        "{delivery:?}"
    );
    assert_eq!(f.runner.inbox_prompts("[Boss handoff authorization").len(), 1);

    // Session A is replaced by B while A's confirmation is still outstanding.
    const REPLACEMENT: &str = "token-b";
    f.state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", REPLACEMENT, "opus", None)
        .unwrap();
    f.state
        .work_db
        .record_coordinator_tmux_session_created(REPLACEMENT)
        .unwrap();
    *f.runner.token.lock().unwrap() = REPLACEMENT.to_owned();
    show("show-b").await;
    let (_, response) = next_event(&f.sink).await;
    let FrontendEvent::CoordinatorHandoffResult {
        authorization_delivery: Some(delivery),
        ..
    } = &response
    else {
        panic!("expected a delivery report, got {response:?}");
    };
    assert!(
        delivery.requested && !delivery.detail.contains("already pending"),
        "{delivery:?}"
    );
    let prompts = f.runner.inbox_prompts("[Boss handoff authorization");
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    let credential_b = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    assert!(prompts[1].contains(&credential_b), "{prompts:?}");
}

fn state_bound_to(socket: Option<PathBuf>, temp: &Path) -> TestServer {
    let mut work = boss_engine_runtime::config::WorkConfig::builder()
        .cwd(temp.to_path_buf())
        .db_path(temp.join("state.db"))
        .build();
    work.frontend_socket_path = socket;
    TestServer::from_runtime_config(
        Arc::new(RuntimeConfig::from_parts(work, None)),
        None,
        None,
        ServerStateOverrides::builder().build(),
    )
    .unwrap()
}

#[tokio::test]
async fn non_production_engine_resolves_a_session_directory_beside_its_own_state() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("boss-test-abc.sock");
    let expected_dir = temp.path().join("boss-test-abc.boss-session");
    assert!(
        !expected_dir.exists(),
        "fixture session directory should not exist before resolution"
    );
    let state = state_bound_to(Some(socket.clone()), temp.path());

    let dir = state.coordinator_session_directory().unwrap();
    assert_eq!(dir, expected_dir);
    assert!(
        dir.is_dir(),
        "engine must create the fixture session directory so engine-only fixtures can start a coordinator"
    );
    let production = boss_engine_runtime::coordinator_tmux::coordinator_working_directory().unwrap();
    assert_ne!(
        dir, production,
        "a non-production engine must never use the production session directory"
    );
    assert_eq!(
        state.coordinator_engine_socket(),
        Some(socket.as_path()),
        "the coordinator session must be pointed at the engine that launched it"
    );
}

#[tokio::test]
async fn production_socket_keeps_the_production_session_directory_and_exports_no_socket() {
    let temp = tempfile::tempdir().unwrap();
    let production_dir = boss_engine_runtime::coordinator_tmux::coordinator_working_directory().unwrap();
    let production_socket = boss_log_files::default_frontend_socket_path().unwrap();
    let state = state_bound_to(Some(production_socket), temp.path());

    assert_eq!(state.coordinator_session_directory().unwrap(), production_dir);
    assert_eq!(state.coordinator_engine_socket(), None);
}

#[tokio::test]
async fn coordinator_reattach_and_reset_after_app_restart_propagate_current_app_pid() {
    let f = fixture(Duration::from_millis(50)).await;
    f.runner.faults.lock().unwrap().fail = Some("inbox idle".to_owned());

    let mut exited_app = std::process::Command::new("/usr/bin/true")
        .spawn()
        .expect("spawn exited app stand-in");
    let stale_app_pid = exited_app.id() as libc::pid_t;
    let _ = exited_app.wait();
    let current_app_pid = std::process::id() as libc::pid_t;
    assert_ne!(stale_app_pid, current_app_pid);

    f.state.set_app_pid(stale_app_pid);
    let reattach_sink = make_session_sink();
    let mut register_ctx = dispatch(&f.state, &reattach_sink, "register-restarted-app");
    register_ctx.session_id = "session-restarted-app".to_owned();
    register_ctx.peer_pid = Some(current_app_pid);
    sessions::handle_register_app_session(register_ctx, FrontendRequest::RegisterAppSession).await;
    assert_eq!(f.state.current_app_pid(), Some(current_app_pid));

    let expected_pid_str = current_app_pid.to_string();
    let stale_pid_str = stale_app_pid.to_string();
    wait_until(
        "re-registration must refresh session-scoped BOSS_APP_PID for new coordinator panes",
        || {
            f.runner.calls().iter().any(|call| {
                call.get(2..)
                    == Some(
                        &[
                            "set-environment".to_owned(),
                            "-t".to_owned(),
                            "boss-coordinator".to_owned(),
                            "BOSS_APP_PID".to_owned(),
                            expected_pid_str.clone(),
                        ][..],
                    )
            })
        },
    )
    .await;

    // Drain events from `handle_register_app_session` until the coordinator attach request arrives,
    // then acknowledge it so the next reset sees the registered app session cleanly.
    loop {
        match next_event(&reattach_sink).await.1 {
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(_),
            } => {
                f.state
                    .deliver_app_response(
                        "session-restarted-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
                break;
            }
            _ => continue,
        }
    }

    let mut reset_ctx = dispatch(&f.state, &reattach_sink, "reset-after-app-restart");
    reset_ctx.session_id = "session-restarted-app".to_owned();
    reset_ctx.peer_pid = Some(current_app_pid);
    sessions::handle_recreate_coordinator(
        reset_ctx,
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: TOKEN.to_owned(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;

    wait_until(
        "coordinator reset must spawn new-session with current BOSS_APP_PID",
        || {
            f.runner
                .calls()
                .iter()
                .any(|call| call.get(2).map(String::as_str) == Some("new-session"))
        },
    )
    .await;
    let new_session = f
        .runner
        .calls()
        .into_iter()
        .find(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .expect("new-session call");
    assert!(
        new_session
            .windows(2)
            .any(|pair| pair[0] == "-e" && pair[1] == format!("BOSS_APP_PID={expected_pid_str}")),
        "new coordinator session must receive current app pid: {new_session:?}"
    );
    assert!(
        !new_session
            .iter()
            .any(|arg| arg.contains(&format!("BOSS_APP_PID={stale_pid_str}"))),
        "new coordinator session must never receive stale app pid: {new_session:?}"
    );
}

#[tokio::test]
async fn coordinator_attach_and_reset_pin_live_app_pid_when_startup_app_pid_is_unset() {
    let f = fixture(Duration::from_millis(50)).await;
    f.runner.faults.lock().unwrap().fail = Some("inbox idle".to_owned());

    // Starting state when `current_parent_pid()` discarded an exited startup
    // `BOSS_APP_PID` (or none was set): no trust root is pinned yet.
    assert_eq!(f.state.current_app_pid(), None);

    let current_app_pid = std::process::id() as libc::pid_t;

    // An autonomous caller must not be able to claim the unset app trust root.
    let mut worker_proc = boss_engine_runtime::test_support::spawn_group_leader_sleeper();
    let worker_pid = worker_proc.id() as libc::pid_t;
    f.state.worker_registry.register(worker_pid, "exec_worker".to_owned());
    let worker_sink = make_session_sink();
    let mut worker_ctx = dispatch(&f.state, &worker_sink, "register-worker");
    worker_ctx.session_id = "session-worker".to_owned();
    worker_ctx.peer_pid = Some(worker_pid);
    sessions::handle_register_app_session(worker_ctx, FrontendRequest::RegisterAppSession).await;
    assert!(
        matches!(next_event(&worker_sink).await.1, FrontendEvent::Error { .. }),
        "worker caller must be rejected from RegisterAppSession"
    );
    assert_eq!(
        f.state.current_app_pid(),
        None,
        "rejected autonomous registration must leave app_pid unset"
    );
    f.state.worker_registry.unregister(worker_pid);

    // The live app registers: trust root pins to the observed peer pid.
    let app_sink = make_session_sink();
    let mut register_ctx = dispatch(&f.state, &app_sink, "register-live-app");
    register_ctx.session_id = "session-live-app".to_owned();
    register_ctx.peer_pid = Some(current_app_pid);
    sessions::handle_register_app_session(register_ctx, FrontendRequest::RegisterAppSession).await;
    assert_eq!(f.state.current_app_pid(), Some(current_app_pid));

    // Once pinned, a different live process must be rejected rather than
    // hitting the permissive `None` branch.
    let hijacker_sink = make_session_sink();
    let mut hijacker_ctx = dispatch(&f.state, &hijacker_sink, "register-hijacker");
    hijacker_ctx.session_id = "session-hijacker".to_owned();
    hijacker_ctx.peer_pid = Some(worker_pid);
    sessions::handle_register_app_session(hijacker_ctx, FrontendRequest::RegisterAppSession).await;
    assert!(
        matches!(next_event(&hijacker_sink).await.1, FrontendEvent::Error { .. }),
        "different live peer must be rejected after initial app pin"
    );
    assert_eq!(f.state.current_app_pid(), Some(current_app_pid));
    worker_proc.kill().expect("kill helper process");
    worker_proc.wait().expect("reap helper process");

    let expected_pid_str = current_app_pid.to_string();
    wait_until(
        "initial registration from unset app_pid must propagate BOSS_APP_PID to coordinator attach",
        || {
            f.runner.calls().iter().any(|call| {
                call.get(2..)
                    == Some(
                        &[
                            "set-environment".to_owned(),
                            "-t".to_owned(),
                            "boss-coordinator".to_owned(),
                            "BOSS_APP_PID".to_owned(),
                            expected_pid_str.clone(),
                        ][..],
                    )
            })
        },
    )
    .await;

    loop {
        match next_event(&app_sink).await.1 {
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(_),
            } => {
                f.state
                    .deliver_app_response(
                        "session-live-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
                break;
            }
            _ => continue,
        }
    }

    let mut reset_ctx = dispatch(&f.state, &app_sink, "reset-after-initial-pin");
    reset_ctx.session_id = "session-live-app".to_owned();
    reset_ctx.peer_pid = Some(current_app_pid);
    sessions::handle_recreate_coordinator(
        reset_ctx,
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: TOKEN.to_owned(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;

    wait_until(
        "coordinator reset must spawn new-session with pinned BOSS_APP_PID",
        || {
            f.runner
                .calls()
                .iter()
                .any(|call| call.get(2).map(String::as_str) == Some("new-session"))
        },
    )
    .await;
    let new_session = f
        .runner
        .calls()
        .into_iter()
        .find(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .expect("new-session call");
    assert!(
        new_session
            .windows(2)
            .any(|pair| pair[0] == "-e" && pair[1] == format!("BOSS_APP_PID={expected_pid_str}")),
        "new coordinator session must receive pinned app pid: {new_session:?}"
    );
}
