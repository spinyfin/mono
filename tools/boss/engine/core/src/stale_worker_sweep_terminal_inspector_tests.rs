//! The tmux terminal inspector: liveness classification, diagnostics, and the
//! observations it persists and logs.

use super::*;

/// An example `#{pane_current_command}` value carried through
/// [`TerminalLiveness::Alive`] as a diagnostic only — never compared
/// against anything by the classifier. A live Boss coordinator pane
/// reported `#{pane_current_command}` as `2.1.235` (observed
/// 2026-08-19) — a version string, not a binary name. Worker panes are
/// spawned as `<login-shell> -l -i -c '. .boss/<script>'`, so this field
/// is the sourced script's current child (`claude` when the descriptor
/// is on PATH as itself; otherwise `node`, the shell, or a version
/// string like the coordinator observation).
const CLASSIFIER_DRIVER_BINARY: &str = "claude";

struct ScriptedTmux {
    sessions: Vec<String>,
    tokens: std::collections::HashMap<String, String>,
    fields: std::collections::HashMap<(String, String), String>,
    failing_fields: std::collections::HashSet<(String, String)>,
    calls: StdMutex<Vec<Vec<String>>>,
}

impl ScriptedTmux {
    fn new() -> Self {
        Self {
            sessions: Vec::new(),
            tokens: std::collections::HashMap::new(),
            fields: std::collections::HashMap::new(),
            failing_fields: std::collections::HashSet::new(),
            calls: StdMutex::new(Vec::new()),
        }
    }

    fn with_session(mut self, name: &str, token: &str) -> Self {
        self.sessions.push(name.to_owned());
        self.tokens.insert(name.to_owned(), token.to_owned());
        self
    }

    fn with_field(mut self, session: &str, format: &str, value: &str) -> Self {
        self.fields
            .insert((session.to_owned(), format.to_owned()), value.to_owned());
        self
    }

    fn with_failing_field(mut self, session: &str, format: &str) -> Self {
        self.failing_fields.insert((session.to_owned(), format.to_owned()));
        self
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

fn ok_tmux(stdout: impl Into<String>) -> boss_tmux::CommandOutput {
    boss_tmux::CommandOutput {
        success: true,
        code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

#[async_trait]
impl boss_tmux::CommandRunner for ScriptedTmux {
    async fn run(
        &self,
        _program: &std::path::Path,
        args: &[std::ffi::OsString],
        _cwd: Option<&std::path::Path>,
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        self.calls.lock().unwrap().push(args.clone());
        match args.get(2).map(String::as_str) {
            Some("list-sessions") => {
                let stdout = self
                    .sessions
                    .iter()
                    .map(|name| format!("{name}\t\n"))
                    .collect::<String>();
                Ok(ok_tmux(stdout))
            }
            Some("show-environment") => {
                let session = &args[4];
                let var = args[5].as_str();
                match self.tokens.get(session) {
                    Some(value) if var == boss_tmux::TMUX_SPAWN_TOKEN_ENV => Ok(ok_tmux(format!("{var}={value}\n"))),
                    _ => Ok(boss_tmux::CommandOutput {
                        success: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: format!("unknown variable: {var}"),
                    }),
                }
            }
            Some("display-message") => {
                let session = &args[5];
                let format = &args[6];
                if self.failing_fields.contains(&(session.clone(), format.clone())) {
                    return Ok(boss_tmux::CommandOutput {
                        success: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: format!("can't find pane: {format}"),
                    });
                }
                match self.fields.get(&(session.clone(), format.clone())) {
                    Some(value) => Ok(ok_tmux(format!("{value}\n"))),
                    None => Ok(ok_tmux("\n")),
                }
            }
            other => panic!("unexpected tmux command in inspector test: {other:?} (full args={args:?})"),
        }
    }
}

fn stamp_tmux_run(db: &WorkDb, execution_id: &str, session: &str, token: &str) {
    db.start_execution_run(execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    assert!(
        db.record_tmux_spawn_intent_for_execution(execution_id, "boss", session, token)
            .unwrap()
    );
    assert!(
        db.record_tmux_session_created_for_execution(execution_id, token, 4242)
            .unwrap()
    );
}

async fn inspect_with(
    db: WorkDb,
    execution_id: &str,
    server: ScriptedTmux,
) -> (Result<Option<TerminalLiveness>>, Vec<Vec<String>>) {
    let server = std::sync::Arc::new(server);
    let tmux = Tmux::with_runner_and_socket(
        "/opt/homebrew/bin/tmux",
        std::sync::Arc::clone(&server) as std::sync::Arc<dyn boss_tmux::CommandRunner>,
        boss_tmux::TEST_SOCKET_PATH,
    )
    .unwrap();
    let inspector = TmuxWorkerTerminalInspector::new(std::sync::Arc::new(db), tmux, None);
    let verdict = inspector.inspect(execution_id).await;
    (verdict, server.calls())
}

#[tokio::test]
async fn inspector_live_pane_reports_diagnostics_only() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, calls) = inspect_with(
        db,
        &execution_id,
        ScriptedTmux::new()
            .with_session("boss-worker-1", "tok-1")
            .with_field("boss-worker-1", "#{pane_dead}", "0")
            .with_field("boss-worker-1", "#{window_activity}", "9000")
            .with_field("boss-worker-1", "#{pane_current_command}", CLASSIFIER_DRIVER_BINARY),
    )
    .await;

    // `window_activity_epoch_secs`/`pane_current_command` are carried
    // through as diagnostics only — the inspector never resolves the
    // run's driver or compares against it.
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Alive {
            session_name: "boss-worker-1".to_owned(),
            window_activity_epoch_secs: Some(9000),
            pane_current_command: Some(CLASSIFIER_DRIVER_BINARY.to_owned()),
        })
    );
    assert_eq!(
        calls,
        vec![
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "list-sessions".to_owned(),
                "-F".to_owned(),
                "#{session_name}\t#{@boss_spawn_token}".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "show-environment".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "BOSS_SPAWN_TOKEN".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "#{pane_dead}".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "#{window_activity}".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "#{pane_current_command}".to_owned(),
            ],
        ]
    );
}

#[tokio::test]
async fn inspector_missing_session_is_dead() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, calls) = inspect_with(db, &execution_id, ScriptedTmux::new()).await;
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Dead {
            session_name: "boss-worker-1".to_owned(),
            evidence: DeadPaneEvidence::SessionAbsent,
        })
    );
    assert_eq!(
        calls,
        vec![vec![
            "-S".to_owned(),
            boss_tmux::TEST_SOCKET_PATH.to_owned(),
            "list-sessions".to_owned(),
            "-F".to_owned(),
            "#{session_name}\t#{@boss_spawn_token}".to_owned(),
        ]]
    );
}

#[tokio::test]
async fn inspector_token_mismatch_is_dead() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, calls) = inspect_with(
        db,
        &execution_id,
        ScriptedTmux::new().with_session("boss-worker-1", "other-token"),
    )
    .await;
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Dead {
            session_name: "boss-worker-1".to_owned(),
            evidence: DeadPaneEvidence::SpawnTokenMismatch,
        })
    );
    assert_eq!(
        calls,
        vec![
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "list-sessions".to_owned(),
                "-F".to_owned(),
                "#{session_name}\t#{@boss_spawn_token}".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "show-environment".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "BOSS_SPAWN_TOKEN".to_owned(),
            ],
        ]
    );
}

#[tokio::test]
async fn inspector_pane_dead_carries_status() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, calls) = inspect_with(
        db,
        &execution_id,
        ScriptedTmux::new()
            .with_session("boss-worker-1", "tok-1")
            .with_field("boss-worker-1", "#{pane_dead}", "1")
            .with_field("boss-worker-1", "#{pane_dead_status}", "143"),
    )
    .await;
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Dead {
            session_name: "boss-worker-1".to_owned(),
            evidence: DeadPaneEvidence::PaneExited {
                pane_dead_status: Some("143".to_owned()),
            },
        })
    );
    assert_eq!(
        calls,
        vec![
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "list-sessions".to_owned(),
                "-F".to_owned(),
                "#{session_name}\t#{@boss_spawn_token}".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "show-environment".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "BOSS_SPAWN_TOKEN".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "#{pane_dead}".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "#{pane_dead_status}".to_owned(),
            ],
            vec![
                "-S".to_owned(),
                boss_tmux::TEST_SOCKET_PATH.to_owned(),
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                "boss-worker-1".to_owned(),
                "#{window_activity}".to_owned(),
            ],
        ]
    );
}

#[tokio::test]
async fn inspector_unparseable_window_activity_is_still_alive() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, _) = inspect_with(
        db,
        &execution_id,
        ScriptedTmux::new()
            .with_session("boss-worker-1", "tok-1")
            .with_field("boss-worker-1", "#{pane_dead}", "0")
            .with_field("boss-worker-1", "#{window_activity}", "not-a-number")
            .with_field("boss-worker-1", "#{pane_current_command}", "claude"),
    )
    .await;
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Alive {
            session_name: "boss-worker-1".to_owned(),
            window_activity_epoch_secs: None,
            pane_current_command: Some("claude".to_owned()),
        }),
        "unparseable window_activity is a missing diagnostic, not a probe failure"
    );
}

#[tokio::test]
async fn inspector_unreadable_pane_current_command_is_still_alive() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, _) = inspect_with(
        db,
        &execution_id,
        ScriptedTmux::new()
            .with_session("boss-worker-1", "tok-1")
            .with_field("boss-worker-1", "#{pane_dead}", "0")
            .with_field("boss-worker-1", "#{window_activity}", "9000")
            .with_failing_field("boss-worker-1", "#{pane_current_command}"),
    )
    .await;
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Alive {
            session_name: "boss-worker-1".to_owned(),
            window_activity_epoch_secs: Some(9000),
            pane_current_command: None,
        }),
        "unreadable pane_current_command is a missing diagnostic, not a probe failure"
    );
}

// A `#{pane_current_command}` that differs from the driver binary (e.g.
// Claude sourced through a login shell that hasn't exec'd it yet) is
// carried through as a plain diagnostic, not compared against anything
// or treated as a health signal.
#[tokio::test]
async fn inspector_reports_pane_current_command_as_diagnostic_only() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, _) = inspect_with(
        db,
        &execution_id,
        ScriptedTmux::new()
            .with_session("boss-worker-1", "tok-1")
            .with_field("boss-worker-1", "#{pane_dead}", "0")
            .with_field("boss-worker-1", "#{window_activity}", "9000")
            .with_field("boss-worker-1", "#{pane_current_command}", "node"),
    )
    .await;
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Alive {
            session_name: "boss-worker-1".to_owned(),
            window_activity_epoch_secs: Some(9000),
            pane_current_command: Some("node".to_owned()),
        })
    );
}

/// [`TmuxWorkerTerminalInspector::tmux_for_run`] routing: a run recorded
/// with the literal legacy label must be inspected against the `-L boss`
/// server, never the durable socket — the correctness gap a
/// legacy-adopted worker's liveness probe would otherwise hit.
#[tokio::test]
async fn inspector_routes_legacy_labeled_run_to_the_label_server() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    // Explicitly record the legacy label — mirrors what the boot drain
    // adopts a surviving `-L boss` session with.
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    assert!(
        db.record_tmux_spawn_intent_for_execution(&execution_id, boss_tmux::SERVER_LABEL, "boss-worker-1", "tok-1")
            .unwrap()
    );
    assert!(
        db.record_tmux_session_created_for_execution(&execution_id, "tok-1", 4242)
            .unwrap()
    );

    let legacy_server = std::sync::Arc::new(
        ScriptedTmux::new()
            .with_session("boss-worker-1", "tok-1")
            .with_field("boss-worker-1", "#{pane_dead}", "0")
            .with_field("boss-worker-1", "#{window_activity}", "9000")
            .with_field("boss-worker-1", "#{pane_current_command}", CLASSIFIER_DRIVER_BINARY),
    );
    let socket_server = std::sync::Arc::new(ScriptedTmux::new());
    let socket_tmux = Tmux::with_runner_and_socket(
        "/opt/homebrew/bin/tmux",
        std::sync::Arc::clone(&socket_server) as std::sync::Arc<dyn boss_tmux::CommandRunner>,
        boss_tmux::TEST_SOCKET_PATH,
    )
    .unwrap();
    let legacy_tmux = Tmux::for_legacy_label_server_with_runner(
        "/opt/homebrew/bin/tmux",
        std::sync::Arc::clone(&legacy_server) as std::sync::Arc<dyn boss_tmux::CommandRunner>,
    )
    .unwrap();
    let inspector = TmuxWorkerTerminalInspector::new(std::sync::Arc::new(db), socket_tmux, Some(legacy_tmux));

    let verdict = inspector.inspect(&execution_id).await.unwrap();
    assert_eq!(
        verdict,
        Some(TerminalLiveness::Alive {
            session_name: "boss-worker-1".to_owned(),
            window_activity_epoch_secs: Some(9000),
            pane_current_command: Some(CLASSIFIER_DRIVER_BINARY.to_owned()),
        }),
        "the run must be inspected against the legacy server, not the socket",
    );
    assert!(
        socket_server.calls().is_empty(),
        "a legacy-labeled run must never be probed against the durable socket",
    );
    assert!(
        legacy_server
            .calls()
            .iter()
            .any(|call| call[0] == "-L" && call[1] == boss_tmux::SERVER_LABEL),
        "expected at least one -L boss call, got {:?}",
        legacy_server.calls(),
    );

    let prefix = inspector.operator_prefix_for_run(&execution_id);
    assert_eq!(
        prefix,
        format!("tmux -L {}", boss_tmux::quote_for_shell(boss_tmux::SERVER_LABEL)),
        "the operator-facing prefix for a legacy-labeled run must also address -L boss",
    );
}

fn observation_log_line(captured: &str, execution_id: &str) -> String {
    captured
        .lines()
        .find(|line| line.contains("token-verified pane observation") && line.contains(execution_id))
        .unwrap_or_else(|| panic!("no pane-observation log for {execution_id}; captured:\n{captured}"))
        .to_owned()
}

#[tokio::test]
async fn inspector_persists_dead_pane_and_logs_at_info() {
    let buffer = crate::test_support::log_capture::install();
    let start = buffer.lock().len();

    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, _) = inspect_with(
        db.clone(),
        &execution_id,
        ScriptedTmux::new()
            .with_session("boss-worker-1", "tok-1")
            .with_field("boss-worker-1", "#{pane_dead}", "1")
            .with_field("boss-worker-1", "#{pane_dead_status}", "0"),
    )
    .await;
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Dead {
            session_name: "boss-worker-1".to_owned(),
            evidence: DeadPaneEvidence::PaneExited {
                pane_dead_status: Some("0".to_owned()),
            },
        })
    );

    let stored = db
        .tmux_pane_observation_for_execution(&execution_id)
        .unwrap()
        .expect("normal exit must persist the token-verified pane_dead reading");
    assert_eq!(stored.kind, crate::work::TmuxPaneObservationKind::Dead);
    assert_eq!(stored.pane_dead, Some(true));
    assert_eq!(stored.pane_dead_status.as_deref(), Some("0"));
    assert_eq!(stored.session_name, "boss-worker-1");

    assert!(db.clear_tmux_identity_for_execution(&execution_id, "tok-1").unwrap());
    let after_reap = db
        .tmux_pane_observation_for_execution(&execution_id)
        .unwrap()
        .expect("observation must remain queryable after identity columns are nulled");
    assert_eq!(after_reap, stored);

    let captured = String::from_utf8(buffer.lock()[start..].to_vec()).expect("utf8 log capture");
    let line = observation_log_line(&captured, &execution_id);
    assert!(line.contains("INFO"), "pane observation must be logged at INFO: {line}");
    assert!(
        line.contains("pane_dead=\"true\""),
        "log must include pane_dead: {line}"
    );
    assert!(
        line.contains("pane_dead_status=\"0\""),
        "log must include pane_dead_status: {line}"
    );
    assert!(
        line.contains("session=\"boss-worker-1\""),
        "log must include the session name: {line}"
    );
    assert!(line.contains("run_id="), "log must include the run id: {line}");
}

#[tokio::test]
async fn inspector_records_unreadable_pane_distinctly_from_dead() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, _) = inspect_with(
        db.clone(),
        &execution_id,
        ScriptedTmux::new()
            .with_session("boss-worker-1", "tok-1")
            .with_failing_field("boss-worker-1", "#{pane_dead}"),
    )
    .await;
    assert!(verdict.is_err(), "unreadable pane_dead remains a probe failure");

    let stored = db
        .tmux_pane_observation_for_execution(&execution_id)
        .unwrap()
        .expect("unreadable pane must be recorded, not left as never-observed");
    assert_eq!(stored.kind, crate::work::TmuxPaneObservationKind::Unreadable);
    assert_eq!(stored.pane_dead, None);
    assert_eq!(stored.pane_dead_status, None);
    assert_ne!(
        stored.kind,
        crate::work::TmuxPaneObservationKind::Dead,
        "we could not tell must not look like we observed a clean exit",
    );
}

#[tokio::test]
async fn inspector_records_absent_session_distinctly_from_dead() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let execution_id = create_old_execution(&db, &work_item_id);
    stamp_tmux_run(&db, &execution_id, "boss-worker-1", "tok-1");

    let (verdict, _) = inspect_with(db.clone(), &execution_id, ScriptedTmux::new()).await;
    assert_eq!(
        verdict.unwrap(),
        Some(TerminalLiveness::Dead {
            session_name: "boss-worker-1".to_owned(),
            evidence: DeadPaneEvidence::SessionAbsent,
        })
    );

    let stored = db
        .tmux_pane_observation_for_execution(&execution_id)
        .unwrap()
        .expect("absent pane must be recorded, not left as never-observed");
    assert_eq!(stored.kind, crate::work::TmuxPaneObservationKind::SessionMissing);
    assert_eq!(stored.pane_dead, None);
    assert_ne!(
        stored.kind,
        crate::work::TmuxPaneObservationKind::Dead,
        "an absent pane must not look like we observed a clean exit",
    );
}
