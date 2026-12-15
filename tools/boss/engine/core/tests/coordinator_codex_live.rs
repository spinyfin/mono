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

pub mod coordinator_live_app;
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

/// Observe the actual adapter's exit without inserting a wrapper between it
/// and boss-agent-host. Only the registered fixture pane's direct child is
/// inspected; unrelated process names are never searched.
async fn observe_adapter_exit(fixture: &Fixture, attachment: &AttachCoordinatorPaneInput) -> OwnedFd {
    let tmux = boss_tmux::Tmux::from_path_with_socket(&fixture.tmux, &attachment.tmux_socket_path).unwrap();
    let host = tmux
        .display_message(&attachment.session_name, boss_tmux::DisplayField::PanePid)
        .await
        .unwrap();
    let children = std::process::Command::new("/usr/bin/pgrep")
        .args(["-P", host.trim()])
        .output()
        .unwrap();
    assert!(children.status.success(), "fixture host must have an adapter child");
    let children: Vec<usize> = String::from_utf8(children.stdout)
        .unwrap()
        .lines()
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(children.len(), 1, "host must own exactly one adapter");
    // SAFETY: kqueue returns a new descriptor; OwnedFd exclusively owns it.
    let fd = unsafe { libc::kqueue() };
    assert!(fd >= 0, "kqueue: {}", std::io::Error::last_os_error());
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let event = libc::kevent {
        ident: children[0],
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: event points to one initialized record, with no output buffer.
    let result = unsafe { libc::kevent(queue.as_raw_fd(), &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    assert_eq!(result, 0, "observe adapter exit: {}", std::io::Error::last_os_error());
    queue
}

fn assert_adapter_exited_without_sigkill(queue: OwnedFd) {
    // SAFETY: zero is valid for all fields of the output record; kevent writes
    // at most one record and borrows the initialized timeout for this call.
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    let timeout = libc::timespec { tv_sec: 10, tv_nsec: 0 };
    let count = unsafe { libc::kevent(queue.as_raw_fd(), std::ptr::null(), 0, &mut event, 1, &timeout) };
    assert_eq!(count, 1, "adapter did not exit after replacement");
    assert_eq!(event.flags & libc::EV_ERROR, 0, "process observation failed");
    let status = event.data as i32;
    assert_ne!(event.fflags & libc::NOTE_EXIT, 0, "expected process exit event");
    assert_ne!(
        event.fflags & libc::NOTE_EXITSTATUS,
        0,
        "exit status must be observable"
    );
    assert!(
        !libc::WIFSIGNALED(status) || libc::WTERMSIG(status) != libc::SIGKILL,
        "adapter required SIGKILL"
    );
    eprintln!("ACCEPTANCE adapter_exit_wait_status={status} sigkill=false");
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
    let resumed = prompt(
        &mut app,
        "What is the reservation pilot waiting for? Include the acceptance marker.",
    )
    .await;
    assert!(replies(&resumed).contains("LIBRARY-CONTINUITY"));
    let exit = observe_adapter_exit(&fixture, app.attachments.last().unwrap()).await;
    let claude = switch(&mut app, "claude", false).await;
    assert_adapter_exited_without_sigkill(exit);
    assert!(app.get_handoff().await.unwrap().body.contains("LIBRARY-CONTINUITY"));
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
    let returned = switch(&mut app, "codex", false).await;
    assert_ne!(returned.generation, ready.generation);
    assert_ne!(returned.generation, claude.generation);
    assert!(app.get_handoff().await.unwrap().body.contains("LIBRARY-CONTINUITY"));
    shutdown_engine(&mut engine, &mut app, fixture.root.path()).await;
}
