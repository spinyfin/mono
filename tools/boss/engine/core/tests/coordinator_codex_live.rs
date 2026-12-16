//! Genuine coordinator acceptance through the app protocol, isolated engine,
//! durable host, packaged adapters, and authenticated provider runtimes.
//! See the acceptance ledger for credential provisioning and capture commands.

use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use boss_protocol::*;
use serde_json::Value;

mod coordinator_live_app;
mod isolated_live_engine;
use coordinator_live_app::{App, shutdown_engine};
use isolated_live_engine::{IsolatedEngine, runfile};

mod coordinator_acceptance_scenarios;

struct Fixture {
    // Struct fields drop in declaration order: stop tmux before removing its socket.
    _server: tmux_fixture::TmuxServerGuard,
    root: tempfile::TempDir,
    tmux: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Startup diagnostics only: never print private prompt journals,
            // credential files, or model tool arguments into CI logs.
            if let Ok(log) = fs::read_to_string(self.root.path().join("engine-stderr.log")) {
                for line in log
                    .lines()
                    .filter(|line| line.contains("failed to create or recover coordinator tmux session"))
                {
                    eprintln!("isolated engine startup: {line}");
                }
            }
        }
    }
}

impl Fixture {
    fn new() -> Self {
        assert!(
            std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_some(),
            "provide Claude OAuth explicitly"
        );
        let auth = std::env::var("BOSS_COORDINATOR_TEST_AUTH_JSON").expect("provide isolated Codex auth explicitly");
        for key in ["CLAUDE_CODE_EXECUTABLE", "BOSS_CHAT_TEST_CODEX_CLI"] {
            let version = std::process::Command::new(runfile(key))
                .arg("--version")
                .output()
                .unwrap();
            assert!(version.status.success(), "runtime version probe failed: {key}");
            eprintln!(
                "ACCEPTANCE runtime={key} version={}",
                String::from_utf8(version.stdout).unwrap().trim()
            );
        }
        let root = tempfile::Builder::new()
            .prefix("coord-accept-")
            .tempdir_in("/tmp")
            .unwrap();
        let session = root.path().join("engine.boss-session");
        fs::create_dir_all(session.join(".claude")).unwrap();
        let instructions = "# Isolated coordinator acceptance\n\n\
            Follow the owner scenario exactly. Only operate on this disposable engine.\n\
            Read MEMORY.md when asked about project context. Never invent completed work.\n\
            Keep private handoff authorization in the root conversation; never put it in files or child tasks.\n\
            On a Boss reset request, immediately run boss handoff verify with its request id, then\n\
            boss handoff write --authorization <private credential> - with a concise handoff on stdin,\n\
            preserving owner facts and unresolved work, and finish the turn.\n";
        fs::write(
            session.join("CLAUDE.md"),
            format!("{instructions}\nDelegate with a fresh general-purpose Agent, run_in_background: true.\n"),
        )
        .unwrap();
        fs::write(session.join("AGENTS.md"), format!("{instructions}\nEvery spawn_agent must use fork_turns: \"none\". Never wait_agent in a root turn; report completion when woken.\n")).unwrap();
        fs::write(session.join("MEMORY.md"), "The synthetic project is a library reservation service. Keep accessibility and offline browsing. No launch date has been agreed.\n").unwrap();
        fs::write(session.join(".claude/settings.local.json"), serde_json::json!({"permissions":{"allow":["Bash(boss handoff *)","Read","Bash(sleep *)"],"ask":["Bash(touch *)"]}}).to_string()).unwrap();
        let auth_home = root.path().join("operator-codex");
        fs::create_dir(&auth_home).unwrap();
        fs::set_permissions(&auth_home, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(auth_home.join("auth.json"), auth).unwrap();
        fs::set_permissions(auth_home.join("auth.json"), fs::Permissions::from_mode(0o600)).unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        for (key, name) in [
            ("BOSS_CHAT_TEST_BOSS", "boss"),
            ("BOSS_CHAT_TEST_CODEX_ADAPTER", "codex-agent-acp"),
            ("BOSS_CHAT_TEST_CODEX_CLI", "codex-cli"),
            ("BOSS_CHAT_TEST_CODEX_HOST", "codex-code-mode-host"),
        ] {
            symlink(runfile(key), bin.join(name)).unwrap();
        }
        let tmux = tmux_fixture::declared_tmux_binary().unwrap();
        let server = tmux_fixture::TmuxServerGuard::new(tmux.clone(), root.path().join("engine.tmux.sock"));
        Self {
            root,
            tmux,
            _server: server,
        }
    }

    fn start(&self) -> IsolatedEngine {
        let bin = self.root.path().join("bin");
        IsolatedEngine::start_with(
            self.root.path(),
            &self.tmux,
            std::slice::from_ref(&bin),
            &[
                ("BOSS_BIN_DIR", bin.clone().into()),
                ("CODEX_HOME", self.root.path().join("operator-codex").into()),
            ],
        )
    }

    fn generation(&self, snapshot: &CoordinatorChatFetchOutcome) -> PathBuf {
        self.root
            .path()
            .join("engine.coordinator-chat")
            .join(&snapshot.generation)
    }
}

async fn setting(app: &mut App, key: &str, value: &str) {
    assert!(
        matches!(
            app.request(FrontendRequest::SetSetting {
                key: key.into(),
                value: Some(value.into()),
                enabled: None,
            })
            .await,
            FrontendEvent::SettingSet { .. }
        ),
        "setting {key} failed"
    );
}

async fn configure(app: &mut App, driver: &str) {
    for name in ["coordinator_native_chat", "coordinator_codex"] {
        assert!(matches!(
            app.request(FrontendRequest::SetFeatureFlag {
                name: name.into(),
                enabled: true,
                source: None,
            })
            .await,
            FrontendEvent::FeatureFlagSet { .. }
        ));
    }
    setting(app, "coordinator.model", "sonnet").await;
    setting(app, "coordinator.codex_model", "gpt-6.3-astra").await;
    setting(app, "coordinator.codex_effort", "medium").await;
    setting(app, "coordinator.driver", driver).await;
}

async fn wait_turn(app: &mut App, after: u64) -> CoordinatorChatFetchOutcome {
    let started = Instant::now();
    loop {
        let snapshot = app.fetch_snapshot().await;
        if let CoordinatorChatConnectionPhase::Failed { reason } = &snapshot.state.phase {
            panic!("coordinator failed: {reason}");
        }
        if snapshot.state.phase == CoordinatorChatConnectionPhase::Idle
            && snapshot.items.iter().any(|item| {
                item.seq > after
                    && matches!(&item.kind, CoordinatorChatItemKind::TurnBoundary(turn) if turn.error.is_none())
            })
        {
            return snapshot;
        }
        assert!(
            started.elapsed() < Duration::from_secs(180),
            "turn did not finish; phase={:?}",
            snapshot.state.phase
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn prompt(app: &mut App, text: &str) -> CoordinatorChatFetchOutcome {
    let after = app.fetch_snapshot().await.last_seq;
    assert!(matches!(
        app.request(FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                text: text.into(),
                client_message_id: format!("accept-{after}"),
                attachments: vec![],
            },
        })
        .await,
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::Sent { .. }
        }
    ));
    wait_turn(app, after).await
}

fn wire(generation: &Path) -> Vec<Value> {
    fs::read_to_string(generation.join("wire.jsonl"))
        .unwrap()
        .lines()
        .map(|line| {
            let record: Value = serde_json::from_str(line).unwrap();
            serde_json::from_str(record["line"].as_str().unwrap()).unwrap()
        })
        .collect()
}

fn replies(snapshot: &CoordinatorChatFetchOutcome) -> String {
    snapshot
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            CoordinatorChatItemKind::Message(message) if message.role == CoordinatorChatMessageRole::Coordinator => {
                Some(message.text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn replies_after(snapshot: &CoordinatorChatFetchOutcome, after: u64) -> String {
    let mut recent = snapshot.clone();
    recent.items.retain(|item| item.seq > after);
    replies(&recent)
}

/// The host kills an adapter that has not exited this long after it was sent a
/// termination signal (`STOP_GRACE` in `boss-agent-host`). An adapter that is
/// gone sooner than this after the switch began cannot have been SIGKILLed by
/// the host's escalation path.
const HOST_STOP_GRACE: Duration = Duration::from_secs(5);

fn direct_children(pid: &str) -> Vec<String> {
    // `pgrep` exits 1 when there are no children.
    let output = std::process::Command::new("/usr/bin/pgrep")
        .args(["-P", pid])
        .output()
        .unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| line.trim().to_owned())
        .collect()
}

fn process_name(pid: &str) -> String {
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "comm=", "-p", pid])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Walks from the fixture pane's process down to `boss-agent-host` and returns
/// its single child, the adapter. Only the registered pane's own subtree is
/// inspected; unrelated process names are never searched.
fn find_adapter_pid(pane_pid: &str) -> usize {
    let mut frontier = vec![pane_pid.to_owned()];
    let mut host = None;
    for _ in 0..4 {
        host = frontier
            .iter()
            .find(|pid| process_name(pid).ends_with("boss-agent-host"))
            .cloned();
        if host.is_some() {
            break;
        }
        frontier = frontier.iter().flat_map(|pid| direct_children(pid)).collect();
    }
    let host = host.expect("fixture pane must run boss-agent-host");
    let children = direct_children(&host);
    assert_eq!(children.len(), 1, "host must own exactly one adapter");
    children[0].parse().unwrap()
}

/// Watches the adapter's exit from outside the process tree. `NOTE_EXIT` is
/// valid for any same-user process, unlike `NOTE_EXITSTATUS`, which only the
/// reaping parent (boss-agent-host) can use; the wait status is therefore not
/// observable here. The adapter's exit instant is bounded instead.
struct AdapterExit(std::thread::JoinHandle<Option<Instant>>);

async fn observe_adapter_exit(fixture: &Fixture, attachment: &AttachCoordinatorPaneInput) -> AdapterExit {
    let tmux = boss_tmux::Tmux::from_path_with_socket(&fixture.tmux, &attachment.tmux_socket_path).unwrap();
    let pane = tmux
        .display_message(&attachment.session_name, boss_tmux::DisplayField::PanePid)
        .await
        .unwrap();
    let adapter = find_adapter_pid(pane.trim());
    // SAFETY: kqueue returns a new descriptor; OwnedFd exclusively owns it.
    let fd = unsafe { libc::kqueue() };
    assert!(fd >= 0, "kqueue: {}", std::io::Error::last_os_error());
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let event = libc::kevent {
        ident: adapter,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: event points to one initialized record, with no output buffer.
    let result = unsafe { libc::kevent(queue.as_raw_fd(), &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    assert_eq!(result, 0, "observe adapter exit: {}", std::io::Error::last_os_error());
    AdapterExit(std::thread::spawn(move || {
        // SAFETY: zero is valid for all fields of the output record; kevent
        // writes at most one record and borrows the timeout for this call.
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        let timeout = libc::timespec { tv_sec: 60, tv_nsec: 0 };
        let count = unsafe { libc::kevent(queue.as_raw_fd(), std::ptr::null(), 0, &mut event, 1, &timeout) };
        (count == 1 && event.flags & libc::EV_ERROR == 0 && event.fflags & libc::NOTE_EXIT != 0).then(Instant::now)
    }))
}

fn assert_adapter_exited_without_sigkill(exit: AdapterExit, switch_started: Instant) {
    let exited = exit.0.join().unwrap().expect("adapter did not exit after replacement");
    let elapsed = exited.saturating_duration_since(switch_started);
    assert!(
        elapsed < HOST_STOP_GRACE,
        "adapter outlived the host's stop grace ({elapsed:?}); it may have needed SIGKILL"
    );
    eprintln!("ACCEPTANCE adapter_exit_ms={} sigkill=false", elapsed.as_millis());
}

async fn switch(app: &mut App, driver: &str, force: bool) -> CoordinatorChatFetchOutcome {
    let previous = app.attachments.last().unwrap().spawn_token.clone();
    setting(app, "coordinator.driver", driver).await;
    let started = Instant::now();
    let reply = app
        .request(FrontendRequest::RecreateCoordinator {
            expected_spawn_token: previous.clone(),
            reason: CoordinatorRecreateReason::ModelMismatch,
            force_without_handoff: force,
        })
        .await;
    assert!(
        matches!(reply, FrontendEvent::CoordinatorRecreated),
        "switch failed: {reply:?}"
    );
    while app.attachments.last().unwrap().spawn_token == previous {
        app.receive().await;
    }
    let snapshot = wait_turn(app, 0).await;
    eprintln!(
        "ACCEPTANCE switch target={driver} force={force} first_reply_ms={} adapter={:?} version={:?} model={:?}",
        started.elapsed().as_millis(),
        snapshot.state.agent_name,
        snapshot.state.agent_version,
        snapshot.state.model
    );
    assert_eq!(
        snapshot.state.agent_name.as_deref().unwrap().contains("codex"),
        driver == "codex"
    );
    snapshot
}

/// True for exactly the observed handoff write: one quoted heredoc piped to
/// `boss handoff write`, which cannot execute its own contents.
fn is_isolated_handoff_write(command: &str) -> bool {
    let lines: Vec<&str> = command.lines().collect();
    let Some(first) = lines.first() else { return false };
    let Some(opener) = first.strip_prefix("boss handoff write --authorization [redacted] - <<'") else {
        return false;
    };
    let Some(delimiter) = opener.strip_suffix('\'') else {
        return false;
    };
    lines.len() >= 3
        && !delimiter.is_empty()
        && delimiter.chars().all(|c| c.is_ascii_uppercase() || c == '_')
        && lines.last() == Some(&delimiter)
}

/// Answers the read-only shell's permission prompt for the coordinator's own
/// handoff write (allow once, never persisted) on a second client connection,
/// so it can run while the primary connection awaits a switch or a turn. Any
/// other permission request is a failure reported by [`Self::finish`].
struct HandoffPermissionResponder {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::JoinHandle<Result<usize, String>>,
}

impl HandoffPermissionResponder {
    fn start(root: &Path) -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let root = root.to_owned();
        let flag = stop.clone();
        let task = tokio::spawn(async move {
            let mut app = App::connect(&root).await;
            let mut answered = 0;
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                let snapshot = app.fetch_snapshot().await;
                for item in &snapshot.items {
                    let CoordinatorChatItemKind::PermissionRequest(request) = &item.kind else {
                        continue;
                    };
                    if request.resolution != CoordinatorChatPermissionResolution::Pending {
                        continue;
                    }
                    let command = request
                        .input
                        .as_deref()
                        .and_then(|input| serde_json::from_str::<Value>(input).ok())
                        .and_then(|input| input["command"].as_str().map(str::to_owned));
                    let option = request
                        .options
                        .iter()
                        .find(|option| option.option_kind == CoordinatorChatPermissionOptionKind::AllowOnce);
                    let (Some(command), Some(option)) = (command, option) else {
                        return Err(format!("unexpected permission request: {}", request.title));
                    };
                    if !is_isolated_handoff_write(&command) {
                        return Err(format!("permission is not a single quoted handoff write: {command}"));
                    }
                    let reply = app
                        .request(FrontendRequest::CoordinatorChat {
                            operation: CoordinatorChatOperation::AnswerPermission {
                                request_id: request.request_id.clone(),
                                option_id: option.option_id.clone(),
                            },
                        })
                        .await;
                    if !matches!(
                        reply,
                        FrontendEvent::CoordinatorChatResult {
                            outcome: CoordinatorChatOutcome::PermissionAnswered { .. }
                        }
                    ) {
                        return Err(format!("handoff permission answer failed: {reply:?}"));
                    }
                    answered += 1;
                    eprintln!("ACCEPTANCE intervention=handoff-permission-allow-once");
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Ok(answered)
        });
        Self { stop, task }
    }

    /// Stops the responder (before the engine goes away) and returns how many
    /// handoff permissions it answered; panics on any unrelated permission.
    async fn finish(self) -> usize {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.task.await.unwrap().unwrap_or_else(|failure| panic!("{failure}"))
    }
}

#[tokio::test]
async fn live_codex_round_trip_handoff_reconnect_and_close() {
    let fixture = Fixture::new();
    let mut engine = fixture.start();
    let mut app = App::connect(fixture.root.path()).await;
    configure(&mut app, "codex").await;
    let initial = app.attach().await;
    let ready = wait_turn(&mut app, 0).await;
    assert_eq!(ready.state.agent_version.as_deref(), Some("2.14.1-boss.1"));
    let generation = fixture.generation(&ready);
    assert!(generation.join("codex-home/auth.json").is_file());
    let fact = "The reservation pilot is paused until the accessibility audit. Acceptance marker LIBRARY-CONTINUITY.";
    prompt(&mut app, &format!("Remember for handoff: {fact} Reply briefly.")).await;
    shutdown_engine(&mut engine, &mut app, fixture.root.path()).await;
    drop(app);
    drop(engine);
    let mut engine = fixture.start();
    let mut app = App::connect(fixture.root.path()).await;
    assert_eq!(
        app.attach().await.spawn_token,
        initial.spawn_token,
        "restart must adopt live host"
    );
    // The pre-restart acknowledgement may echo the marker, so only replies
    // after this point count as post-restart recall.
    let before_recall = app.fetch_snapshot().await.last_seq;
    let resumed = prompt(
        &mut app,
        "What is the reservation pilot waiting for? Include the acceptance marker.",
    )
    .await;
    let recalled = replies_after(&resumed, before_recall);
    assert!(
        recalled.contains("LIBRARY-CONTINUITY"),
        "post-restart reply must carry the marker: {recalled}"
    );
    assert!(
        recalled.to_lowercase().contains("accessibility audit"),
        "post-restart reply must recall the pilot's dependency: {recalled}"
    );
    let responder = HandoffPermissionResponder::start(fixture.root.path());
    let exit = observe_adapter_exit(&fixture, app.attachments.last().unwrap()).await;
    let codex_token = app.attachments.last().unwrap().spawn_token.clone();
    let switch_started = Instant::now();
    let claude = switch(&mut app, "claude", false).await;
    assert_adapter_exited_without_sigkill(exit, switch_started);
    let first = app
        .get_handoff()
        .await
        .expect("Codex must write a handoff on a non-forced switch");
    assert!(first.body.contains("LIBRARY-CONTINUITY"));
    assert_eq!(
        first.writer_spawn_token, codex_token,
        "the Codex generation itself must have written the handoff"
    );
    let packets = wire(&generation);
    let close = packets
        .iter()
        .find(|p| p["method"] == "session/close")
        .expect("orderly Codex teardown must send session/close");
    assert!(
        packets
            .iter()
            .any(|p| p["id"] == close["id"] && p.get("result").is_some()),
        "session/close must be acknowledged"
    );
    assert!(
        !generation.join("codex-home/auth.json").exists(),
        "retired generation auth must be removed"
    );
    let claude_token = app.attachments.last().unwrap().spawn_token.clone();
    let returned = switch(&mut app, "codex", false).await;
    assert_ne!(returned.generation, ready.generation);
    assert_ne!(returned.generation, claude.generation);
    let second = app
        .get_handoff()
        .await
        .expect("Claude must write a handoff on a non-forced switch");
    assert!(second.body.contains("LIBRARY-CONTINUITY"));
    assert_eq!(
        second.writer_spawn_token, claude_token,
        "the Claude generation itself must have written the returning handoff"
    );
    assert_ne!(
        second.writer_spawn_token, first.writer_spawn_token,
        "the returning handoff must be a new write, not the first leg's"
    );
    eprintln!("ACCEPTANCE handoff_permissions_answered={}", responder.finish().await);
    shutdown_engine(&mut engine, &mut app, fixture.root.path()).await;
}
