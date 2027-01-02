mod experiment_arms_tests;
mod reset_handoff_tests;
mod session_environment_tests;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use boss_tmux::{CommandOutput, CommandRunner};
use serde_json::Value;

use super::*;
use crate::coordinator_handoff;

/// Test double for [`ClaudeVersionProbe`] that never spawns a real
/// process, keeping every test in this module hermetic.
struct NoneProbe;

#[async_trait::async_trait]
impl ClaudeVersionProbe for NoneProbe {
    async fn probe(&self) -> Option<String> {
        None
    }
}

struct FixedProbe(&'static str);

#[async_trait::async_trait]
impl ClaudeVersionProbe for FixedProbe {
    async fn probe(&self) -> Option<String> {
        Some(self.0.to_owned())
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct FakeTmux {
    sessions: Vec<String>,
    token: Option<String>,
    pane_dead: String,
    #[builder(default)]
    send_keys_fails: bool,
    #[builder(default)]
    options: Mutex<BTreeMap<String, String>>,
    #[builder(default)]
    calls: Mutex<Vec<Vec<String>>>,
    #[builder(default)]
    list_sessions_delay: Duration,
}

impl FakeTmux {
    fn new(sessions: Vec<&str>, token: Option<&str>, pane_dead: &str) -> Self {
        Self::with_send_keys_outcome(sessions, token, pane_dead, false)
    }

    fn delaying_list_sessions(mut self, delay: Duration) -> Self {
        self.list_sessions_delay = delay;
        self
    }

    fn with_send_keys_outcome(
        sessions: Vec<&str>,
        token: Option<&str>,
        pane_dead: &str,
        send_keys_fails: bool,
    ) -> Self {
        Self::builder()
            .sessions(sessions.into_iter().map(str::to_owned).collect())
            .maybe_token(token)
            .pane_dead(pane_dead)
            .send_keys_fails(send_keys_fails)
            .build()
    }
    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl CommandRunner for FakeTmux {
    async fn run(&self, _: &Path, args: &[OsString], cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        assert!(cwd.is_none());
        let args: Vec<String> = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
        self.calls.lock().unwrap().push(args.clone());
        if args.get(2).map(String::as_str) == Some("list-sessions") && !self.list_sessions_delay.is_zero() {
            tokio::time::sleep(self.list_sessions_delay).await;
        }
        let (success, stdout, stderr) = match args.get(2).map(String::as_str) {
            Some("list-sessions") => (
                true,
                self.sessions.iter().map(|name| format!("{name}\t\n")).collect(),
                String::new(),
            ),
            Some("show-environment") => match &self.token {
                Some(token) => (true, format!("BOSS_SPAWN_TOKEN={token}\n"), String::new()),
                None => (false, String::new(), "unknown variable".to_owned()),
            },
            Some("display-message") => {
                let output = match args.last().map(String::as_str) {
                    Some("#{pane_id}") => "%42".to_owned(),
                    _ => self.pane_dead.clone(),
                };
                (true, format!("{output}\n"), String::new())
            }
            Some("show-options") => {
                let key = match args.get(3).map(String::as_str) {
                    Some("-s") => format!("server:{}", args[5]),
                    Some("-v") => format!("session:{}:{}", args[5], args[6]),
                    other => panic!("unexpected show-options scope: {other:?}, args={args:?}"),
                };
                match self.options.lock().unwrap().get(&key) {
                    Some(value) => (true, format!("{value}\n"), String::new()),
                    None => (false, String::new(), "invalid option".to_owned()),
                }
            }
            Some("set-option") => {
                let mut index = 2;
                let mut options = self.options.lock().unwrap();
                while index < args.len() {
                    assert_eq!(args[index], "set-option", "expected command sequence, args={args:?}");
                    let (key, value_index) = match args.get(index + 1).map(String::as_str) {
                        Some("-s") => (format!("server:{}", args[index + 2]), index + 3),
                        Some("-t") => (format!("session:{}:{}", args[index + 2], args[index + 3]), index + 4),
                        Some("-g") => (format!("global:{}", args[index + 2]), index + 3),
                        other => panic!("unexpected set-option scope: {other:?}, args={args:?}"),
                    };
                    options.insert(key, args[value_index].clone());
                    index = value_index + 1;
                    if index < args.len() {
                        assert_eq!(args[index], ";", "expected command separator, args={args:?}");
                        index += 1;
                    }
                }
                (true, String::new(), String::new())
            }
            Some("start-server")
            | Some("new-session")
            | Some("detach-client")
            | Some("if-shell")
            | Some("set-environment") => (true, String::new(), String::new()),
            Some("send-keys") if self.send_keys_fails => (
                false,
                String::new(),
                "tmux server unreachable (fake failure)".to_owned(),
            ),
            Some("capture-pane") => (true, String::new(), String::new()),
            Some("send-keys") => (true, String::new(), String::new()),
            other => panic!("unexpected tmux command: {other:?}, args={args:?}"),
        };
        Ok(CommandOutput {
            success,
            code: Some(if success { 0 } else { 1 }),
            stdout,
            stderr,
        })
    }
}

/// Build a [`CoordinatorSpawn`] from the individual pieces tests
/// construct piecemeal, so call sites keep the flat argument shape
/// they had before the struct existed.
fn spawn_ctx<'a>(
    work_db: &'a WorkDb,
    tmux: &'a Tmux,
    create_tmux: &'a Tmux,
    model: &'a str,
    working_directory: &'a Path,
    version_probe: &'a dyn ClaudeVersionProbe,
) -> CoordinatorSpawn<'a> {
    CoordinatorSpawn {
        work_db,
        tmux,
        create_tmux,
        instance_id: crate::work::MAIN_COORDINATOR_INSTANCE_ID,
        session_name: COORDINATOR_SESSION_NAME,
        model,
        effort: None,
        working_directory,
        main_working_directory: None,
        claude_home_override: None,
        version_probe,
        design_docs: offline_design_docs(),
        app_pid: None,
        engine_socket_path: None,
        experiment_arms: None,
        auto_compact_window: None,
        backend: CoordinatorBackend::Terminal,
        chat: None,
        engine_prompt_render: false,
        direct_developer_mode: false,
        threads_enabled: true,
        structured_handoff_enabled: false,
        worker_shell_single_registration: true,
    }
}

/// A GitHub reader that answers every call with "unreachable". The
/// tests here run against an empty products table, so no read happens;
/// this guards against one ever escaping to the network.
fn offline_design_docs() -> &'static Arc<boss_engine_design_docs::DesignDocsService> {
    static OFFLINE: std::sync::OnceLock<Arc<boss_engine_design_docs::DesignDocsService>> = std::sync::OnceLock::new();
    OFFLINE.get_or_init(|| {
        Arc::new(boss_engine_design_docs::DesignDocsService::with_source(Arc::new(
            OfflineGitHub,
        )))
    })
}

struct OfflineGitHub;

#[async_trait::async_trait]
impl boss_engine_design_docs::GitHubTreeSource for OfflineGitHub {
    async fn default_branch(&self, _owner: &str, _repo: &str) -> Result<String, boss_github::trees::TreeApiError> {
        Err(offline_error())
    }
    async fn head_sha(
        &self,
        _owner: &str,
        _repo: &str,
        _git_ref: &str,
    ) -> Result<String, boss_github::trees::TreeApiError> {
        Err(offline_error())
    }
    async fn markdown_tree(
        &self,
        _owner: &str,
        _repo: &str,
        _sha: &str,
    ) -> Result<boss_github::trees::RepoTree, boss_github::trees::TreeApiError> {
        Err(offline_error())
    }
    async fn fetch_blob(
        &self,
        _owner: &str,
        _repo: &str,
        _path: &str,
        _git_ref: &str,
        _etag: Option<&str>,
    ) -> Result<boss_github::trees::BlobFetch, boss_github::trees::TreeApiError> {
        Err(offline_error())
    }
}

fn offline_error() -> boss_github::trees::TreeApiError {
    boss_github::trees::TreeApiError {
        kind: boss_github::trees::TreeApiErrorKind::Unreachable,
        message: "tests run offline".to_owned(),
    }
}

fn fixture(server: FakeTmux) -> (WorkDb, Tmux, Arc<FakeTmux>, tempfile::TempDir) {
    let server = Arc::new(server);
    let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", server.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let dir = tempfile::tempdir().unwrap();
    (
        boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap(),
        tmux,
        server,
        dir,
    )
}

fn tmux_for(server: FakeTmux) -> (Tmux, Arc<FakeTmux>) {
    let server = Arc::new(server);
    let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", server.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    (tmux, server)
}

fn legacy_tmux_for(server: FakeTmux) -> (Tmux, Arc<FakeTmux>) {
    let server = Arc::new(server);
    let tmux = Tmux::for_legacy_label_server_with_runner("/usr/bin/tmux", server.clone()).unwrap();
    (tmux, server)
}

/// The shell command a recorded `new-session` call launched, if any.
fn new_session_command(calls: &[Vec<String>]) -> Option<String> {
    calls
        .iter()
        .find(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .and_then(|call| call.last().cloned())
}

fn start_brief(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(".claude").join(coordinator_handoff::START_BRIEF_FILENAME))
        .expect("start_new must write the session-start brief")
}

fn assert_no_credential(path: &Path, credential: &str) {
    for entry in std::fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_no_credential(&path, credential);
        } else {
            assert!(
                !std::fs::read_to_string(&path).unwrap().contains(credential),
                "{}",
                path.display()
            );
        }
    }
}

fn send_keys_calls(calls: &[Vec<String>]) -> Vec<&Vec<String>> {
    calls
        .iter()
        .filter(|call| call.get(2).map(String::as_str) == Some("send-keys") && call.iter().any(|a| a == "-l"))
        .collect()
}

fn is_server_option(call: &[String], option: &str, value: &str) -> bool {
    option_assignments(call).any(|assignment| assignment == ["-s", option, value])
}

fn is_global_option(call: &[String], option: &str, value: &str) -> bool {
    option_assignments(call).any(|assignment| assignment == ["-g", option, value])
}

fn option_assignments(call: &[String]) -> impl Iterator<Item = &[String]> {
    call[2..]
        .split(|argument| argument == ";")
        .filter_map(|command| command.strip_prefix(&["set-option".to_owned()]))
}

/// Boss-owned server options must be present in the recorded argv
/// by the time the caller returns an attach identity.
fn assert_extended_keys_applied(calls: &[Vec<String>]) {
    assert!(
        calls
            .iter()
            .any(|call| is_server_option(call, "terminal-features[100]", "xterm*:extkeys")),
        "expected set-option -s terminal-features[100] xterm*:extkeys, got {calls:?}"
    );
    assert!(
        calls.iter().any(|call| is_server_option(call, "extended-keys", "on")),
        "expected set-option -s extended-keys on, got {calls:?}"
    );
    assert!(
        calls.iter().any(|call| is_server_option(call, "focus-events", "on")),
        "expected set-option -s focus-events on, got {calls:?}"
    );
}

// --- legacy-server routing (`resolve_active_handle`) ---

#[tokio::test]
async fn resolve_active_handle_prefers_socket_when_no_legacy_coordinator_survives() {
    let (socket_tmux, _socket_server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let (legacy_tmux, _legacy_server) = legacy_tmux_for(FakeTmux::new(vec![], None, "0"));

    let resolved = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
    assert_eq!(resolved.operator_prefix(), socket_tmux.operator_prefix());
}

#[tokio::test]
async fn resolve_active_handle_routes_to_the_legacy_server_when_a_coordinator_survives_there() {
    let (socket_tmux, socket_server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let (legacy_tmux, _legacy_server) =
        legacy_tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("legacy-token"), "0"));

    let resolved = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
    assert_eq!(
        resolved.operator_prefix(),
        format!("tmux -L {}", boss_tmux::quote_for_shell(boss_tmux::SERVER_LABEL)),
        "a coordinator surviving on -L boss must be routed to instead of the durable socket",
    );
    assert!(
        socket_server
            .calls()
            .iter()
            .all(|call| call.get(2).map(String::as_str) == Some("list-sessions")),
        "resolution may probe the durable server but must not mutate it",
    );
}

#[tokio::test]
async fn resolve_active_handle_prefers_socket_without_probing_legacy_when_both_exist() {
    let (socket_tmux, socket_server) =
        tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("socket-token"), "0"));
    let (legacy_tmux, legacy_server) =
        legacy_tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("legacy-token"), "0"));
    let resolved = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
    assert!(std::ptr::eq(resolved, &socket_tmux));
    assert_eq!(socket_server.calls().len(), 1);
    assert_eq!(socket_server.calls()[0][2], "list-sessions");
    assert!(
        legacy_server.calls().is_empty(),
        "duplicate legacy session must not be probed"
    );
}

#[tokio::test]
async fn resolve_active_handle_falls_back_to_socket_with_no_legacy_handle() {
    let (socket_tmux, _socket_server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let resolved = resolve_active_handle(&socket_tmux, None).await;
    assert_eq!(resolved.operator_prefix(), socket_tmux.operator_prefix());
}

#[tokio::test(start_paused = true)]
async fn resolve_active_handle_times_out_a_hung_legacy_probe_when_socket_has_no_coordinator() {
    let (socket_tmux, socket_server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let (legacy_tmux, legacy_server) =
        legacy_tmux_for(FakeTmux::new(vec![], None, "0").delaying_list_sessions(Duration::from_secs(30)));

    let started = tokio::time::Instant::now();
    let resolved = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
    assert!(std::ptr::eq(resolved, &socket_tmux));
    assert_eq!(started.elapsed(), LEGACY_SESSION_PROBE_TIMEOUT);
    assert_eq!(socket_server.calls().len(), 1);
    assert_eq!(socket_server.calls()[0][2], "list-sessions");
    assert_eq!(legacy_server.calls().len(), 1);
    assert_eq!(legacy_server.calls()[0][2], "list-sessions");
}

/// A live coordinator surviving on the legacy server must be recovered
/// in place — options reapplied against `-L boss` — never shadowed by a
/// second coordinator spawned fresh on the durable socket.
#[tokio::test]
async fn ensure_for_attach_recovers_a_legacy_coordinator_without_spawning_a_second_one() {
    let (db, socket_tmux, socket_server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "legacy-token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("legacy-token").unwrap();
    let (legacy_tmux, legacy_server) =
        legacy_tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("legacy-token"), "0"));

    let active_tmux = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
    let record = ensure_for_attach(&spawn_ctx(
        &db,
        active_tmux,
        &socket_tmux,
        "opus",
        dir.path(),
        &NoneProbe,
    ))
    .await
    .unwrap();

    assert_eq!(record.spawn_state, "created");
    assert!(
        socket_server
            .calls()
            .iter()
            .all(|call| call.get(2).map(String::as_str) != Some("new-session")),
        "the durable socket must never see a new-session call while the legacy coordinator is live",
    );
    assert!(
        legacy_server
            .calls()
            .iter()
            .any(|call| call.get(2).map(String::as_str) == Some("set-option")),
        "the legacy session's options must be reapplied in place",
    );
}

#[tokio::test]
async fn ensure_without_record_writes_intent_before_new_session_and_mirrors_options() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let record = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    assert_eq!(record.spawn_state, "created");
    let calls = server.calls();
    assert_eq!(calls[0][2], "start-server");
    assert!(is_server_option(&calls[0], "exit-empty", "off"));
    assert!(is_global_option(&calls[0], "history-limit", "2000"));
    assert!(is_global_option(&calls[0], "remain-on-exit", "on"));
    assert_eq!(calls[1][2], "new-session");
    assert!(
        calls[1]
            .windows(2)
            .any(|pair| pair[0] == "-e" && pair[1].starts_with("BOSS_SPAWN_TOKEN="))
    );
    crate::tmux_session_options::assert_color_environment(&calls[1]);
    assert!(
        calls[1]
            .windows(2)
            .any(|pair| pair[0] == "-c" && Path::new(&pair[1]) == dir.path())
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.get(2).map(String::as_str) == Some("set-option"))
            .count(),
        2
    );
    assert!(calls.iter().any(|call| {
        option_assignments(call).any(|assignment| assignment == ["-t", COORDINATOR_SESSION_NAME, "status", "off"])
    }));
    assert!(calls.iter().any(|call| {
        option_assignments(call)
            .any(|assignment| assignment == ["-t", COORDINATOR_SESSION_NAME, "remain-on-exit", "on"])
    }));
    assert!(calls.iter().any(|call| {
        option_assignments(call).any(|assignment| assignment.get(2).map(String::as_str) == Some(SPAWN_TOKEN_OPTION))
    }));
    assert_extended_keys_applied(&calls);
}

#[tokio::test]
async fn new_session_records_the_injected_claude_version_without_a_real_probe() {
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let record = ensure_for_attach(&spawn_ctx(
        &db,
        &tmux,
        &tmux,
        "opus",
        dir.path(),
        &FixedProbe("2.1.237"),
    ))
    .await
    .unwrap();
    assert_eq!(record.launched_claude_version.as_deref(), Some("2.1.237"));
}

#[tokio::test]
async fn adopted_pre_version_tracking_session_seeds_once_without_overwriting() {
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM metadata WHERE key = ?1",
            ["coordinator.tmux_claude_version"],
        )
        .unwrap();

    let adopted = ensure_for_attach(&spawn_ctx(
        &db,
        &tmux,
        &tmux,
        "opus",
        dir.path(),
        &FixedProbe("2.1.238"),
    ))
    .await
    .unwrap();
    assert_eq!(adopted.launched_claude_version.as_deref(), Some("2.1.238"));
    assert_eq!(
        db.coordinator_tmux_record()
            .unwrap()
            .unwrap()
            .launched_claude_version
            .as_deref(),
        Some("2.1.238"),
        "adoption persists its current-version baseline"
    );

    let later_adopt = ensure_for_attach(&spawn_ctx(
        &db,
        &tmux,
        &tmux,
        "opus",
        dir.path(),
        &FixedProbe("2.1.239"),
    ))
    .await
    .unwrap();
    assert_eq!(
        later_adopt.launched_claude_version.as_deref(),
        Some("2.1.238"),
        "a later adoption must retain the original baseline"
    );
}

#[tokio::test]
async fn adopted_session_with_failed_probe_leaves_baseline_missing_for_retry() {
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM metadata WHERE key = ?1",
            ["coordinator.tmux_claude_version"],
        )
        .unwrap();

    let adopted = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    assert_eq!(
        adopted.launched_claude_version, None,
        "a failed probe must not fabricate an empty baseline"
    );
    assert!(
        db.coordinator_tmux_claude_version_is_missing().unwrap(),
        "the baseline must still read as missing after a failed probe"
    );

    let retried = ensure_for_attach(&spawn_ctx(
        &db,
        &tmux,
        &tmux,
        "opus",
        dir.path(),
        &FixedProbe("2.1.238"),
    ))
    .await
    .unwrap();
    assert_eq!(
        retried.launched_claude_version.as_deref(),
        Some("2.1.238"),
        "the next adoption must retry seeding successfully"
    );
}

#[tokio::test]
async fn intended_live_session_repairs_its_tmux_mirrors() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    let record = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    assert_eq!(record.spawn_state, "created");
    let calls = server.calls();
    assert!(calls.iter().any(|call| {
        option_assignments(call).any(|assignment| assignment == ["-t", COORDINATOR_SESSION_NAME, "status", "off"])
    }));
    assert!(calls.iter().any(|call| {
        option_assignments(call).any(|assignment| assignment.get(2).map(String::as_str) == Some("@boss_spawn_token"))
    }));
    assert!(calls.iter().any(|call| {
        option_assignments(call).any(|assignment| assignment.get(2).map(String::as_str) == Some("remain-on-exit"))
    }));
}

#[tokio::test]
async fn existing_live_session_reapplies_boss_presentation_options() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();

    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    let calls = server.calls();
    assert!(calls.iter().any(|call| {
        option_assignments(call).any(|assignment| assignment == ["-t", COORDINATOR_SESSION_NAME, "status", "off"])
    }));
    assert_extended_keys_applied(&calls);
}

#[tokio::test]
async fn restart_if_dead_on_a_live_session_converges_tmux_options() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();

    let replacement = restart_if_dead(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe), 1)
        .await
        .unwrap();
    assert!(replacement.is_none(), "a live session must not force reattach");
    assert_extended_keys_applied(&server.calls());

    let calls_before_second_pass = server.calls().len();
    let replacement = restart_if_dead(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe), 1)
        .await
        .unwrap();
    assert!(replacement.is_none(), "a live session must not force reattach");
    assert!(
        server.calls()[calls_before_second_pass..]
            .iter()
            .all(|call| call.get(2).map(String::as_str) != Some("set-option")),
        "a second pass over converged options must not set any options"
    );
}

#[tokio::test]
async fn dead_matching_session_is_killed_before_recreation() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "1"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    let calls = server.calls();
    let kill = calls
        .iter()
        .position(|call| call.get(2).map(String::as_str) == Some("if-shell"))
        .unwrap();
    let new = calls
        .iter()
        .position(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .unwrap();
    assert!(kill < new);
    assert_eq!(calls[kill - 1][2], "detach-client");
    assert_eq!(calls[kill - 1][4], format!("={COORDINATOR_SESSION_NAME}"));
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn supervisor_pane_dead_recreate_writes_audit_evidence() {
    let _audit_globals = audit::lock_audit_globals_for_tests();
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "1"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created_with_pane("token", "%old")
        .unwrap();
    let audit_path = audit::default_audit_log_path().expect("a test process always resolves an isolated audit path");

    let record = restart_if_dead(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe), 1)
        .await
        .unwrap()
        .expect("dead pane must be recreated");

    let last = std::fs::read_to_string(&audit_path)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["new_spawn_token"] == record.spawn_token)
        .expect("expected a coordinator_recreate audit record");
    assert_eq!(last["event"], "coordinator_recreate");
    assert_eq!(last["trigger"], "tmux_supervisor");
    assert_eq!(last["reason"], "pane_dead");
    assert_eq!(last["liveness_evidence"]["failed_check"], "tmux_pane_dead");
    assert_eq!(last["liveness_evidence"]["observed"], "1");
    assert_eq!(last["existing_session_disposition"], "engine_killed_session");
    assert_eq!(last["existing_process_disposition"], "already_exited_pane_dead");
    assert_eq!(last["old_pane_id"], "%42");
    assert_eq!(last["new_pane_id"], "%42");
    assert_eq!(last["restart_churn"]["count"], 2);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn supervisor_missing_session_recreate_writes_audit_evidence() {
    let _audit_globals = audit::lock_audit_globals_for_tests();
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created_with_pane("token", "%old")
        .unwrap();
    let audit_path = audit::default_audit_log_path().expect("a test process always resolves an isolated audit path");

    let record = restart_if_dead(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe), 0)
        .await
        .unwrap()
        .expect("missing session must be recreated");

    let last = std::fs::read_to_string(&audit_path)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["new_spawn_token"] == record.spawn_token)
        .expect("expected a coordinator_recreate audit record");
    assert_eq!(last["event"], "coordinator_recreate");
    assert_eq!(last["liveness_evidence"]["failed_check"], "tmux_session_exists");
    assert_eq!(last["liveness_evidence"]["observed"], "false");
    assert_eq!(last["existing_session_disposition"], "already_gone");
    assert_eq!(last["existing_process_disposition"], "session_absent");
}

#[tokio::test]
async fn mismatched_live_token_errors_without_killing() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("other"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
    assert!(
        ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .is_err()
    );
    assert!(
        !server
            .calls()
            .iter()
            .any(|call| call.get(2).map(String::as_str) == Some("if-shell"))
    );
}

#[tokio::test]
async fn live_matching_token_session_is_preserved_without_kill() {
    // A healthy matching-token session is never recreated, regardless
    // of the requested model (model replacement is confirmation-gated).
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();

    let record = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "sonnet", dir.path(), &NoneProbe))
        .await
        .unwrap();

    assert_eq!(record.model, "opus");
    assert!(
        !server
            .calls()
            .iter()
            .any(|call| call.get(2).map(String::as_str) == Some("if-shell")
                || call.get(2).map(String::as_str) == Some("new-session"))
    );
}

#[tokio::test]
async fn unprepared_working_directory_bails_before_new_session() {
    let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let missing = PathBuf::from("/tmp/boss-coordinator-session-does-not-exist");
    let err = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", &missing, &NoneProbe))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not prepared"), "unexpected error: {err:#}");
    assert!(
        server.calls().is_empty(),
        "tmux must not be invoked when the session directory is missing"
    );
}

#[tokio::test]
async fn engine_prompt_render_prepares_missing_session_directory() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let session = dir.path().join("unprepared-session");
    assert!(!session.exists());
    let mut spawn = spawn_ctx(&db, &tmux, &tmux, "opus", &session, &NoneProbe);
    spawn.engine_prompt_render = true;
    ensure_for_attach(&spawn).await.unwrap();
    assert!(session.join("CLAUDE.md").is_file());
    assert!(session.join("AGENTS.md").is_file());
    assert!(session.join(".claude").join("settings.local.json").is_file());
    assert!(
        server
            .calls()
            .iter()
            .any(|call| call.get(2).map(String::as_str) == Some("new-session")),
        "prepared session must proceed to new-session"
    );
}

#[tokio::test]
async fn stale_confirmation_does_not_kill_current_session() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
    assert!(
        recreate_after_confirmation(
            &spawn_ctx(&db, &tmux, &tmux, "sonnet", dir.path(), &NoneProbe),
            "stale",
            CoordinatorRecreateReason::OperatorReset,
            false,
        )
        .await
        .is_err()
    );
    assert!(
        !server
            .calls()
            .iter()
            .any(|call| call.get(2).map(String::as_str) == Some("if-shell"))
    );
}

// --- operator-confirmed reset (`recreate_after_confirmation`) ---

// The default `#[tokio::test]` flavor is single-threaded (`current_thread`),
// so holding this std `Mutex` across the `recreate_after_confirmation` await
// below cannot deadlock or block a sibling worker thread here; it is exactly
// what serializes this test against the other `AUDIT_PATH` mutators in this
// binary for the whole operation, not just around one call, which is the
// point (see `audit::lock_audit_globals_for_tests`'s docs). `resolve_path`
// always resolves to this test process's isolated root (see
// `boss_log_files::is_test_process`), deterministically on every call, so
// there is nothing to redirect and nothing to race for — this test reads
// back the *last* line of that shared file rather than a private one.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn operator_reset_kills_old_session_and_creates_a_fresh_one() {
    let _audit_globals = audit::lock_audit_globals_for_tests();

    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created_with_pane("token", "%old")
        .unwrap();

    let record = recreate_after_confirmation(
        &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &FixedProbe("2.1.238")),
        "token",
        CoordinatorRecreateReason::OperatorReset,
        false,
    )
    .await
    .unwrap();

    assert_ne!(record.spawn_token, "token", "the replacement must mint a fresh token");
    assert_eq!(record.spawn_state, "created");
    assert_eq!(record.launched_claude_version.as_deref(), Some("2.1.238"));

    let calls = server.calls();
    let kill = calls
        .iter()
        .position(|call| {
            call.get(2).map(String::as_str) == Some("if-shell")
                && call
                    .get(5)
                    .is_some_and(|a| a == &format!("={COORDINATOR_SESSION_NAME}:"))
        })
        .expect("expected a kill-session for the coordinator");
    let old_pane_read = calls
        .iter()
        .position(|call| {
            call.get(2).map(String::as_str) == Some("display-message")
                && call.last().map(String::as_str) == Some("#{pane_id}")
        })
        .expect("expected a live pane-id read for the coordinator");
    let new = calls
        .iter()
        .position(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .expect("expected a new-session for the replacement");
    assert!(
        kill < new,
        "the old session must be killed before the replacement is created"
    );
    assert!(
        old_pane_read < kill,
        "the old pane id must be refreshed from the live session before it is killed"
    );

    let audit_path = audit::default_audit_log_path().expect("a test process always resolves its isolated audit path");
    let contents = std::fs::read_to_string(&audit_path).unwrap_or_default();
    // Match on this test's own freshly-minted `new_spawn_token` rather
    // than file position: several sibling tests in this module also call
    // `recreate_after_confirmation`, each appending its own
    // `coordinator_recreate` record to the same shared audit file, so
    // "the last line" is not reliably this test's own record.
    let record_line = contents
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["event"] == "coordinator_recreate" && v["new_spawn_token"] == record.spawn_token)
        .expect("expected a coordinator_recreate audit record for this test's own fresh spawn token");
    assert_eq!(record_line["outcome"], "success");
    assert_eq!(record_line["reason"], "recreate_operator_reset");
    assert_eq!(record_line["trigger"], "operator_confirmation");
    assert_eq!(record_line["existing_session_disposition"], "engine_killed_session");
    assert_eq!(record_line["existing_process_disposition"], "live_when_terminated");
    assert_eq!(record_line["old_pane_id"], "%42");
    assert_eq!(record_line["new_pane_id"], "%42");
    assert!(
        record_line["liveness_evidence"]["last_passed_at_epoch_s"]
            .as_i64()
            .is_some()
    );
    assert!(
        record_line["relaunch_command"]
            .as_str()
            .is_some_and(|command| command.contains("initial-prompt.py 'claude'"))
    );
}

#[tokio::test]
async fn operator_reset_new_session_carries_current_binary_and_environment() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();

    let record = recreate_after_confirmation(
        &spawn_ctx(&db, &tmux, &tmux, "sonnet", dir.path(), &NoneProbe),
        "token",
        CoordinatorRecreateReason::OperatorReset,
        false,
    )
    .await
    .unwrap();

    let calls = server.calls();
    let new_session = calls
        .iter()
        .find(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .expect("expected a new-session call");
    assert!(
        new_session
            .windows(2)
            .any(|pair| pair[0] == "-e" && pair[1] == format!("{SPAWN_TOKEN_ENV}={}", record.spawn_token)),
        "the replacement must launch with its own fresh spawn token, got {new_session:?}"
    );
    assert!(
        new_session
            .windows(2)
            .any(|pair| pair[0] == "-e" && pair[1].starts_with(&format!("{SESSION_SCHEMA_ENV}="))),
        "the replacement must mirror the current session schema, got {new_session:?}"
    );
    crate::tmux_session_options::assert_color_environment(new_session);
    assert!(
        new_session
            .iter()
            .any(|arg| arg.contains("initial-prompt.py 'claude' --model") && arg.contains("sonnet")),
        "the replacement must launch the current claude binary with the requested model, got {new_session:?}"
    );
    assert!(
        new_session.iter().any(|arg| arg.contains("--settings")
            && arg.contains(&boss_ssh_transport::shell_quote(inbox::COORDINATOR_INBOUND_SETTINGS))),
        "the coordinator must explicitly accept cross-session input for reset delivery, got {new_session:?}"
    );
}

#[tokio::test]
async fn operator_reset_never_touches_worker_sessions() {
    const WORKER_SESSION: &str = "boss-slot1-exec123";
    let (db, tmux, server, dir) = fixture(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME, WORKER_SESSION],
        Some("token"),
        "0",
    ));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();

    recreate_after_confirmation(
        &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
        "token",
        CoordinatorRecreateReason::OperatorReset,
        false,
    )
    .await
    .unwrap();

    assert!(
        server.calls().iter().all(|call| {
            call.get(2).map(String::as_str) != Some("if-shell")
                || call
                    .get(5)
                    .is_some_and(|a| a == &format!("={COORDINATOR_SESSION_NAME}:"))
        }),
        "no kill-session may name anything but the coordinator session"
    );
}

#[tokio::test]
async fn operator_reset_leaves_no_orphaned_session_behind() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();

    recreate_after_confirmation(
        &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
        "token",
        CoordinatorRecreateReason::OperatorReset,
        false,
    )
    .await
    .unwrap();

    let calls = server.calls();
    let kills = calls
        .iter()
        .filter(|call| call.get(2).map(String::as_str) == Some("if-shell"))
        .count();
    let creates = calls
        .iter()
        .filter(|call| call.get(2).map(String::as_str) == Some("new-session"))
        .count();
    assert_eq!(kills, 1, "expected exactly one kill-session, got {kills}");
    assert_eq!(creates, 1, "expected exactly one new-session, got {creates}");
}

#[tokio::test]
async fn operator_reset_surfaces_a_failure_to_create_the_replacement() {
    let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();

    let missing = PathBuf::from("/tmp/boss-coordinator-reset-does-not-exist");
    let err = recreate_after_confirmation(
        &spawn_ctx(&db, &tmux, &tmux, "opus", &missing, &NoneProbe),
        "token",
        CoordinatorRecreateReason::OperatorReset,
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not prepared"), "unexpected error: {err:#}");
}

// --- coordinator session handoff brief ---

#[tokio::test]
async fn fresh_session_launches_with_the_start_brief_as_its_initial_prompt() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();

    let (tmux, server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    let command = new_session_command(&server.calls()).expect("a new-session call");
    assert!(command.contains("initial-prompt.py"), "{command}");
    assert!(!command.contains("$(cat"), "{command}");
    assert!(!command.contains("NO HANDOFF"), "{command}");
    assert_eq!(
        std::fs::read_to_string(
            dir.path()
                .with_extension("coordinator-input")
                .join("initial-prompt.txt")
        )
        .unwrap(),
        prepare_session_start_brief(
            &db,
            dir.path(),
            None,
            CoordinatorStartReason::FirstCreation,
            &[],
            None,
            crate::coordinator_tmux::session_start::BriefCredential {
                spawn_token: &db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
                codex_inline_handoff_write: false,
                threads_enabled: true,
                structured_handoff_enabled: false,
            },
        ),
    );
    let brief = start_brief(dir.path());
    assert!(
        brief.contains("NO HANDOFF: none is expected"),
        "the very first session must not be told a handoff is missing, got {brief:?}"
    );
    assert!(brief.contains("first coordinator session on this engine"), "{brief}");
    let authorization = db.coordinator_handoff_authorization().unwrap().unwrap();
    assert!(!brief.contains(&authorization));
    assert_no_credential(dir.path(), &authorization);
    assert!(
        !server.calls().iter().flatten().any(|arg| arg.contains(&authorization)),
        "credential must not be exported to tmux or launch arguments"
    );
    assert!(
        !std::fs::read_to_string(dir.path().join(RENDERED_PROMPT_FILENAME))
            .unwrap()
            .contains(&authorization)
    );
    use std::os::unix::fs::PermissionsExt;
    let brief_path = dir
        .path()
        .join(".claude")
        .join(coordinator_handoff::START_BRIEF_FILENAME);
    assert_eq!(
        std::fs::metadata(brief_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[tokio::test]
async fn restart_after_a_dead_pane_briefs_the_handoff_the_ended_session_wrote() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    db.set_coordinator_handoff(
        "- greyarea is shut down (operator said so)",
        &created.spawn_token,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
    .unwrap();

    // The claude process exited; the tmux session survives with a dead pane.
    let (tmux, server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "1",
    ));
    let replacement = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    assert_ne!(replacement.spawn_token, created.spawn_token);
    assert!(new_session_command(&server.calls()).is_some());

    let brief = start_brief(dir.path());
    assert!(
        brief.contains("HANDOFF PRESENT: written by the session that just ended"),
        "{brief}"
    );
    assert!(brief.contains("claude process exited"), "{brief}");
    assert!(brief.contains("- greyarea is shut down (operator said so)"), "{brief}");
    assert!(!brief.contains("HANDOFF STALE"), "{brief}");
}

#[tokio::test]
async fn restart_with_no_handoff_ever_written_is_loud_about_it() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    // The whole tmux session vanished (engine/tmux restart) with no
    // handoff ever written.
    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], Some(&created.spawn_token), "0"));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    let brief = start_brief(dir.path());
    assert!(brief.contains("NO HANDOFF AVAILABLE"), "{brief}");
    assert!(brief.contains("tmux session no longer existed"), "{brief}");
    assert!(brief.contains("the session that just ended (started"), "{brief}");
    assert!(!brief.contains("none is expected"), "{brief}");
}

#[tokio::test]
async fn restart_flags_a_handoff_from_an_earlier_session_as_stale() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    // Written by some session before `created` — the one that just
    // ended was killed before it ever refreshed it.
    db.set_coordinator_handoff("- old fact", "an-older-session", 1_700_000_000)
        .unwrap();

    let (tmux, _server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "1",
    ));
    ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();

    let brief = start_brief(dir.path());
    assert!(brief.contains("HANDOFF STALE"), "{brief}");
    assert!(brief.contains("recorded no handoff update"), "{brief}");
    assert!(brief.contains("- old fact"), "{brief}");
}

#[tokio::test]
async fn operator_reset_brief_names_the_reset_and_an_unreadable_handoff() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    db.set_metadata(crate::work::HANDOFF_METADATA_KEY, "{corrupt").unwrap();

    let (tmux, _server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    recreate_after_confirmation(
        &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
        &created.spawn_token,
        CoordinatorRecreateReason::OperatorReset,
        false,
    )
    .await
    .unwrap();

    let brief = start_brief(dir.path());
    assert!(brief.contains("operator explicitly reset the coordinator"), "{brief}");
    assert!(brief.contains("HANDOFF UNREADABLE"), "{brief}");
    assert!(brief.contains("not valid JSON"), "{brief}");
    assert!(!brief.contains("NO HANDOFF AVAILABLE"), "{brief}");
}

#[tokio::test]
async fn adopting_a_healthy_session_refreshes_stale_instructions_and_nudges() {
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let prompt = dir.path().join(RENDERED_PROMPT_FILENAME);
    std::fs::write(&prompt, "prompt from the previous build").unwrap();
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
    let stale_hash = prompt_nudge::hash_rendered_prompt(dir.path()).unwrap();
    db.set_metadata(PROMPT_NUDGE_HASH_KEY, &stale_hash).unwrap();

    let (tmux, server) = tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    let mut spawn = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    spawn.engine_prompt_render = true;
    ensure_for_attach(&spawn).await.unwrap();

    assert!(std::fs::read_to_string(&prompt).unwrap().starts_with("# The Boss\n"));
    assert!(dir.path().join(".claude/settings.local.json").is_file());
    let calls = server.calls();
    assert!(!send_keys_calls(&calls).is_empty(), "{calls:?}");
    assert!(new_session_command(&calls).is_none(), "{calls:?}");
    assert!(
        !calls.iter().any(|call| call.iter().any(|arg| arg == "kill-session")),
        "{calls:?}"
    );
}

const PHONE: &str = "device:phone";

/// A secondary whose session ran under `token-phone` and was then stopped
/// by the idle reaper. The fake tmux never lists a session, so every ensure
/// finds the recorded one missing and replaces it.
fn idle_reaped_secondary() -> (WorkDb, Tmux, tempfile::TempDir) {
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    db.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
        crate::work::CoordinatorSpawnTarget {
            instance_id: PHONE,
            session_name: "boss-coordinator-phone",
            spawn_token: "token-phone",
        },
        ("opus", None),
        (crate::work::CoordinatorDriver::Claude, None),
        CoordinatorBackend::Terminal,
        (None, None, Some("first_creation")),
    )
    .unwrap();
    db.record_coordinator_tmux_session_created_for_instance(PHONE, "token-phone")
        .unwrap();
    db.mark_coordinator_idle_reaped_for_instance(PHONE).unwrap();
    (db, tmux, dir)
}

async fn respawn_phone(db: &WorkDb, tmux: &Tmux, dir: &Path) -> CoordinatorTmuxRecord {
    let mut spawn = spawn_ctx(db, tmux, tmux, "opus", dir, &NoneProbe);
    spawn.instance_id = PHONE;
    spawn.session_name = "boss-coordinator-phone";
    ensure_for_attach(&spawn).await.unwrap()
}

#[tokio::test]
async fn an_idle_reap_reason_applies_to_one_respawn_only() {
    let (db, tmux, dir) = idle_reaped_secondary();

    let respawned = respawn_phone(&db, &tmux, dir.path()).await;
    assert_eq!(respawned.pending_start_reason.as_deref(), Some("idle_reap"));

    let replaced = respawn_phone(&db, &tmux, dir.path()).await;
    assert_ne!(replaced.spawn_token, respawned.spawn_token);
    assert_eq!(replaced.pending_start_reason.as_deref(), Some("session_missing"));
}

#[tokio::test]
async fn a_later_handoff_is_not_shadowed_by_an_old_idle_reap_note() {
    let (db, tmux, dir) = idle_reaped_secondary();
    db.set_coordinator_idle_reap_handoff("- idle note", "token-phone", PHONE, 1_756_800_000)
        .unwrap();

    let respawned = respawn_phone(&db, &tmux, dir.path()).await;
    assert!(start_brief(dir.path()).contains("- idle note"));

    db.set_coordinator_handoff_for_instance("- newer fact", &respawned.spawn_token, PHONE, 1_756_800_100, None)
        .unwrap();
    respawn_phone(&db, &tmux, dir.path()).await;

    let brief = start_brief(dir.path());
    assert!(brief.contains("- newer fact"), "{brief}");
    assert!(!brief.contains("- idle note"), "{brief}");
}

const ORPHANED_PHONE_NOTE: &str = "- phone note for main";

/// Hand revoked-phone notes to `main`, then start a real main session.
async fn start_main_after_revoked_phone_notes(structured: bool) -> (WorkDb, tempfile::TempDir, String) {
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    db.set_coordinator_reset_notes(ORPHANED_PHONE_NOTE, "tok-phone", "device:lost", now)
        .unwrap();
    db.hand_over_revoked_device_notes("device:lost", None, true, now)
        .unwrap();
    assert_eq!(db.pending_orphaned_working_notes().unwrap().len(), 1);

    let mut spawn = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    spawn.structured_handoff_enabled = structured;
    ensure_for_attach(&spawn).await.unwrap();
    let brief = start_brief(dir.path());
    (db, dir, brief)
}

#[tokio::test]
async fn main_session_start_includes_orphaned_working_notes_once_and_deletes_them() {
    let (db, dir, brief) = start_main_after_revoked_phone_notes(true).await;
    assert!(brief.contains("## Notes from revoked phones"), "{brief}");
    assert_eq!(
        brief.matches(ORPHANED_PHONE_NOTE).count(),
        1,
        "revoked-phone notes must appear once in main's start brief: {brief}"
    );
    assert!(
        db.pending_orphaned_working_notes().unwrap().is_empty(),
        "session start must retire delivered revoked-phone notes"
    );
    let authorization = db.coordinator_handoff_authorization().unwrap().unwrap();
    assert_no_credential(dir.path(), &authorization);
    let delivered = std::fs::read_to_string(
        dir.path()
            .with_extension("coordinator-input")
            .join("initial-prompt.txt"),
    )
    .unwrap();
    assert!(
        delivered.contains(ORPHANED_PHONE_NOTE),
        "delivered prompt must include revoked-phone notes: {delivered}"
    );
    assert!(
        delivered.contains(&authorization),
        "delivered prompt must include the write credential"
    );
}

#[tokio::test]
async fn main_session_start_omits_orphaned_working_notes_when_structured_handoff_is_off() {
    let (db, _dir, brief) = start_main_after_revoked_phone_notes(false).await;
    assert!(!brief.contains("## Notes from revoked phones"), "{brief}");
    assert!(
        !brief.contains(ORPHANED_PHONE_NOTE),
        "flag-off start brief must omit revoked-phone notes: {brief}"
    );
    assert_eq!(
        db.pending_orphaned_working_notes().unwrap().len(),
        1,
        "flag-off start must leave the revoked-phone row pending"
    );
}
