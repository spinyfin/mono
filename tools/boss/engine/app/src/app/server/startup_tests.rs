//! Unit tests for server startup helpers, split out of `server.rs` so
//! that file stays under the 3000-line size check.

mod resolve_engine_paths_tests {
    use std::path::PathBuf;

    use super::super::resolve_engine_paths;
    use crate::app::isolation::{EnginePaths, IsolationOverrides, IsolationPaths};
    use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};

    const FIXTURE_SOCKET: &str = "/tmp/boss-test-resolve-abc.sock";

    fn production() -> EnginePaths {
        EnginePaths::under_state_root(
            std::path::Path::new("/Users/tester/Library/Application Support/Boss"),
            &std::path::Path::new("/Users/tester")
                .join("Library")
                .join("Application Support")
                .join("Boss")
                .join(boss_log_files::ENGINE_PID_FILENAME),
        )
    }

    fn production_socket() -> PathBuf {
        production()
            .db
            .unwrap()
            .parent()
            .unwrap()
            .join(boss_log_files::FRONTEND_SOCKET_FILENAME)
    }

    fn cfg_with_events_socket(events_socket: PathBuf) -> RuntimeConfig {
        let work = WorkConfig::builder()
            .cwd(PathBuf::from("/tmp"))
            .db_path(PathBuf::from("/tmp/boss-test-resolve-abc.db"))
            .events_socket_path(events_socket)
            .tmux_socket_path(PathBuf::from("/tmp/boss-test-resolve-abc.tmux.sock"))
            .build();
        RuntimeConfig::from_parts(work, None)
    }

    /// A fixture with no overrides in play resolves the same four paths
    /// `IsolationPaths::derive_from` derived, and passes the gate.
    #[test]
    fn fixture_with_no_overrides_resolves_the_derived_paths() {
        let isolation = IsolationPaths::derive_from(FIXTURE_SOCKET, &IsolationOverrides::default(), &production());
        let cfg = cfg_with_events_socket(isolation.derived.events_socket.clone().unwrap());

        let resolved =
            resolve_engine_paths(&isolation, &cfg, None, None, None).expect("a fully isolated fixture must resolve");

        assert_eq!(resolved.db, Some(PathBuf::from("/tmp/boss-test-resolve-abc.db")));
        assert_eq!(resolved.events_socket, isolation.derived.events_socket);
        assert_eq!(resolved.pid, isolation.derived.pid);
        assert_eq!(resolved.control_token, isolation.derived.control_token);
        assert_eq!(resolved.tmux_socket, isolation.derived.tmux_socket);
        assert_eq!(
            resolved.diagnostics_dir,
            Some(PathBuf::from("/tmp/boss-test-resolve-abc.diagnostics")),
            "a fixture's diagnostics land beside its other files, not under production's state root"
        );
    }

    /// The diagnostics-directory resolution table the engine installs the
    /// population-timing logger from.
    #[test]
    fn diagnostics_dir_resolution_cases() {
        let prod = production();
        let prod_diag = prod.diagnostics_dir.clone().unwrap();
        let private = PathBuf::from("/tmp/my-private-diagnostics");
        let scoped = PathBuf::from("/tmp/boss-test-resolve-abc.diagnostics");
        let resolve = |socket: &str, env: Option<&PathBuf>| {
            let isolation = IsolationPaths::derive_from(
                socket,
                &IsolationOverrides {
                    diagnostics_dir: env.cloned(),
                    ..IsolationOverrides::default()
                },
                &prod,
            );
            let events = isolation
                .derived
                .events_socket
                .clone()
                .unwrap_or_else(|| prod.events_socket.clone().unwrap());
            let cfg = cfg_with_events_socket(events);
            resolve_engine_paths(&isolation, &cfg, None, None, env.cloned()).map(|resolved| resolved.diagnostics_dir)
        };

        // Fixture, nothing set -> fixture-scoped.
        assert_eq!(resolve(FIXTURE_SOCKET, None).unwrap(), Some(scoped.clone()));
        // Fixture, override equal to production (inherited env) -> still scoped.
        assert_eq!(resolve(FIXTURE_SOCKET, Some(&prod_diag)).unwrap(), Some(scoped));
        // Fixture, private override -> the override wins.
        assert_eq!(resolve(FIXTURE_SOCKET, Some(&private)).unwrap(), Some(private.clone()));
        // Production, nothing set -> production's directory, unchanged.
        let socket = production_socket();
        let socket = socket.to_str().unwrap();
        assert_eq!(resolve(socket, None).unwrap(), Some(prod_diag.clone()));
        // Production, explicit override -> the override, unchanged.
        assert_eq!(resolve(socket, Some(&private)).unwrap(), Some(private));
    }

    /// If the diagnostics directory resolves onto production's — here by the
    /// env fallback disagreeing with what derivation saw — the wiring must
    /// refuse the start rather than let the logger be installed there.
    #[test]
    fn diagnostics_dir_resolving_onto_production_is_refused_by_the_real_wiring() {
        let prod = production();
        let isolation = IsolationPaths::derive_from(
            FIXTURE_SOCKET,
            &IsolationOverrides {
                diagnostics_dir: Some(PathBuf::from("/tmp/my-private-diagnostics")),
                ..IsolationOverrides::default()
            },
            &prod,
        );
        let cfg = cfg_with_events_socket(isolation.derived.events_socket.clone().unwrap());

        // Derivation honoured a private override (so it derived nothing), but
        // the value the start resolves from is production's.
        let err = resolve_engine_paths(&isolation, &cfg, None, None, prod.diagnostics_dir.clone())
            .expect_err("a diagnostics directory on production must be refused");
        let msg = format!("{err}");
        assert!(msg.contains("diagnostics directory"), "must name the field; got: {msg}");
        assert!(
            msg.contains("BOSS_ENGINE_DIAGNOSTICS_DIR"),
            "must name the env var; got: {msg}"
        );
        assert!(msg.contains("refused to start"), "error must be a refusal; got: {msg}");
    }

    /// If the config's events socket resolves onto production — e.g. the
    /// stamp `run` applies to `WorkConfig` was skipped or bypassed — the
    /// wiring this function performs must refuse the start. Covers the call
    /// site, not just the pure `derive_from`/`ensure_isolated` functions in
    /// isolation.rs: deleting the gate call must fail here.
    #[test]
    fn config_resolving_onto_production_is_refused_by_the_real_wiring() {
        let prod = production();
        let isolation = IsolationPaths::derive_from(FIXTURE_SOCKET, &IsolationOverrides::default(), &prod);
        let cfg = cfg_with_events_socket(prod.events_socket.clone().unwrap());

        let err = resolve_engine_paths(&isolation, &cfg, None, None, None)
            .expect_err("a config resolving onto production must be refused");
        let msg = format!("{err}");
        assert!(
            msg.contains("events socket"),
            "error must name the colliding field; got: {msg}"
        );
        assert!(msg.contains("refused to start"), "error must be a refusal; got: {msg}");
    }

    /// The events socket in the resolved paths comes verbatim from `cfg`,
    /// never re-derived — pins the "nothing but config load re-reads the env
    /// var" invariant at this call site.
    #[test]
    fn events_socket_comes_from_config_not_the_environment() {
        let isolation = IsolationPaths::derive_from(FIXTURE_SOCKET, &IsolationOverrides::default(), &production());
        let bound = PathBuf::from("/tmp/boss-test-resolve-abc.events.sock");
        let cfg = cfg_with_events_socket(bound.clone());

        let resolved = resolve_engine_paths(&isolation, &cfg, None, None, None).unwrap();
        assert_eq!(resolved.events_socket, Some(bound));
    }

    /// A production start (default socket) with no events socket bound onto
    /// the config is an error, not a silent fall back to re-deriving one.
    #[test]
    fn missing_events_socket_in_config_is_an_error() {
        let socket = production_socket();
        let isolation =
            IsolationPaths::derive_from(socket.to_str().unwrap(), &IsolationOverrides::default(), &production());
        let work = WorkConfig::builder()
            .cwd(PathBuf::from("/tmp"))
            .db_path(PathBuf::from("/tmp/state.db"))
            .build();
        let cfg = RuntimeConfig::from_parts(work, None);

        let err =
            resolve_engine_paths(&isolation, &cfg, None, None, None).expect_err("no bound events socket must error");
        assert!(format!("{err}").contains("HOME must be set"));
    }
}

mod stamped_frontend_socket_path_tests {
    use std::path::PathBuf;

    use super::super::stamped_frontend_socket_path;

    #[test]
    fn unstamped_config_yields_the_bound_path() {
        let bound = PathBuf::from("/tmp/bound.sock");
        assert_eq!(stamped_frontend_socket_path(None, &bound), bound);
    }

    #[test]
    fn load_from_seed_yields_the_bound_path() {
        let existing = PathBuf::from("/Users/tester/Library/Application Support/Boss/engine.sock");
        let bound = PathBuf::from("/tmp/bound.sock");
        assert_eq!(
            stamped_frontend_socket_path(Some(&existing), &bound),
            bound,
            "the socket actually bound must win over the production default WorkConfig::load_from seeds"
        );
    }

    #[test]
    fn already_stamped_with_the_bound_path_is_idempotent() {
        let bound = PathBuf::from("/tmp/bound.sock");
        assert_eq!(stamped_frontend_socket_path(Some(&bound), &bound), bound);
    }
}

mod stamped_events_socket_path_tests {
    use std::path::PathBuf;

    use super::super::stamped_events_socket_path;

    #[test]
    fn none_config_and_some_bind_fills_in() {
        let bound = PathBuf::from("/tmp/bound.events.sock");
        assert_eq!(stamped_events_socket_path(None, Some(&bound)), Some(bound));
    }

    #[test]
    fn some_config_and_some_different_bind_yields_the_bound_path() {
        let existing = PathBuf::from("/tmp/stale.events.sock");
        let bound = PathBuf::from("/tmp/bound.events.sock");
        assert_eq!(
            stamped_events_socket_path(Some(&existing), Some(&bound)),
            Some(bound),
            "the socket actually bound must win over a stale config value"
        );
    }

    #[test]
    fn some_config_and_none_bind_leaves_config_unchanged() {
        let existing = PathBuf::from("/tmp/existing.events.sock");
        assert_eq!(
            stamped_events_socket_path(Some(&existing), None),
            Some(existing),
            "no binding happened this call, so the config's own value must not be erased"
        );
    }

    #[test]
    fn none_config_and_none_bind_stays_none() {
        assert_eq!(stamped_events_socket_path(None, None), None);
    }
}

mod tmux_operator_prefix_tests {
    use std::sync::Arc;

    use super::super::{ServerState, ServerStateOverrides};
    use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};
    use boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource;

    #[test]
    fn server_state_operator_prefix_quotes_socket_paths_with_spaces() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("Application Support/tmux.sock");
        let cfg = Arc::new(RuntimeConfig::from_parts(
            WorkConfig::builder()
                .cwd(temp.path().to_path_buf())
                .db_path(temp.path().join("state.db"))
                .tmux_socket_path(socket)
                .build(),
            None,
        ));
        let state = ServerState::new_arc_with_app_pid_and_merge_probe(cfg, None, None, ServerStateOverrides::default())
            .unwrap();

        assert_eq!(
            state.tmux_operator_prefix(),
            format!("tmux -S '{}'", state.tmux.socket_path.display())
        );
    }
}

mod hub_startup_tests {
    use super::super::{ServeOverrides, serve_with_overrides};
    use boss_engine_runtime::{
        config::{RuntimeConfig, WorkConfig},
        hub::HubConfig,
    };
    use std::{path::PathBuf, sync::Arc, time::Duration};

    #[tokio::test]
    async fn serve_binds_private_hub_and_rejects_inherited_identity() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        for (private_listen, private_identity) in [(true, true), (true, false), (false, true)] {
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("engine.sock");
            let isolation = crate::app::isolation::IsolationPaths::derive(&socket.to_string_lossy());
            let credentials = isolation.scoped_path("hub-credentials").unwrap();
            std::fs::create_dir_all(&credentials).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o700)).unwrap();
            let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let cert = credentials.join("server.pem");
            let key = credentials.join("key.pem");
            std::fs::write(&cert, identity.cert.pem()).unwrap();
            std::fs::write(&key, identity.signing_key.serialize_pem()).unwrap();
            let hub = HubConfig::builder()
                .listen(if private_listen {
                    "127.0.0.1:0"
                } else {
                    "127.0.0.1:8443"
                })
                .credentials_dir(PathBuf::from("/custom/production-identity"))
                .tls_cert(if private_identity {
                    cert
                } else {
                    PathBuf::from("/custom/server.pem")
                })
                .tls_key(if private_identity {
                    key
                } else {
                    PathBuf::from("/custom/key.pem")
                })
                .build();
            let work = WorkConfig::builder()
                .cwd(root.path().to_path_buf())
                .db_path(root.path().join("state.db"))
                .hub(hub)
                .build();
            let cfg = Arc::new(RuntimeConfig::from_parts(work, None));
            let (tx, rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(serve_with_overrides(
                cfg,
                socket,
                None,
                None,
                None,
                None,
                crate::app::ServeDependencies {
                    overrides: ServeOverrides {
                        hub_listener_ready: Some(tx),
                        ..Default::default()
                    },
                    credentials: crate::app::tests::test_credentials(),
                },
            ));
            let state = match tokio::time::timeout(Duration::from_secs(60), rx)
                .await
                .expect("startup timed out")
            {
                Ok(state) => state,
                Err(_) => panic!("startup exited before hub binding: {:?}", task.await),
            };
            assert_eq!(state, private_listen && private_identity);
            task.abort();
            let _ = task.await;
        }
    }
}

mod unverified_local_worker_adoption_tests {
    use boss_work_db::WorkDbTestCreators;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};
    use boss_engine_runtime::spawn_flow::TMUX_SESSION_SCHEMA;
    use boss_engine_runtime::worker_registry::WorkerRegistry;
    use boss_protocol::{CreateChoreInput, CreateProductInput, ExecutionStatus, RequestExecutionInput};
    use boss_tmux::{CommandOutput, CommandRunner, Tmux};
    use boss_work_db::INTERRUPTED_SPAWN_REASON;

    use super::super::{ServeOverrides, serve_with_overrides};

    struct AdoptionTestTmuxRunner {
        session_name: String,
        spawn_token: String,
        pane_pid: i32,
    }

    #[async_trait::async_trait]
    impl CommandRunner for AdoptionTestTmuxRunner {
        async fn run(&self, _program: &Path, args: &[OsString], _cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
            let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let ok = |stdout: String| CommandOutput {
                success: true,
                code: Some(0),
                stdout,
                stderr: String::new(),
            };
            let fail = |stderr: &str| CommandOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: stderr.to_owned(),
            };
            match args.get(2).map(String::as_str) {
                Some("list-sessions") => Ok(ok(format!("{}\t\n", self.session_name))),
                Some("show-environment") => {
                    let var = args.get(5).map(String::as_str).unwrap_or("");
                    match var {
                        "BOSS_SPAWN_TOKEN" => Ok(ok(format!("BOSS_SPAWN_TOKEN={}\n", self.spawn_token))),
                        "BOSS_SESSION_SCHEMA" => Ok(ok(format!("BOSS_SESSION_SCHEMA={TMUX_SESSION_SCHEMA}\n"))),
                        _ => Ok(fail("unknown variable")),
                    }
                }
                Some("display-message") => {
                    let field = args.get(6).map(String::as_str).unwrap_or("");
                    let value = match field {
                        "#{pane_pid}" => self.pane_pid.to_string(),
                        "#{pane_dead}" => "0".to_owned(),
                        "#{pane_dead_status}" => String::new(),
                        _ => String::new(),
                    };
                    Ok(ok(format!("{value}\n")))
                }
                Some("capture-pane") => Ok(ok(String::new())),
                Some("show-options") => Ok(fail("unknown option")),
                Some("set-option" | "set-environment") => Ok(ok(String::new())),
                _ => Ok(fail("unsupported tmux command in test")),
            }
        }

        async fn run_with_stdin(
            &self,
            program: &Path,
            args: &[OsString],
            cwd: Option<&Path>,
            _stdin: &[u8],
        ) -> std::io::Result<CommandOutput> {
            self.run(program, args, cwd).await
        }
    }

    /// Regression test for startup ordering between boot-time tmux adoption
    /// and unverified-local-worker reaping:
    ///
    /// A worker caught mid-spawn (spawn token recorded, session/server_label
    /// NULL, shell_pid NULL) whose live tmux session is present must have its
    /// identity repaired and be adopted into `WorkerRegistry` — never orphaned
    /// by the interrupted-spawn reaper — while a sibling with no tmux session
    /// and no pid is still orphaned as an interrupted spawn.
    #[tokio::test]
    async fn serve_adopts_token_matched_incomplete_identity_worker_and_does_not_orphan_it() {
        let temp = tempfile::tempdir().unwrap();
        let socket_path = temp.path().join("engine.sock");
        let tmux_socket_path = temp.path().join("tmux.sock");
        let db_path = temp.path().join("state.db");
        let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Mid-spawn adoption")
                    .repo_remote_url("https://example.invalid/mid-spawn.git")
                    .build(),
            )
            .unwrap();

        let adopted_chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("mid-spawn-live")
                    .build(),
            )
            .unwrap();
        let adopted_exec = db
            .request_execution(RequestExecutionInput::builder().work_item_id(adopted_chore.id).build())
            .unwrap();
        db.start_execution_run(
            &adopted_exec.id,
            "worker-1",
            "mid-spawn-repo",
            "lease-adopted",
            "ws-adopted",
            temp.path().to_str().unwrap(),
        )
        .unwrap();
        // Simulate restart-mid-spawn: spawn token written, but session name,
        // server label, and shell_pid are still NULL.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs SET tmux_spawn_token = 'tok-mid-spawn' WHERE execution_id = ?1",
                [&adopted_exec.id],
            )
            .unwrap();

        let interrupted_chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("mid-spawn-dead")
                    .build(),
            )
            .unwrap();
        let interrupted_exec = db
            .request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(interrupted_chore.id)
                    .build(),
            )
            .unwrap();
        db.start_execution_run(
            &interrupted_exec.id,
            "worker-2",
            "mid-spawn-repo",
            "lease-interrupted",
            "ws-interrupted",
            temp.path().to_str().unwrap(),
        )
        .unwrap();

        let live_pid = std::process::id() as i32;
        let fake_tmux = Tmux::with_runner_and_socket(
            PathBuf::from("/nonexistent/tmux"),
            Arc::new(AdoptionTestTmuxRunner {
                session_name: "boss-worker-1".to_owned(),
                spawn_token: "tok-mid-spawn".to_owned(),
                pane_pid: live_pid,
            }),
            tmux_socket_path.clone(),
        )
        .unwrap();
        let registry = WorkerRegistry::new();

        let work = WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(db_path)
            .tmux_socket_path(tmux_socket_path)
            .build();
        let cfg = Arc::new(RuntimeConfig::from_parts(work, None));
        let bound_socket = socket_path.clone();
        let reg_for_server = registry.clone();
        let join = tokio::spawn(async move {
            serve_with_overrides(
                cfg,
                bound_socket,
                None,
                None,
                None,
                None,
                crate::app::ServeDependencies {
                    overrides: ServeOverrides {
                        worker_registry: Some(reg_for_server),
                        tmux: Some(fake_tmux),
                        ..Default::default()
                    },
                    credentials: crate::app::tests::test_credentials(),
                },
            )
            .await
        });

        let deadline = Instant::now() + Duration::from_secs(30);
        let recovered = loop {
            if let Ok(row) = db.get_execution(&interrupted_exec.id)
                && row.status == ExecutionStatus::Orphaned
            {
                break Ok(());
            }
            if Instant::now() >= deadline {
                break Err("startup did not finish orphan_reap for the interrupted local spawn");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        join.abort();
        let _ = join.await;
        recovered.unwrap();

        let interrupted_row = db.get_execution(&interrupted_exec.id).unwrap();
        assert_eq!(interrupted_row.status, ExecutionStatus::Orphaned);
        assert_eq!(interrupted_row.last_error.as_deref(), Some(INTERRUPTED_SPAWN_REASON));

        let adopted_row = db.get_execution(&adopted_exec.id).unwrap();
        assert_eq!(
            adopted_row.status,
            ExecutionStatus::Running,
            "an execution adopted by tmux boot-time recovery must not be orphaned as an interrupted spawn"
        );
        let repaired = db
            .tmux_run_handle_for_spawn_token("tok-mid-spawn")
            .unwrap()
            .expect("boot-time adoption must repair the incomplete durable tmux identity");
        assert_eq!(repaired.execution_id, adopted_exec.id);
        assert_eq!(repaired.tmux_session_name, "boss-worker-1");
        assert!(
            registry.slot_for_run(&adopted_exec.id).is_some(),
            "adopted worker must be registered in WorkerRegistry with an active slot"
        );
        assert_eq!(
            registry.lookup_with_ancestor_walk(live_pid).as_deref(),
            Some(adopted_exec.id.as_str()),
            "adopted worker's live pid must resolve to its execution in WorkerRegistry"
        );
    }
}

mod callback_registration_tests {
    use super::super::{ServeDependencies, ServeOverrides, serve_with_overrides};
    use boss_engine_callback_registry::{CallbackKind, CallbackRegistry, FixtureDriver, StatementCoverage};
    use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};
    use std::sync::Arc;
    use std::time::Duration;

    fn serve_boundary_sql_exemptions() -> Vec<(&'static str, &'static str)> {
        vec![
            ("syspolicyd_monitor", "OS-only syspolicyd CPU probe"),
            ("engine_app_queue_logger", "metrics-only outbound queue sample"),
            ("rpc_get_engine_version", "compile-time identity, no database"),
            ("rpc_metrics_list_live", "in-process metrics snapshot, no database"),
            ("rpc_list_worker_live_states", "in-memory live-worker registry snapshot"),
            ("rpc_list_hosted_pane_statuses", "in-memory hosted pane snapshot"),
            ("rpc_list_tmux_worker_statuses", "tmux/process snapshot, no database"),
            (
                "rpc_worker_pool_summary",
                "in-memory pool claims; SQL only when a slot is claimed",
            ),
            (
                "rpc_workspace_pool_summary",
                "cube list first; SQL only after cube returns rows",
            ),
            (
                "dead_pid_sweep",
                "live-worker snapshot is empty; SQL only per live slot",
            ),
            ("ladder_lease_heartbeat", "in-memory rung-1 lease registry; no database"),
            (
                "husk_pane_sweep",
                "tmux candidate list is empty; SQL only for untracked panes",
            ),
            (
                "stale_worker_sweep",
                "live-worker snapshot is empty; SQL only for idle slots",
            ),
            (
                "envelope_watch",
                "live-worker snapshot is empty; SQL only per live slot",
            ),
            (
                "run_budget_watch",
                "live-worker snapshot is empty; SQL only for live run costs",
            ),
            (
                "transient_recovery",
                "live-worker snapshot is empty; SQL only for wedged executions",
            ),
            (
                "transient_recovery_event",
                "fixture names a missing execution; production body does not query",
            ),
            (
                "dispatch_stall_escalation",
                "dispatch timeline index has no stalls; SQL only per stalled execution",
            ),
        ]
    }

    #[tokio::test]
    async fn production_callbacks_register_and_run_at_the_serve_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("engine.sock");
        let work = WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .tmux_socket_path(temp.path().join("tmux.sock"))
            .build();
        let cfg = Arc::new(RuntimeConfig::from_parts(work, None));
        let registry = CallbackRegistry::for_fixtures();
        let server_registry = registry.clone();
        let join = tokio::spawn(async move {
            serve_with_overrides(
                cfg,
                socket,
                None,
                None,
                None,
                None,
                ServeDependencies {
                    overrides: ServeOverrides {
                        callback_registry: Some(server_registry),
                        local_capabilities: Some(Vec::new()),
                        skip_cli_admission_probes: true,
                        ..Default::default()
                    },
                    credentials: crate::app::tests::test_credentials(),
                },
            )
            .await
        });

        let coverage = Arc::new(StatementCoverage::new());
        let driver = FixtureDriver::new(registry.clone(), coverage.clone());
        let completions = tokio::time::timeout(Duration::from_secs(120), driver.invoke_all_once_ready())
            .await
            .expect("catalog completion must not require polling selected names");
        assert_eq!(completions.len(), registry.len());
        assert!(
            registry.len() > 20,
            "serve-boundary catalog must include production registrations, got {}",
            registry.len()
        );

        let repair = registry
            .find_by_name("pr_binding_repair_sweep")
            .into_iter()
            .next()
            .expect("pr-binding repair registration");
        assert_eq!(repair.metadata().kind, CallbackKind::Sweep);
        assert_eq!(
            repair.metadata().schedule.interval(),
            Some(boss_engine_runtime::pr_binding_repair_sweep::DEFAULT_INTERVAL),
        );

        let event_registration = registry
            .find_by_name("orphan_sweep_event")
            .into_iter()
            .next()
            .expect("orphan event subscriber registration");
        assert_eq!(event_registration.metadata().kind, CallbackKind::EventSubscriber);

        for name in [
            "abandoned_branch_pr_sweep",
            "automation_scheduler",
            "cli_admission_probe",
            "cube_lease_heartbeat",
            "database_backup",
            "dispatch_stall_escalation",
            "engine_app_queue_logger",
            "external_tracker_reconcile",
            "fleet_episode_sweep",
            "host_reconcile",
            "host_reconcile_event",
            "legacy_store_cleanup",
            "rpc_get_engine_version",
            "stalled_spawn_and_activity",
            "stranded_answering_event",
            "stranded_answering_sweep",
            "syspolicyd_monitor",
            "transient_recovery",
            "transient_recovery_event",
            "worker_event_fanout",
        ] {
            assert!(
                !registry.find_by_name(name).is_empty(),
                "{name} must be registered at the serve boundary"
            );
        }

        for name in [
            "abandoned_branch_pr_sweep",
            "database_backup",
            "host_reconcile",
            "orphan_sweep_event",
            "pr_binding_repair_sweep",
        ] {
            let registration = registry
                .find_by_name(name)
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("{name} must be registered"));
            assert!(
                coverage.statement_count(registration.id()) > 0,
                "{name} must execute its production work-db query"
            );
        }

        coverage
            .ensure_all_contributed_with_exemptions(&registry, &serve_boundary_sql_exemptions())
            .expect("every production registration must run; successful bodies must contribute SQL");

        join.abort();
        let _ = join.await;
    }
}
