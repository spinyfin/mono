//! End-to-end behaviour of connect/send recovery against a scripted fake
//! engine on a real Unix socket. Budgets are millisecond-scale so the suite
//! stays fast; nothing here sleeps on the production 10-minute default.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use boss_protocol::{
    FrontendEvent, FrontendEventEnvelope, FrontendRequest, FrontendRequestEnvelope, Task, TaskKind, TaskStatus,
    WorkItem,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use super::*;

fn fast_policy(max_wait: Duration, notices: &Arc<Mutex<Vec<String>>>) -> RetryPolicy {
    let sink = Arc::clone(notices);
    RetryPolicy::default()
        .with_max_wait(max_wait)
        .with_delays(Duration::from_millis(10), Duration::from_millis(40))
        .with_notices(NoticeSink::new(move |line| sink.lock().unwrap().push(line.to_owned())))
}

fn discovery(dir: &Path, retry: RetryPolicy) -> Discovery {
    Discovery {
        socket_path: dir.join("engine.sock").to_string_lossy().into_owned(),
        pid_file_path: dir.join("engine.pid").to_string_lossy().into_owned(),
        legacy_socket_path: None,
        legacy_pid_file_path: None,
        control_token_path: dir.join("engine.token"),
        feature_flags_path: dir.join("feature-flags.toml"),
        autostart: false,
        engine: EngineCommand {
            program: "unused".into(),
            args: Vec::new(),
            source: "test".into(),
            attempted: Vec::new(),
        },
        launch_directory: dir.to_path_buf(),
        start_timeout: Duration::from_millis(50),
        retry,
        worker_environment: false,
        duplicate_guard_window: DUPLICATE_GUARD_WINDOW,
    }
}

fn version_event() -> FrontendEvent {
    FrontendEvent::EngineVersionResult {
        version: "1".into(),
        git_sha: "sha".into(),
        build_time: "now".into(),
        binary_fingerprint: "fp".into(),
    }
}

/// Read one request line from `stream`; `None` on EOF.
async fn read_request(stream: &mut BufReader<UnixStream>) -> Option<FrontendRequestEnvelope> {
    let mut line = String::new();
    let n = stream.read_line(&mut line).await.ok()?;
    (n > 0).then(|| serde_json::from_str(&line).expect("client sent a valid request envelope"))
}

async fn reply(stream: &mut BufReader<UnixStream>, request: &FrontendRequestEnvelope, event: FrontendEvent) {
    let line = serde_json::to_string(&FrontendEventEnvelope::response(request.request_id.clone(), event)).unwrap();
    stream
        .get_mut()
        .write_all(format!("{line}\n").as_bytes())
        .await
        .unwrap();
}

/// Accept connections forever; the first `drop_first` of them read the
/// request and hang up without answering, the rest answer `event`.
fn spawn_engine(
    listener: UnixListener,
    drop_first: usize,
    accepted: Arc<AtomicUsize>,
    event: FrontendEvent,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let seen = accepted.fetch_add(1, Ordering::SeqCst);
            let event = event.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                while let Some(request) = read_request(&mut stream).await {
                    if seen < drop_first {
                        return; // hang up after the request was delivered
                    }
                    reply(&mut stream, &request, event.clone()).await;
                }
            });
        }
    })
}

#[tokio::test]
async fn connect_succeeds_once_the_socket_appears() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));

    let socket = discovery.socket_path.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    let engine_accepted = Arc::clone(&accepted);
    let engine = tokio::spawn(async move {
        // The engine "restarts": absent for several backoff rounds first.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let listener = UnixListener::bind(&socket).unwrap();
        spawn_engine(listener, 0, engine_accepted, version_event()).await.ok();
    });

    let mut client = BossClient::connect(&discovery)
        .await
        .expect("connects once the engine is up");
    let (version, ..) = client.get_engine_version().await.unwrap();
    assert_eq!(version, "1");

    let notices = notices.lock().unwrap();
    assert!(!notices.is_empty(), "a first-retry notice is printed");
    assert!(notices[0].contains(&discovery.socket_path), "{notices:?}");
    assert!(
        notices.len() <= 2,
        "notices are rate-limited, not one per attempt: {notices:?}"
    );
    engine.abort();
}

#[tokio::test]
async fn exhausted_budget_fails_loudly_naming_socket_and_time_waited() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let discovery = discovery(dir.path(), fast_policy(Duration::from_millis(300), &notices));

    let started = Instant::now();
    let err = BossClient::connect(&discovery).await.expect_err("no engine → error");
    let waited = started.elapsed();

    let unreachable = err.downcast_ref::<EngineUnreachable>().expect("typed error");
    assert!(unreachable.retry_enabled);
    assert!(unreachable.attempts > 1, "{unreachable:?}");
    assert!(unreachable.waited >= Duration::from_millis(300), "{unreachable:?}");
    assert!(waited < Duration::from_secs(5), "budget bounds the wait: {waited:?}");
    let message = format!("{err:#}");
    assert!(message.contains(&discovery.socket_path), "{message}");
    assert!(message.contains("waiting"), "{message}");
}

#[tokio::test]
async fn disabled_retry_fails_on_the_first_attempt_without_notices() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let discovery = discovery(dir.path(), fast_policy(Duration::ZERO, &notices));

    let started = Instant::now();
    let err = BossClient::connect(&discovery).await.expect_err("no engine → error");
    assert!(started.elapsed() < Duration::from_millis(500));
    let unreachable = err.downcast_ref::<EngineUnreachable>().expect("typed error");
    assert!(!unreachable.retry_enabled);
    assert_eq!(unreachable.attempts, 1);
    assert!(notices.lock().unwrap().is_empty());
}

#[tokio::test]
async fn post_send_disconnect_of_a_non_idempotent_request_is_outcome_unknown_and_not_retried() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));
    let accepted = Arc::new(AtomicUsize::new(0));
    let listener = UnixListener::bind(&discovery.socket_path).unwrap();
    let engine = spawn_engine(listener, usize::MAX, Arc::clone(&accepted), version_event());

    let mut client = BossClient::connect(&discovery).await.unwrap();
    let request = FrontendRequest::CreateProject {
        input: boss_protocol::CreateProjectInput::builder()
            .product_id("prod_1")
            .name("p")
            .build(),
    };
    let err = client.send_request(&request).await.expect_err("dropped reply → error");

    let unknown = err.downcast_ref::<OutcomeUnknown>().expect("typed error");
    assert_eq!(unknown.request, "create_project");
    assert!(format!("{err:#}").contains("outcome unknown"), "{err:#}");
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "the request was not resent");
    assert!(notices.lock().unwrap().is_empty(), "no retry, so no retry notice");
    engine.abort();
}

#[tokio::test]
async fn post_send_disconnect_of_an_idempotent_request_is_resent_on_a_fresh_connection() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));
    let accepted = Arc::new(AtomicUsize::new(0));
    let listener = UnixListener::bind(&discovery.socket_path).unwrap();
    // The first connection takes the request and dies; the second answers.
    let engine = spawn_engine(listener, 1, Arc::clone(&accepted), version_event());

    let mut client = BossClient::connect(&discovery).await.unwrap();
    let (version, ..) = client.get_engine_version().await.expect("resent after the drop");
    assert_eq!(version, "1");
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
    assert_eq!(notices.lock().unwrap().len(), 1, "one notice for the one outage");
    engine.abort();
}

#[tokio::test]
async fn write_failure_is_retried_even_for_a_non_idempotent_request() {
    // The engine accepted the connection and then went away *before* the
    // request was written: nothing was delivered, so any request may retry.
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));
    let listener = UnixListener::bind(&discovery.socket_path).unwrap();

    let mut client = BossClient::connect(&discovery).await.unwrap();
    // Accept and immediately close the first connection, then serve properly.
    let (first, _) = listener.accept().await.unwrap();
    drop(first);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let accepted = Arc::new(AtomicUsize::new(0));
    let engine = spawn_engine(listener, 0, Arc::clone(&accepted), version_event());

    // Writing to a fully closed peer fails with EPIPE: provably undelivered,
    // so even `Shutdown` (never replayable after a send) is sent afresh.
    let event = client
        .send_request(&FrontendRequest::Shutdown { token: "t".into() })
        .await
        .expect("an undelivered request is retried on a fresh connection");
    assert!(matches!(event, FrontendEvent::EngineVersionResult { .. }));
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "only the second connection served it"
    );
    engine.abort();
}

#[tokio::test]
async fn bare_socket_client_does_not_recover() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bare.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let engine = spawn_engine(listener, usize::MAX, Arc::clone(&accepted), version_event());

    let mut client = BossClient::connect_socket(path.to_str().unwrap()).await.unwrap();
    let err = client.get_engine_version().await.expect_err("dropped → error");
    assert!(err.downcast_ref::<OutcomeUnknown>().is_some(), "{err:#}");
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    engine.abort();
}

#[tokio::test]
async fn autostart_spawns_at_most_one_engine_while_waiting_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("spawns");
    let notices = Arc::new(Mutex::new(Vec::new()));
    let mut discovery = discovery(dir.path(), fast_policy(Duration::from_millis(600), &notices));
    discovery.autostart = true;
    // A stand-in "engine" that records each launch and never serves.
    discovery.engine = EngineCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), format!("echo x >> '{}'; exec sleep 5", counter.display())],
        source: "test".into(),
        attempted: Vec::new(),
    };

    let err = BossClient::connect(&discovery).await.expect_err("engine never serves");
    assert!(err.downcast_ref::<EngineUnreachable>().is_some(), "{err:#}");
    assert!(format!("{err:#}").contains("engine autostart did not help"), "{err:#}");
    let launches = std::fs::read_to_string(&counter).unwrap_or_default().lines().count();
    assert_eq!(launches, 1, "one engine started, then waited on across retries");
}

#[tokio::test]
async fn autostart_with_a_missing_engine_binary_fails_promptly_with_the_resolution_chain() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    // A long budget: the failure must come from the spawn error, not from
    // running the budget out.
    let mut discovery = discovery(dir.path(), fast_policy(Duration::from_secs(60), &notices));
    discovery.autostart = true;
    discovery.engine = EngineCommand {
        program: dir.path().join("no-such-engine").to_string_lossy().into_owned(),
        args: Vec::new(),
        source: "test source".into(),
        attempted: vec!["BOSS_ENGINE_BIN (unset)".into()],
    };

    let started = Instant::now();
    let err = BossClient::connect(&discovery).await.expect_err("engine cannot start");
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(err.downcast_ref::<EngineUnreachable>().is_none(), "{err:#}");
    let message = format!("{err:#}");
    assert!(message.contains("failed to start engine"), "{message}");
    assert!(message.contains("Resolution chain"), "{message}");
    assert!(message.contains("BOSS_ENGINE_BIN"), "{message}");
}

#[tokio::test]
async fn autostart_fails_at_once_when_the_engine_it_started_exits() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let mut discovery = discovery(dir.path(), fast_policy(Duration::from_secs(60), &notices));
    discovery.autostart = true;
    discovery.start_timeout = Duration::from_secs(30);
    discovery.engine = EngineCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "exit 3".into()],
        source: "test".into(),
        attempted: Vec::new(),
    };

    let started = Instant::now();
    let err = BossClient::connect(&discovery).await.expect_err("engine exits");
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    let message = format!("{err:#}");
    assert!(message.contains("exited before becoming ready"), "{message}");
    assert!(message.contains("exit status: 3"), "{message}");
    assert!(
        message.contains(&format_engine_command(
            &discovery.engine.program,
            &discovery.engine.args
        )),
        "{message}"
    );
    assert!(message.contains("resolved via test"), "{message}");
    assert!(message.contains("BOSS_ENGINE_BIN"), "{message}");
}

#[test]
fn worker_environment_cannot_enable_autostart() {
    let dir = tempfile::tempdir().unwrap();
    let mut worker = discovery(dir.path(), RetryPolicy::disabled());
    worker.worker_environment = true;
    assert!(!worker.with_autostart(true).autostart);

    let human = discovery(dir.path(), RetryPolicy::disabled());
    assert!(human.with_autostart(true).autostart);
}

fn guarded_create() -> FrontendRequest {
    FrontendRequest::CreateTask {
        input: boss_protocol::CreateTaskInput::builder()
            .product_id("prod_1")
            .project_id("proj_1")
            .name("a task")
            .build(),
    }
}

#[tokio::test]
async fn guarded_create_has_unknown_outcome_when_reconnect_autostart_exits() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let mut discovery = discovery(dir.path(), fast_policy(Duration::from_secs(60), &notices));
    discovery.autostart = true;
    discovery.start_timeout = Duration::from_secs(30);
    discovery.engine = EngineCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "exit 3".into()],
        source: "test".into(),
        attempted: Vec::new(),
    };
    let listener = UnixListener::bind(&discovery.socket_path).unwrap();
    let mut client = BossClient::connect(&discovery).await.unwrap();
    let socket = discovery.socket_path.clone();
    let engine = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let request = read_request(&mut stream).await.expect("create delivered");
        assert!(matches!(request.payload, FrontendRequest::CreateTask { .. }));
        drop(listener);
        std::fs::remove_file(socket).unwrap();
        drop(stream);
    });

    let err = client
        .send_request(&guarded_create())
        .await
        .expect_err("reply lost and restart failed");
    engine.await.unwrap();
    let unknown = err.downcast_ref::<OutcomeUnknown>().expect("typed unknown outcome");
    assert_eq!(unknown.request, "create_task");
    assert!(
        unknown
            .detail
            .contains("engine closed the socket before returning a response"),
        "{err:#}"
    );
    assert!(unknown.detail.contains("exit status: 3"), "{err:#}");
}

#[tokio::test]
async fn guarded_create_is_not_resent_after_the_window_closes_during_the_outage() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    // A shrunk guard window: replay is allowed for ~250ms after the send.
    let mut discovery = discovery(dir.path(), fast_policy(Duration::from_secs(30), &notices));
    discovery.duplicate_guard_window = Duration::from_millis(300);
    let listener = UnixListener::bind(&discovery.socket_path).unwrap();

    let mut client = BossClient::connect(&discovery).await.unwrap();
    // The engine takes the create, then goes away and stays away.
    let socket = discovery.socket_path.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    let engine_accepted = Arc::clone(&accepted);
    let engine = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        engine_accepted.fetch_add(1, Ordering::SeqCst);
        let mut stream = BufReader::new(stream);
        read_request(&mut stream).await.expect("create delivered");
        drop(stream);
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
    });

    let started = Instant::now();
    let err = client
        .send_request(&guarded_create())
        .await
        .expect_err("the window closes before the engine is back");
    engine.await.unwrap();

    let unknown = err.downcast_ref::<OutcomeUnknown>().expect("typed error");
    assert_eq!(unknown.request, "create_task");
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "exactly one delivery");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the reconnect wait is capped to the window, not the 30s budget: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn replayed_guarded_create_blocked_by_the_guard_is_reported_as_the_created_item() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));
    let listener = UnixListener::bind(&discovery.socket_path).unwrap();
    let item = WorkItem::Task(
        Task::builder()
            .id("task_1")
            .product_id("prod_1")
            .kind(TaskKind::Task)
            .name("a task")
            .description("")
            .status(TaskStatus::Todo)
            .created_at("")
            .updated_at("")
            .build(),
    );
    let engine_item = item.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    let engine_accepted = Arc::clone(&accepted);
    let engine = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let seen = engine_accepted.fetch_add(1, Ordering::SeqCst);
            let item = engine_item.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                while let Some(request) = read_request(&mut stream).await {
                    if seen == 0 {
                        return; // applied, then died before replying
                    }
                    let event = match request.payload {
                        FrontendRequest::GetWorkItem { .. } => FrontendEvent::WorkItemResult { item: item.clone() },
                        _ => FrontendEvent::WorkItemDuplicateBlocked {
                            existing_id: "task_1".into(),
                            existing_short_id: 7,
                            name: "a task".into(),
                            age_secs: 0,
                        },
                    };
                    reply(&mut stream, &request, event).await;
                }
            });
        }
    });

    let mut client = BossClient::connect(&discovery).await.unwrap();
    let event = client.send_request(&guarded_create()).await.expect("resent");
    assert!(
        matches!(&event, FrontendEvent::WorkItemCreated { item } if item.primary_id() == "task_1"),
        "{event:?}"
    );
    engine.abort();
}

#[tokio::test]
async fn duplicate_blocked_without_a_replay_is_left_for_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));
    let listener = UnixListener::bind(&discovery.socket_path).unwrap();
    let blocked = FrontendEvent::WorkItemDuplicateBlocked {
        existing_id: "task_1".into(),
        existing_short_id: 7,
        name: "a task".into(),
        age_secs: 3,
    };
    let engine = spawn_engine(listener, 0, Arc::new(AtomicUsize::new(0)), blocked);

    let mut client = BossClient::connect(&discovery).await.unwrap();
    let event = client.send_request(&guarded_create()).await.unwrap();
    assert!(
        matches!(event, FrontendEvent::WorkItemDuplicateBlocked { .. }),
        "{event:?}"
    );
    engine.abort();
}

#[tokio::test]
async fn worker_environment_never_launches_an_engine() {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("spawns");
    let mut worker = discovery(dir.path(), RetryPolicy::disabled());
    worker.worker_environment = true;
    worker.engine = EngineCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), format!("echo x >> '{}'; exec sleep 5", counter.display())],
        source: "test".into(),
        attempted: Vec::new(),
    };

    let err = ensure_engine_running(&worker)
        .await
        .expect_err("workers cannot start an engine");
    assert!(format!("{err:#}").contains("worker session"), "{err:#}");
    assert!(!counter.exists(), "no process was launched");
}

// Put the target early in the command so even a width-limited ps listing
// recognizes the fixture as an engine launched through Bazel.
fn recognizable_engine(script: &str, args: Vec<String>) -> EngineCommand {
    let mut command_args = vec![
        "-c".into(),
        format!(": {ENGINE_BINARY_TARGET}; {script}"),
        "engine".into(),
    ];
    command_args.extend(args);
    EngineCommand {
        program: "/bin/sh".into(),
        args: command_args,
        source: "test".into(),
        attempted: Vec::new(),
    }
}

// Owns the fixture shell. On drop it writes the release file, gives the shell
// a moment to exit, then kills and reaps it, so a failed assertion can neither
// strand the shell nor race the TempDir removing the release file.
struct FixtureShell {
    release: std::path::PathBuf,
    child: Option<std::process::Child>,
}

impl FixtureShell {
    fn new(release: std::path::PathBuf) -> Self {
        Self { release, child: None }
    }
}

impl Drop for FixtureShell {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.release, "exit");
        let Some(child) = self.child.as_mut() else {
            return;
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[tokio::test]
async fn published_pid_still_monitors_child_exit_in_a_later_readiness_round() {
    let dir = tempfile::tempdir().unwrap();
    let mut discovery = discovery(dir.path(), RetryPolicy::default());
    discovery.autostart = true;
    let release = dir.path().join("exit");
    discovery.engine = recognizable_engine(
        r#"echo $$ > "$1"; while [ ! -f "$2" ]; do sleep 0.02; done; exit 7"#,
        vec![discovery.pid_file_path.clone(), release.to_string_lossy().into_owned()],
    );
    // Ensure the fixture shell is terminated on every exit path.
    let mut shell = FixtureShell::new(release.clone());
    ensure_engine_running_with(&discovery, true, Duration::from_millis(100), &mut shell.child)
        .await
        .expect_err("first readiness window expires");
    let pid = shell.child.as_ref().unwrap().id();
    // The shell publishes its pid asynchronously; wait for it generously.
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_pid_file(&discovery.pid_file_path) != Some(pid) && Instant::now() < deadline {
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(read_pid_file(&discovery.pid_file_path), Some(pid));
    assert!(is_likely_engine_process(pid));
    assert!(shell.child.as_mut().unwrap().try_wait().unwrap().is_none());

    let exit = tokio::spawn(async move {
        sleep(Duration::from_millis(150)).await;
        std::fs::write(release, "exit").unwrap();
    });
    let error = ensure_engine_running_with(&discovery, false, Duration::from_secs(5), &mut shell.child)
        .await
        .expect_err("child exits during the pid-file readiness wait");
    exit.await.unwrap();
    assert!(error.downcast_ref::<AutostartFailed>().is_some(), "{error:#}");
    assert!(format!("{error:#}").contains("exit status: 7"), "{error:#}");
}

#[tokio::test]
async fn autostart_loser_waits_for_the_winners_socket() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let mut discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));
    discovery.autostart = true;
    let release = dir.path().join("winner-exit");
    let mut shell = FixtureShell::new(release.clone());
    let winner = Command::new("/bin/sh")
        .args([
            "-c",
            &format!(": {ENGINE_BINARY_TARGET}; while [ ! -f \"$1\" ]; do sleep 0.1; done"),
            "engine",
            release.to_str().unwrap(),
        ])
        .spawn()
        .unwrap();
    let winner_pid = winner.id();
    shell.child = Some(winner);
    // The winner claims the pid path only after the loser's pre-spawn check.
    discovery.engine = recognizable_engine(
        r#"echo "$2" > "$1"; exit 1"#,
        vec![discovery.pid_file_path.clone(), winner_pid.to_string()],
    );
    let pid_path = discovery.pid_file_path.clone();
    let socket = discovery.socket_path.clone();
    let engine = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !Path::new(&pid_path).exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("losing autostart publishes the winner pid");
        sleep(Duration::from_millis(300)).await;
        UnixListener::bind(socket).unwrap()
    });
    let result = BossClient::connect(&discovery).await;
    let _listener = engine.await.unwrap();
    assert!(result.is_ok(), "winner becomes reachable: {result:?}");
}

#[tokio::test]
async fn autostart_waits_out_active_app_handoff_without_spawning_competitor() {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("spawns");
    let notices = Arc::new(Mutex::new(Vec::new()));
    let mut discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));
    discovery.autostart = true;
    discovery.start_timeout = Duration::from_secs(5);
    discovery.engine = EngineCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), format!("echo x >> '{}'; exit 0", counter.display())],
        source: "test".into(),
        attempted: Vec::new(),
    };

    let guard = HandoffMarkerGuard::acquire(
        &discovery.pid_file_path,
        42_000,
        Some(41_999),
        "handoff-tok-1",
        &discovery.socket_path,
        Duration::from_secs(30),
    )
    .unwrap();

    let socket = discovery.socket_path.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    let app_accepted = Arc::clone(&accepted);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let app_handoff = tokio::spawn(async move {
        sleep(Duration::from_millis(200)).await;
        let listener = UnixListener::bind(&socket).unwrap();
        let server = spawn_engine(listener, 0, app_accepted, version_event());
        sleep(Duration::from_millis(50)).await;
        drop(guard);
        let _ = done_rx.await;
        server.abort();
    });

    let mut client = BossClient::connect(&discovery)
        .await
        .expect("CLI connects once app replacement binds");
    let (_, _, _, fp) = client
        .get_engine_version()
        .await
        .expect("request succeeds against app replacement");
    assert_eq!(fp, "fp");
    assert!(
        !counter.exists(),
        "CLI autostart must not spawn a competing engine while an app handoff marker is active"
    );

    let _ = done_tx.send(());
    app_handoff.await.unwrap();
}

#[tokio::test]
async fn autostart_skips_dying_replacing_pid_listener_until_replacement_binds() {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("spawns");
    let notices = Arc::new(Mutex::new(Vec::new()));
    let mut discovery = discovery(dir.path(), fast_policy(Duration::from_secs(10), &notices));
    discovery.autostart = true;
    discovery.start_timeout = Duration::from_secs(5);
    discovery.engine = EngineCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), format!("echo x >> '{}'; exit 0", counter.display())],
        source: "test".into(),
        attempted: Vec::new(),
    };

    // Old listener owned by this process's PID (simulating the old engine's
    // bound socket while its shutdown drain is still completing). Any request
    // delivered to it would record here; none may arrive.
    let old_listener = UnixListener::bind(&discovery.socket_path).unwrap();
    let old_requests = Arc::new(AtomicUsize::new(0));
    let old_requests_bg = Arc::clone(&old_requests);
    let (stop_old_tx, mut stop_old_rx) = tokio::sync::oneshot::channel();
    let old_drain = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_old_rx => break,
                accepted = old_listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let count = Arc::clone(&old_requests_bg);
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(stream);
                        if read_request(&mut reader).await.is_some() {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
            }
        }
    });

    let this_pid = std::process::id();
    let guard = HandoffMarkerGuard::acquire(
        &discovery.pid_file_path,
        this_pid,
        Some(this_pid),
        "handoff-tok-drain",
        &discovery.socket_path,
        Duration::from_secs(30),
    )
    .unwrap();

    let socket = discovery.socket_path.clone();
    let accepted = Arc::new(AtomicUsize::new(0));
    let replacement_accepted = Arc::clone(&accepted);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let swap = tokio::spawn(async move {
        sleep(Duration::from_millis(180)).await;
        let _ = stop_old_tx.send(());
        old_drain.await.unwrap();
        let _ = std::fs::remove_file(&socket);
        sleep(Duration::from_millis(80)).await;
        let new_listener = UnixListener::bind(&socket).unwrap();
        let server = spawn_engine(new_listener, 0, replacement_accepted, version_event());
        drop(guard);
        let _ = done_rx.await;
        server.abort();
    });

    let mut client = BossClient::connect(&discovery)
        .await
        .expect("connect waits past replacing_pid drain and reaches replacement");
    let (_, _, _, fp) = client.get_engine_version().await.unwrap();
    assert_eq!(fp, "fp");
    assert_eq!(
        old_requests.load(Ordering::SeqCst),
        0,
        "no request may be sent to the dying replacing_pid socket"
    );
    assert!(accepted.load(Ordering::SeqCst) >= 1);
    assert!(!counter.exists(), "no competing engine spawned during drain+gap");

    let _ = done_tx.send(());
    swap.await.unwrap();
}

#[tokio::test]
async fn autostart_recovers_after_handoff_marker_expires_or_kill_switch_turns_off() {
    // 1. Expired marker (wedged-but-alive app) must fall back to CLI autostart.
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("spawns");
    let release = dir.path().join("release");
    let _cleanup = FixtureShell::new(release.clone());
    let notices = Arc::new(Mutex::new(Vec::new()));
    let mut expired_discovery = discovery(dir.path(), fast_policy(Duration::from_millis(500), &notices));
    expired_discovery.autostart = true;
    expired_discovery.start_timeout = Duration::from_millis(250);
    expired_discovery.engine = EngineCommand {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "echo x >> '{}'; while [ ! -f '{}' ]; do sleep 0.02; done",
                counter.display(),
                release.display()
            ),
        ],
        source: "test".into(),
        attempted: Vec::new(),
    };

    let _expired_guard = HandoffMarkerGuard::acquire(
        &expired_discovery.pid_file_path,
        55_000,
        None,
        "handoff-tok-expiring",
        &expired_discovery.socket_path,
        Duration::from_millis(120),
    )
    .unwrap();

    let _ = BossClient::connect(&expired_discovery).await;
    let launches = std::fs::read_to_string(&counter).unwrap_or_default().lines().count();
    assert_eq!(
        launches, 1,
        "once the handoff marker TTL expires, CLI autostart must proceed"
    );

    // 2. Runtime kill switch `engine_upgrade_handoff_gate = false` bypasses a live marker immediately.
    let dir_off = tempfile::tempdir().unwrap();
    let counter_off = dir_off.path().join("spawns");
    let release_off = dir_off.path().join("release");
    let _cleanup_off = FixtureShell::new(release_off.clone());
    let mut discovery_off = discovery(dir_off.path(), fast_policy(Duration::from_millis(300), &notices));
    discovery_off.autostart = true;
    discovery_off.engine = EngineCommand {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "echo x >> '{}'; while [ ! -f '{}' ]; do sleep 0.02; done",
                counter_off.display(),
                release_off.display()
            ),
        ],
        source: "test".into(),
        attempted: Vec::new(),
    };
    std::fs::write(
        &discovery_off.feature_flags_path,
        "engine_upgrade_handoff_gate = false\n",
    )
    .unwrap();
    let _live_guard = HandoffMarkerGuard::acquire(
        &discovery_off.pid_file_path,
        55_001,
        None,
        "handoff-tok-disabled",
        &discovery_off.socket_path,
        Duration::from_secs(60),
    )
    .unwrap();

    let _ = BossClient::connect(&discovery_off).await;
    let off_launches = std::fs::read_to_string(&counter_off)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        off_launches, 1,
        "disabling engine_upgrade_handoff_gate must restore pre-handoff CLI autostart immediately"
    );
}
