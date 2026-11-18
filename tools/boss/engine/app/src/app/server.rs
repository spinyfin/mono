//! Server startup, event-accept loops, and process-management helpers.
//!
//! Split out of `app.rs`; all startup / shutdown infrastructure lives here.
//! Pure structural move — no behavioural change.

use super::*;

pub async fn run(cli: Cli) -> Result<()> {
    let socket_path = cli
        .socket_path
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(default_socket_path)
        .context("HOME must be set to derive the default frontend socket path")?;
    let isolation = IsolationPaths::derive(&socket_path.to_string_lossy());

    // Build WorkConfig, overriding the paths the isolation guard derived.
    // This must happen before RuntimeConfig so both the DB the engine opens
    // and the events socket it binds (and hands to every worker) are already
    // the isolated ones — not the production state.db / events.sock that
    // WorkConfig::load_from_env() resolves from $HOME and $BOSS_EVENTS_SOCKET.
    let mut work = boss_engine_runtime::config::WorkConfig::load_from_env()?;
    if let Some(ref iso_db) = isolation.derived.db {
        work.db_path = iso_db.clone();
    }
    if let Some(ref iso_events) = isolation.derived.events_socket {
        work.events_socket_path = Some(iso_events.clone());
    }
    if let Some(ref iso_tmux) = isolation.derived.tmux_socket {
        work.tmux_socket_path = Some(iso_tmux.clone());
    } else {
        work.tmux_socket_path = Some(boss_engine_runtime::config::tmux_socket_path_beside_db(&work.db_path)?);
    }
    // The socket this process is about to bind, not `$BOSS_SOCKET_PATH` /
    // `$HOME`. Workers inherit this as `BOSS_SOCKET_PATH` so a driver that
    // scopes `$HOME` (Grok) still reaches this engine.
    work.frontend_socket_path = Some(socket_path.clone());
    let cfg = Arc::new(boss_engine_runtime::config::RuntimeConfig::from_parts(work, None));

    run_server(cli, cfg, isolation).await
}

async fn run_server(cli: Cli, cfg: Arc<RuntimeConfig>, isolation: IsolationPaths) -> Result<()> {
    let socket_path = cli
        .socket_path
        .map(std::path::PathBuf::from)
        .or_else(default_socket_path)
        .context("HOME must be set to derive the default frontend socket path")?;

    let pid_env_override = std::env::var_os(boss_engine_runtime::config::PID_PATH_ENV).map(std::path::PathBuf::from);
    let token_env_override = boss_engine_runtime::engine_control::default_token_path();
    let resolved = resolve_engine_paths(
        &isolation,
        &cfg,
        pid_env_override,
        token_env_override,
        boss_metrics::population_timing::diagnostics_dir_override(),
    )?;
    let pid_file_path = resolved
        .pid
        .clone()
        .or_else(default_pid_path)
        .context("HOME must be set to derive the default pid-file path")?;
    let events_socket_path = resolved
        .events_socket
        .clone()
        .expect("resolve_engine_paths always sets events_socket or returns Err");
    let control_token_path = resolved.control_token.clone();
    let tmux_socket_path = resolved
        .tmux_socket
        .clone()
        .unwrap_or_else(|| cfg.work.resolved_tmux_socket_path());

    // Log the paths the engine will actually use, after every fallback has
    // been applied. `ensure_isolated` has already run (inside
    // `resolve_engine_paths`), so a fixture's paths are known distinct from
    // production's.
    if isolation.is_test_fixture {
        tracing::info!(
            cwd = %cfg.work.cwd.display(),
            db_path = %cfg.work.db_path.display(),
            events_socket = %events_socket_path.display(),
            pid_path = %pid_file_path.display(),
            control_token_path = ?control_token_path.as_ref().map(|p| p.display().to_string()),
            diagnostics_dir = ?resolved.diagnostics_dir.as_ref().map(|p| p.display().to_string()),
            "test-fixture mode: resolved paths verified distinct from production state",
        );
    } else {
        tracing::info!(
            cwd = %cfg.work.cwd.display(),
            db_path = %cfg.work.db_path.display(),
            events_socket = %events_socket_path.display(),
            pid_path = %pid_file_path.display(),
            "starting boss-engine runtime",
        );
    }

    // Orphan watcher: when the engine is a test fixture (non-default socket),
    // watch the parent process pid.  If the parent exits (e.g. a `bazel test`
    // runner that failed mid-run), this engine should exit too rather than
    // becoming an orphan that keeps production state bound.
    let watched_parent_pid = if isolation.is_test_fixture {
        let ppid = unsafe { libc::getppid() };
        tracing::debug!(parent_pid = ppid, "orphan watcher armed");
        Some(ppid)
    } else {
        None
    };

    // Last checkpoint before `serve` opens the db, writes the control
    // token, and binds the sockets: an agent-owned engine may not take
    // over the user's production state. Every path is resolved by now,
    // so the gate judges what this process would actually touch rather
    // than how it was invoked.
    super::agent_launch_guard::evaluate(
        super::agent_launch_guard::ResolvedPaths {
            socket_path: &socket_path,
            events_socket: &events_socket_path,
            db_path: &cfg.work.db_path,
            pid_path: &pid_file_path,
            token_path: control_token_path.as_deref(),
            tmux_socket: &tmux_socket_path,
        },
        boss_log_files::default_state_root().as_deref(),
        super::agent_launch_guard::classify_ownership(|key| std::env::var(key).ok(), std::env::current_exe().ok()),
    )?;

    // The gate has passed, so this directory is known not to be production's
    // when this is a fixture. Install it once; writers read it from here.
    boss_metrics::population_timing::install_global(resolved.diagnostics_dir.clone());

    serve(
        cfg,
        socket_path,
        Some(pid_file_path),
        Some(events_socket_path),
        control_token_path,
        watched_parent_pid,
    )
    .await
}

pub use boss_engine_runtime::engine_control::process_is_alive;

// Lets `Arc<ServerState>` be coerced to `Arc<dyn WorkerReaper>` for the
// terminal-work reconciler (wired in `run` below). Reaping a stranded worker
// is exactly the completion path's pane teardown. What the reconciler relies
// on is that `release_worker_pane` never reaps a worker belonging to a
// *different* execution: it resolves the slot from the run id via an atomic
// `take_slot_for_run`, and once that mapping is gone its durable-pid fallback
// is likewise keyed to this run's own `work_runs.shell_pid` and bounded to
// `REDISPATCH_PID_TRUST_SECS`. Note that fallback makes a repeat call not a
// strict no-op — a worker still alive under a terminal run is reaped from
// durable state even with no slot mapped, which for this reconciler is the
// desired outcome rather than an exception to it. (Defined here rather than in
// `app.rs` so the new impl doesn't re-touch app.rs's grandfathered
// `ServerState` giant struct.)
#[async_trait::async_trait]
impl boss_engine_runtime::terminal_work_sweep::WorkerReaper for ServerState {
    async fn reap_terminal_worker(&self, run_id: &str) {
        self.release_worker_pane(run_id).await;
    }
}

// Lets `Arc<ServerState>` be coerced to `Arc<dyn HuskPaneSweepSource>` for the
// tmux-session reconciler (wired in `run` below). The tmux server is the
// inventory authority: the shared adoption pass re-adopts non-terminal
// sessions, hands terminal contradictions to `worker_readoption`, and
// returns only DB-unknown sessions for two-pass reaping.
#[async_trait::async_trait]
impl boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource for ServerState {
    async fn list_husk_candidates(&self) -> Option<Vec<boss_engine_runtime::tmux_adoption::UntrackedTmuxSession>> {
        #[cfg(test)]
        let resolved = self
            .tmux_override
            .lock()
            .unwrap()
            .clone()
            .map(Ok)
            .unwrap_or_else(|| self.resolve_tmux());
        #[cfg(not(test))]
        let resolved = self.resolve_tmux();
        let tmux = match resolved {
            Ok(tmux) => tmux,
            Err(err) => {
                tracing::debug!(?err, "husk-pane sweep: tmux resolution failed; skipping this pass");
                return None;
            }
        };
        let previously_live = self
            .live_worker_states
            .snapshot()
            .into_iter()
            .filter(|state| !state.activity.is_terminal())
            .map(|state| state.run_id)
            .collect();
        let outcome = boss_engine_runtime::tmux_adoption::run_adoption_pass(
            self.work_db.as_ref(),
            &tmux,
            self.execution_coordinator.as_ref(),
            self,
            self,
            self.dispatch_events.as_ref(),
        )
        .await;
        self.reattach_after_adoption(&previously_live).await;
        Some(outcome.untracked_sessions)
    }

    fn tmux_operator_prefix(&self) -> String {
        // Same addressing + quoting `Tmux::operator_prefix` uses for a
        // socket handle. Built from this engine's socket path rather than
        // a dummy `Tmux` (resolving a binary is unnecessary for a prefix).
        boss_tmux::operator_prefix_for_socket(&self.tmux_socket_path)
    }

    async fn retire_husk(&self, session: &boss_engine_runtime::tmux_adoption::UntrackedTmuxSession) {
        match self.resolve_tmux() {
            Ok(tmux) => {
                match tmux
                    .kill_session_verified(&session.session_name, &session.spawn_token)
                    .await
                {
                    Ok(boss_tmux::KillSessionOutcome::Killed | boss_tmux::KillSessionOutcome::Absent) => {}
                    Err(boss_tmux::KillSessionError::TokenMismatch {
                        session: name,
                        expected,
                        actual,
                    }) => tracing::warn!(
                        session = %name,
                        expected_token = %expected,
                        current_token = %actual,
                        "husk-pane sweep: session identity changed before reap; refusing kill-session",
                    ),
                    Err(err) => tracing::warn!(
                        ?err,
                        session = %session.session_name,
                        "husk-pane sweep: kill-session failed",
                    ),
                }
            }
            Err(err) => {
                tracing::warn!(?err, session = %session.session_name, "husk-pane sweep: tmux resolution failed while reaping");
            }
        }
    }
}

/// Spawn the GitHub OAuth auth-state forwarder.
///
/// At boot it restores any keychain-persisted token (so the status surface
/// reflects a prior connection across engine restarts), then hands the
/// controller's state channel to [`run_auth_forwarder`], which:
/// - pushes the display-safe [`GitHubAuthStateDto`] on the `github.auth` topic
///   whenever it differs from the last one pushed, so subscribed frontends
///   re-render, and
/// - runs the org/SSO probe ([`probe_and_record_org_state`]) once per
///   authorization that lands as `Authorized { org_state: Unknown }`.
///
/// A probe that resolves to `Unknown` (no GitHub-tracked product, transient
/// failure) is not retried by this loop: re-probing is the job of the
/// on-demand recheck (`GitHubAuthStatus`, and a product's tracker config
/// changing), both via [`github_auth::spawn_org_recheck`]. A newly connected
/// session reads the current state with its connect-time `GitHubAuthStatus`.
fn spawn_github_auth_forwarder(server_state: Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    boss_task_scope::spawn(async move {
        let controller = server_state.github_auth.clone();
        // Restore a persisted token (if any) before subscribing, so the first
        // loop iteration sees the restored `Authorized { Unknown }` state and
        // runs the org probe.
        controller.restore_from_store();

        let rx = controller.subscribe();
        let probe_state = server_state.clone();
        let broadcast_state = server_state.clone();
        run_auth_forwarder(
            rx,
            |token| {
                let server_state = probe_state.clone();
                async move { github_auth::spawn_org_recheck(server_state, token) }
            },
            |dto| {
                let server_state = broadcast_state.clone();
                async move { server_state.broadcast_github_auth_state(dto).await }
            },
        )
        .await;
    })
}

/// Run the frontend server until the listener fails.
///
/// `socket_path` is bound exclusively (the file is removed first if it exists).
/// When `pid_file_path` is `Some`, the engine takes a non-blocking exclusive
/// flock on a sibling of that path, writes its pid, and holds both for the
/// process lifetime. The kernel releases the flock on process exit;
/// `serve()` returning does not unlock or unlink the pid file, so a slow
/// tokio runtime teardown cannot look like an exited engine. This happens
/// *before* opening the state database so a slow `WorkDb::open` cannot look
/// like an exited engine to the macOS app supervisor. A second process that
/// loses the flock returns `Err` immediately with an `instance lock held`
/// message and an `instance_lock_failed` audit record — it must not wait
/// on SQLite. Pass `None` from in-process tests to avoid touching shared
/// filesystem state. When `events_socket_path` is `Some`, the engine
/// also binds the worker events socket (mode 0600) and runs an accept loop
/// that decodes hook payloads via the worker registry; pass `None` from
/// tests that don't exercise the events channel.
///
/// When `control_token_path` is `Some`, the engine mints a random
/// secret on startup and writes it to that path (mode 0600) via
/// [`boss_engine_runtime::engine_control::write_token_file`], which refuses to
/// overwrite a token still owned by a live engine — so `serve` returns
/// `Err` rather than starting if `control_token_path` already resolves
/// to a live engine's token. The engine accepts matching
/// `Shutdown { token }` RPCs on the frontend socket, and the file is
/// removed on graceful exit via [`boss_engine_runtime::engine_control::ControlTokenGuard`].
/// Tests pass `None` to skip the file entirely; in-process callers
/// own the runtime handle and don't need an authenticated wire path.
///
/// When `watched_parent_pid` is `Some(ppid)`, a background task polls
/// `kill(ppid, 0)` once per second; if the process is gone the task fires an
/// orphan-shutdown trigger that causes this function to return `Ok(())`.
/// Pass `None` from in-process tests that don't need orphan detection.
pub async fn serve(
    cfg: Arc<RuntimeConfig>,
    socket_path: std::path::PathBuf,
    pid_file_path: Option<std::path::PathBuf>,
    events_socket_path: Option<std::path::PathBuf>,
    control_token_path: Option<std::path::PathBuf>,
    watched_parent_pid: Option<libc::pid_t>,
) -> Result<()> {
    serve_with_merge_probe(
        cfg,
        socket_path,
        pid_file_path,
        events_socket_path,
        control_token_path,
        watched_parent_pid,
        None,
    )
    .await
}

/// What `WorkConfig::events_socket_path` should be after this `serve` call,
/// given the path the config already carries and the path (if any) this call
/// is about to bind.
///
/// `bound` is authoritative whenever it is `Some`: this call *is* the
/// binding, so if `existing` names a different path, keeping `existing` would
/// silently hand every downstream resolver (`bound_events_socket_path`) a
/// path nobody is listening on. `bound: None` just means this particular
/// `serve` call didn't bind a socket (e.g. an in-process test) — that is not
/// evidence `existing` was wrong, so it passes through unchanged.
fn stamped_events_socket_path(existing: Option<&Path>, bound: Option<&Path>) -> Option<std::path::PathBuf> {
    match bound {
        Some(bound) => Some(bound.to_path_buf()),
        None => existing.map(|p| p.to_path_buf()),
    }
}

/// What `WorkConfig::frontend_socket_path` should be after this `serve` call.
///
/// `bound` is always authoritative: this call *is* the binding. `existing`
/// is the config's current stamp — `None` (unstamped in-process config),
/// a different path (`WorkConfig::load_from` seeds `$BOSS_SOCKET_PATH` /
/// the production default), or already the bound path (`run` stamped it).
/// All three yield `bound`.
fn stamped_frontend_socket_path(_existing: Option<&Path>, bound: &Path) -> std::path::PathBuf {
    bound.to_path_buf()
}

/// Optional `serve` collaborators tests inject instead of production ones.
#[derive(Default)]
pub struct ServeOverrides {
    /// Reports whether the shared hub handle exists after startup recovery and binding.
    pub hub_listener_ready: Option<tokio::sync::oneshot::Sender<bool>>,
    /// Fake live-CI probe for RPC validation. `None` uses `CommandMergeProbe`.
    pub merge_probe: Option<Arc<dyn boss_engine_merge_poller::MergeProbe>>,
    /// Background poller probe, separate from RPC fixtures so a sweep cannot
    /// consume their responses or transition their records before a request.
    /// `None` uses `CommandMergeProbe`.
    pub merge_poll_probe: Option<Arc<dyn boss_engine_merge_poller::MergeProbe>>,
    /// Shared worker pid map so a test can register its process as a
    /// worker shell before a subprocess `boss` call is attributed.
    pub worker_registry: Option<boss_engine_runtime::worker_registry::WorkerRegistry>,
}

/// Bound on the whole local-capability probe (`gh auth status` plus per-driver
/// PATH probes). Expiry is a failed probe: auto rows are cleared and the
/// discovery hold is lifted so dispatch is not held for the life of the process.
const LOCAL_CAPABILITY_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Holds the local-capability-discovery dispatch hold for its lifetime and
/// lifts it on drop. Drop runs on return and on unwind (a panic inside the
/// probe), not on a hang — a wedged probe is bounded separately by
/// [`LOCAL_CAPABILITY_PROBE_TIMEOUT`], which treats expiry as a failed
/// probe. This guard never clears [`ExecutionCoordinator::startup_recovery_pending`].
struct CapabilityDiscoveryPendingGuard {
    coordinator: Arc<ExecutionCoordinator>,
}

impl CapabilityDiscoveryPendingGuard {
    fn new(coordinator: Arc<ExecutionCoordinator>) -> Self {
        Self { coordinator }
    }
}

impl Drop for CapabilityDiscoveryPendingGuard {
    fn drop(&mut self) {
        self.coordinator.set_local_capability_discovery_pending(false);
        self.coordinator.kick();
    }
}

/// Same as [`serve`], but accepts an optional `MergeProbe` override, plumbed
/// straight through to [`ServerState`]. Production callers (and most tests)
/// go through `serve` and get the real `CommandMergeProbe`; tests that need
/// to drive the CI-remediation validation gates (green / pending / red)
/// deterministically — without shelling out to `gh` — inject a fake here.
pub async fn serve_with_merge_probe(
    cfg: Arc<RuntimeConfig>,
    socket_path: std::path::PathBuf,
    pid_file_path: Option<std::path::PathBuf>,
    events_socket_path: Option<std::path::PathBuf>,
    control_token_path: Option<std::path::PathBuf>,
    watched_parent_pid: Option<libc::pid_t>,
    merge_probe_override: Option<Arc<dyn boss_engine_merge_poller::MergeProbe>>,
) -> Result<()> {
    serve_with_overrides(
        cfg,
        socket_path,
        pid_file_path,
        events_socket_path,
        control_token_path,
        watched_parent_pid,
        ServeOverrides {
            merge_probe: merge_probe_override,
            ..Default::default()
        },
    )
    .await
}

/// Same as [`serve_with_merge_probe`], with a [`ServeOverrides`] bundle so
/// callers can also inject a cloned [`boss_engine_runtime::worker_registry::WorkerRegistry`].
pub async fn serve_with_overrides(
    cfg: Arc<RuntimeConfig>,
    socket_path: std::path::PathBuf,
    pid_file_path: Option<std::path::PathBuf>,
    events_socket_path: Option<std::path::PathBuf>,
    control_token_path: Option<std::path::PathBuf>,
    watched_parent_pid: Option<libc::pid_t>,
    overrides: ServeOverrides,
) -> Result<()> {
    let result = boss_task_scope::run(serve_scoped(
        cfg,
        socket_path,
        pid_file_path,
        events_socket_path,
        control_token_path,
        watched_parent_pid,
        overrides,
    ))
    .await;
    if result.is_ok() {
        tracing::info!("engine shutdown complete");
    }
    result
}

async fn serve_scoped(
    cfg: Arc<RuntimeConfig>,
    socket_path: std::path::PathBuf,
    pid_file_path: Option<std::path::PathBuf>,
    events_socket_path: Option<std::path::PathBuf>,
    control_token_path: Option<std::path::PathBuf>,
    watched_parent_pid: Option<libc::pid_t>,
    overrides: ServeOverrides,
) -> Result<()> {
    let app_pid = current_parent_pid();

    // The sockets / token this call is about to bind or write are the ones
    // every worker must inherit. Stamp them onto the config so downstream
    // resolvers read the binding instead of re-deriving it from the
    // environment. In production `run` already set the frontend socket and
    // the overwrite is a no-op; it matters for in-process callers that pass
    // an explicit socket path alongside a config built without one. See
    // [`stamped_events_socket_path`] / [`stamped_frontend_socket_path`] for
    // the merge rules.
    let stamped_events =
        stamped_events_socket_path(cfg.work.events_socket_path.as_deref(), events_socket_path.as_deref());
    let stamped_frontend = stamped_frontend_socket_path(cfg.work.frontend_socket_path.as_deref(), &socket_path);
    let events_changed = stamped_events.as_deref() != cfg.work.events_socket_path.as_deref();
    let frontend_changed = cfg.work.frontend_socket_path.as_deref() != Some(stamped_frontend.as_path());
    let stamped_token = match &control_token_path {
        Some(bound) => Some(bound.clone()),
        None => cfg.work.control_token_path.clone(),
    };
    let token_changed = stamped_token != cfg.work.control_token_path;
    let cfg = if events_changed || frontend_changed || token_changed {
        let mut work = cfg.work.clone();
        if events_changed {
            work.events_socket_path = stamped_events;
        }
        if frontend_changed {
            work.frontend_socket_path = Some(stamped_frontend);
        }
        if token_changed {
            work.control_token_path = stamped_token;
        }
        Arc::new(cfg.with_work(work))
    } else {
        cfg
    };
    // Fixture engines inherit the pane's hub env. Refuse production listen,
    // CA and TLS identity here so both `run` and in-process `serve` isolate
    // before the listener binds. Production sockets are unchanged.
    let isolation = IsolationPaths::derive(&socket_path.to_string_lossy());
    let isolated_hub = cfg
        .work
        .hub
        .clone()
        .isolate_for_fixture(isolation.is_test_fixture, isolation.scoped_path("hub-credentials"));
    let cfg = {
        let mut work = cfg.work.clone();
        work.hub = isolated_hub;
        Arc::new(cfg.with_work(work))
    };

    // Refuse to proceed at all if a live process already holds the events
    // socket path — before the control-token file or the frontend socket
    // are touched. `bind_events_socket` probes again immediately
    // before it unlinks (belt-and-suspenders for callers that reach it some
    // other way), but by then the token/frontend-socket writes below
    // would already have clobbered a live engine's state on refusal, which is
    // worse than not probing at all.
    if let Some(path) = &events_socket_path
        && boss_engine_runtime::events_socket::path_has_a_live_listener(path)
    {
        let owner = std::os::unix::net::UnixStream::connect(path)
            .ok()
            .and_then(|stream| {
                stream.set_nonblocking(true).ok()?;
                tokio::net::UnixStream::from_std(stream).ok()
            })
            .and_then(|stream| peer_pid(&stream).ok());
        return Err(anyhow::anyhow!(
            "refusing to start: a live process ({}) is already listening on the events socket {}",
            owner.map(|p| p.to_string()).unwrap_or_else(|| "unknown pid".to_owned()),
            path.display()
        ));
    }

    // Claim the pid file (non-blocking exclusive flock) *before* opening the
    // state database or writing the control token. Socket reachability is the
    // external liveness oracle; the lifetime flock independently makes a
    // CLI-vs-app start race fail closed with an explicit audit record instead
    // of racing SQLite setup. `nohup` reparents the engine to launchd, so ppid
    // is not enough to tell those launchers apart — see the `launched_by`
    // field on the audit `start` record.
    //
    // The guard is leaked on purpose: Drop would release the flock and unlink
    // the pid file at `serve()` return, which is before `#[tokio::main]`
    // drops the runtime. A hung worker thread during that teardown is still
    // this process; the singleton must hold until the kernel closes the fd.
    if let Some(path) = &pid_file_path {
        match PidFileGuard::acquire(path) {
            Ok(guard) => {
                tracing::info!(pid = guard.pid, pid_file = %path.display(), "engine pid file is ready");
                guard.hold_until_process_exit();
            }
            Err(err) => {
                if let super::pid_file::AcquireError::AlreadyHeld { holder_pid, .. } = &err {
                    boss_engine_runtime::audit::record_instance_lock_failed(path, *holder_pid);
                }
                return Err(err.into());
            }
        }
    }

    let (control_token, _control_token_guard) = match control_token_path {
        Some(path) => {
            let token = boss_engine_runtime::engine_control::generate_token();
            let contents = boss_engine_runtime::engine_control::ControlTokenFile {
                token: token.clone(),
                socket_path: socket_path.display().to_string(),
                pid: std::process::id(),
            };
            boss_engine_runtime::engine_control::write_token_file(&path, &contents)
                .with_context(|| format!("failed to write engine-control token file {}", path.display()))?;
            tracing::info!(
                token_path = %path.display(),
                "engine-control token: ready",
            );
            let guard = boss_engine_runtime::engine_control::ControlTokenGuard::new(
                path.clone(),
                std::process::id(),
                token.clone(),
            );
            (Some(Arc::new(token)), Some(guard))
        }
        None => (None, None),
    };
    // Cold-start ledger, phase 1: everything between the control token and
    // the frontend socket bind ("gap A" in the cold-start investigation).
    // The app cannot connect until this phase ends, so every step here is
    // directly on the "no data after an update" path.
    let mut pre_bind = boss_engine_runtime::startup_timing::StartupTimeline::begin("pre_bind");
    let server_state = ServerState::new_arc_with_app_pid_and_merge_probe(
        cfg.clone(),
        app_pid,
        control_token.clone(),
        ServerStateOverrides {
            merge_probe: overrides.merge_probe,
            worker_registry: overrides.worker_registry,
            ..Default::default()
        },
    )?;
    pre_bind.mark("server_state");
    super::panic_hook::install(&server_state);

    // Local host capability discovery (`uname`, `gh auth status`, one login
    // shell per registered driver — seconds of subprocess time). It runs in
    // the background so the socket binds first, with three guarantees that
    // keep discovery correct:
    //
    // 1. Stale rows are wiped *before* the probe starts, so a driver that
    //    was uninstalled since the last boot never looks available on the
    //    strength of last boot's row.
    // 2. Dispatch is held (`local_capability_discovery_pending`) until the
    //    probe has written its result, so nothing is scheduled against an
    //    unverified host — and nothing is *failed* with "driver discovery
    //    has not run" during the window either. A second hold
    //    (`startup_recovery_pending`) independently covers post-bind
    //    adoption and reconcile, so a finished probe cannot kick the
    //    scheduler before those sweeps run.
    // 3. A probe that cannot write its result — including one that exceeds
    //    [`LOCAL_CAPABILITY_PROBE_TIMEOUT`] — logs at `error` and leaves
    //    the host with no `drivers-probed=true` row: driver-constrained
    //    selection then reports `DriverProbeNotRun` loudly instead of
    //    silently matching.
    server_state.execution_coordinator.set_startup_recovery_pending(true);
    let local_quarantine =
        boss_engine_runtime::local_worker_quarantine::quarantine_historical_local_workers(&server_state.work_db)
            .context("establishing historical local worker quarantine before startup recovery")?;

    server_state
        .execution_coordinator
        .set_local_capability_discovery_pending(true);
    if let Err(err) = server_state.work_db.clear_local_host_auto_capabilities() {
        tracing::error!(
            error = %format!("{err:#}"),
            "startup: failed to clear the local host's stale auto capabilities before re-probing",
        );
    }
    {
        let state = server_state.clone();
        boss_task_scope::spawn(async move {
            // Drop covers return and panic-unwind only. The timeout below
            // fail-closes the database state and lifts the discovery hold;
            // a blocking discovery that outlives it is harmless because its
            // closure is pure.
            let _pending_guard = CapabilityDiscoveryPendingGuard::new(state.execution_coordinator.clone());
            let started = std::time::Instant::now();
            // Discovery itself is pure. Keeping the database write outside
            // `spawn_blocking` means a timed-out JoinHandle cannot later
            // repopulate capabilities after this task has failed closed.
            let probe = tokio::task::spawn_blocking(boss_engine_runtime::host_registry::discover_local_capabilities);
            match tokio::time::timeout(LOCAL_CAPABILITY_PROBE_TIMEOUT, probe).await {
                Ok(Ok(capabilities)) => match state.work_db.replace_auto_host_capabilities("local", &capabilities) {
                    Ok(()) => tracing::info!(
                        capabilities = ?capabilities,
                        driver_count = capabilities.iter().filter(|capability| capability.starts_with("driver=")).count(),
                        probe_ms = started.elapsed().as_millis() as u64,
                        total_ms = started.elapsed().as_millis() as u64,
                        "startup: local host capability discovery complete; lifting the dispatch hold",
                    ),
                    Err(err) => {
                        tracing::error!(
                            error = %format!("{err:#}"),
                            total_ms = started.elapsed().as_millis() as u64,
                            "startup: local host capability discovery FAILED; the local host has no \
                             verified capabilities, so driver-constrained dispatch will report \
                             DriverProbeNotRun until the engine restarts",
                        );
                        if let Err(err) = state.work_db.clear_local_host_auto_capabilities() {
                            tracing::error!(
                                error = %format!("{err:#}"),
                                "startup: could not clear stale local auto capabilities after a failed probe",
                            );
                        }
                    }
                },
                Ok(Err(join_err)) => {
                    tracing::error!(
                        error = %format!("{join_err:#}"),
                        total_ms = started.elapsed().as_millis() as u64,
                        "startup: local host capability discovery panicked; the local host has no \
                         verified capabilities, so driver-constrained dispatch will report \
                         DriverProbeNotRun until the engine restarts",
                    );
                    if let Err(err) = state.work_db.clear_local_host_auto_capabilities() {
                        tracing::error!(
                            error = %format!("{err:#}"),
                            "startup: could not clear stale local auto capabilities after a panicked probe",
                        );
                    }
                }
                Err(_elapsed) => {
                    tracing::error!(
                        timeout_s = LOCAL_CAPABILITY_PROBE_TIMEOUT.as_secs(),
                        total_ms = started.elapsed().as_millis() as u64,
                        "startup: local host capability discovery did not complete in time; \
                         treating the probe as failed and lifting the dispatch hold \
                         (gh auth status / driver probes can hang on a black-holed network)",
                    );
                    if let Err(err) = state.work_db.clear_local_host_auto_capabilities() {
                        tracing::error!(
                            error = %format!("{err:#}"),
                            "startup: could not clear stale local auto capabilities after a timed-out probe",
                        );
                    }
                }
            }
        });
    }
    pre_bind.mark("local_capability_probe_spawned");

    let tmux_preflight =
        boss_engine_runtime::tmux_preflight::TmuxPreflight::probe_with_socket(&server_state.tmux_socket_path).await;
    if let Some(reason) = tmux_preflight.unavailable_reason() {
        tracing::error!(%reason, "tmux preflight failed; refusing all new local dispatches");
        server_state
            .execution_coordinator
            .set_dispatch_preflight_block(Some(reason.to_owned()));
        raise_tmux_preflight_attention(&server_state, reason).await;
    } else if let boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready { program, version } = &tmux_preflight {
        tracing::info!(tmux_program = %program.display(), tmux_version_major = version.major, tmux_version_minor = version.minor, "tmux preflight passed");
    }
    *server_state
        .tmux_preflight
        .write()
        .expect("tmux preflight lock poisoned") = tmux_preflight;
    server_state.start_tmux_health_monitor().await;

    // A coordinator has no worker run to pull it through the ordinary tmux
    // adoption pass. Watch its singleton independently so an exited Claude
    // child is recreated by the engine even while the app is closed. The
    // helper never creates an absent singleton; first creation remains tied
    // to app registration, after that app has prepared the session files.
    let coordinator_supervisor_state = server_state.clone();
    boss_task_scope::spawn(async move {
        let mut restart_failures = boss_engine_runtime::coordinator_tmux::CoordinatorRestartFailures::new();
        // Short first delay so a registration-time attach miss is retried
        // promptly; later passes set delay from the pass outcome.
        let mut delay = Duration::from_millis(500);
        loop {
            tokio::time::sleep(delay).await;
            let program = match coordinator_supervisor_state.tmux_preflight.read() {
                Ok(guard) => match &*guard {
                    boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready { program, .. }
                    | boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown { program } => program.clone(),
                    boss_engine_runtime::tmux_preflight::TmuxPreflight::Unavailable { .. } => {
                        delay = boss_engine_runtime::coordinator_tmux::CoordinatorRestartFailures::BACKOFF_CAP;
                        continue;
                    }
                },
                Err(_) => {
                    tracing::error!("coordinator tmux supervisor stopped: preflight lock poisoned");
                    return;
                }
            };
            let Ok(tmux) = coordinator_supervisor_state.tmux_from_program(program) else {
                tracing::error!("coordinator tmux supervisor stopped: preflight supplied an invalid path");
                return;
            };
            let legacy_tmux = boss_tmux::Tmux::for_legacy_label_server(tmux.program().to_path_buf()).ok();
            // Only the lock-held span is computed here; any await that can
            // raise an attention (note_coordinator_restart_failure /
            // raise_coordinator_restart_churn_attention) happens after the
            // guard drops below, so a slow attention publish never blocks
            // coordinator attach/recreate.
            let (restart, active_tmux) = {
                let _guard = coordinator_supervisor_state.coordinator_tmux_lock.lock().await;
                let working_directory = match coordinator_supervisor_state.coordinator_session_directory() {
                    Ok(path) => Some(path),
                    Err(error) => {
                        tracing::warn!(
                            error = %format!("{error:#}"),
                            "coordinator tmux supervisor: session directory not ready"
                        );
                        None
                    }
                };
                let active_tmux =
                    boss_engine_runtime::coordinator_tmux::resolve_active_handle(&tmux, legacy_tmux.as_ref())
                        .await
                        .clone();
                let restart = match working_directory {
                    Some(working_directory) => Some(
                        boss_engine_runtime::coordinator_tmux::restart_if_dead(
                            &boss_engine_runtime::coordinator_tmux::CoordinatorSpawn::builder()
                                .work_db(coordinator_supervisor_state.work_db.as_ref())
                                .tmux(&active_tmux)
                                .create_tmux(&tmux)
                                .model(&coordinator_supervisor_state.coordinator_model)
                                .working_directory(&working_directory)
                                .version_probe(&boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe)
                                .design_docs(&coordinator_supervisor_state.design_docs)
                                .maybe_engine_socket_path(coordinator_supervisor_state.coordinator_engine_socket())
                                .build(),
                            restart_failures.restart_churn(),
                        )
                        .await,
                    ),
                    None => None,
                };
                (restart, active_tmux)
            };
            match restart {
                None => {
                    delay =
                        note_coordinator_restart_failure(&mut restart_failures, &coordinator_supervisor_state).await;
                }
                Some(Ok(Some(record))) => {
                    let churn = restart_failures.record_restart();
                    if churn.notify {
                        raise_coordinator_restart_churn_attention(&coordinator_supervisor_state).await;
                    }
                    tracing::warn!(
                        restart_churn = restart_failures.restart_churn(),
                        delay_secs = churn.delay.as_secs(),
                        "coordinator tmux supervisor: recreated a dead coordinator session"
                    );
                    crate::app::sessions::request_coordinator_attachment(
                        coordinator_supervisor_state.clone(),
                        &tmux,
                        record,
                    )
                    .await;
                    delay = churn.delay;
                }
                Some(Ok(None)) => {
                    restart_failures.record_success();
                    delay = Duration::from_secs(10);
                    let app_registered = coordinator_supervisor_state.app_session.lock().await.is_some();
                    let record = coordinator_supervisor_state
                        .work_db
                        .coordinator_tmux_record()
                        .ok()
                        .flatten();
                    if let Some(record) = record.as_ref() {
                        crate::app::sessions::refresh_coordinator_pid(
                            &coordinator_supervisor_state,
                            &active_tmux,
                            record,
                        )
                        .await;
                    } else {
                        coordinator_supervisor_state.clear_boss_pid();
                    }
                    // Capture runs in the background so a slow transcript read
                    // never delays attach and liveness handling.
                    coordinator_supervisor_state.spawn_coordinator_usage_refresh();
                    if let (true, Some(record)) = (app_registered, record) {
                        let attached = coordinator_supervisor_state
                            .coordinator_attached_spawn_token
                            .lock()
                            .expect("coordinator attached token mutex poisoned")
                            .clone();
                        if attached.as_deref() != Some(record.spawn_token.as_str()) {
                            crate::app::sessions::request_coordinator_attachment(
                                coordinator_supervisor_state.clone(),
                                &active_tmux,
                                record,
                            )
                            .await;
                        } else {
                            crate::app::sessions::refresh_coordinator_update_available(
                                coordinator_supervisor_state.clone(),
                                &active_tmux,
                                record,
                            )
                            .await;
                        }
                    }
                }
                Some(Err(error)) => {
                    tracing::warn!(error = %format!("{error:#}"), "coordinator tmux supervisor pass failed");
                    delay =
                        note_coordinator_restart_failure(&mut restart_failures, &coordinator_supervisor_state).await;
                }
            }
        }
    });

    pre_bind.mark("tmux_preflight");

    // GitHub API usage telemetry: install the process-wide sink and start
    // its batching writer.
    //
    // Placed here, immediately after `ServerState` exists and before any
    // subsystem loop is spawned, for two reasons. It must come *after*
    // `ServerState::new` (which runs `metrics_init::init_all`), because
    // the sink increments static handles and the registry panics on an
    // unregistered increment. And it must come *before* the sweep loops
    // below, several of which fire a pass the instant they are spawned —
    // installing later would silently drop each of those first passes
    // from the usage profile.
    //
    // Not in `ServerState`'s constructor itself: this spawns a task, and
    // that constructor also runs from synchronous unit tests with no
    // Tokio reactor.
    let _github_api_usage_handle =
        boss_engine_runtime::github_api_usage::install(server_state.metrics.clone(), server_state.work_db.clone());

    pre_bind.mark("github_api_usage_install");

    // A socket file with a live process behind it must never be unlinked;
    // only a crashed engine's leftover is safe to rebind. Same probe as the
    // events socket below — the frontend socket is what the macOS app and
    // `bossctl` connect to, so stealing it is at least as damaging.
    if boss_engine_runtime::events_socket::path_has_a_live_listener(&socket_path) {
        let owner = std::os::unix::net::UnixStream::connect(&socket_path)
            .ok()
            .and_then(|stream| {
                stream.set_nonblocking(true).ok()?;
                tokio::net::UnixStream::from_std(stream).ok()
            })
            .and_then(|stream| peer_pid(&stream).ok());
        return Err(anyhow::anyhow!(
            "refusing to start: a live process ({}) is already listening on the frontend socket {}",
            owner.map(|p| p.to_string()).unwrap_or_else(|| "unknown pid".to_owned()),
            socket_path.display()
        ));
    }

    pre_bind.mark("live_listener_check");

    // A Planner run can only be active inside this engine process. Recover
    // every durable `running` row after ruling out a live frontend owner but
    // before the replacement engine becomes reachable or installs Populator.
    // This releases the project gate and surfaces an actionable follow-up for
    // every interrupted run without mutating a live engine's state.
    match server_state.work_db.recover_running_planner_runs_on_engine_restart() {
        Ok(recovered) if !recovered.is_empty() => {
            tracing::warn!(
                count = recovered.len(),
                "marked planner runs interrupted by the previous engine as failed at startup",
            );
            raise_recovered_planner_run_attentions(&server_state, &recovered).await;
        }
        Ok(_) => tracing::debug!("no running planner runs to recover at startup"),
        Err(err) => tracing::error!(?err, "planner-run restart recovery failed; continuing"),
    }

    pre_bind.mark("planner_run_recovery");

    if let Some(observer) = overrides.hub_listener_ready {
        let _ = observer.send(server_state.hub_stream().is_some());
    }

    // Always attempt to unlink any existing file at the path before
    // binding. `path.exists()` lies for dangling symlinks and races
    // with concurrent file ops; just call `remove_file` and ignore
    // `NotFound`. A stale file from a previous engine that crashed
    // without cleanup is the exact failure shape the 2026-05-07
    // incident left behind on `events.sock`; mirror the defensive
    // unlink here so the frontend socket can't develop the same drift.
    match tokio::fs::remove_file(&socket_path).await {
        Ok(()) => {
            tracing::info!(
                socket_path = %socket_path.display(),
                "frontend socket: unlinked stale file before bind",
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(
                anyhow::Error::new(err).context(format!("failed to remove existing socket {}", socket_path.display()))
            );
        }
    }

    let listener = match UnixListener::bind(&socket_path) {
        Ok(listener) => {
            boss_engine_runtime::audit::record_socket_bind(
                "frontend",
                &socket_path,
                boss_engine_runtime::audit::SocketBindResult::Succeeded,
            );
            listener
        }
        Err(err) => {
            let msg = err.to_string();
            boss_engine_runtime::audit::record_socket_bind(
                "frontend",
                &socket_path,
                boss_engine_runtime::audit::SocketBindResult::Failed(&msg),
            );
            return Err(
                anyhow::Error::new(err).context(format!("failed to bind unix socket {}", socket_path.display()))
            );
        }
    };

    tracing::info!(socket_path = %socket_path.display(), "frontend socket is ready");
    println!("boss-engine listening on {}", socket_path.display());
    pre_bind.mark("frontend_socket_bind");
    pre_bind.finish();

    // Cold-start ledger, phase 2: everything between the frontend socket
    // bind and its accept loop ("gap B"). The app can `connect()` during
    // this phase but no request is answered until it ends, so a long step
    // here is a connected-but-silent engine from the app's point of view.
    let mut post_bind = boss_engine_runtime::startup_timing::StartupTimeline::begin("post_bind");

    if let Some(path) = events_socket_path {
        let events_listener = match bind_events_socket(&path) {
            Ok(listener) => {
                boss_engine_runtime::audit::record_socket_bind(
                    "events",
                    &path,
                    boss_engine_runtime::audit::SocketBindResult::Succeeded,
                );
                listener
            }
            Err(err) => {
                let msg = err.to_string();
                boss_engine_runtime::audit::record_socket_bind(
                    "events",
                    &path,
                    boss_engine_runtime::audit::SocketBindResult::Failed(&msg),
                );
                return Err(anyhow::Error::new(err).context(format!("failed to bind events socket {}", path.display())));
            }
        };
        tracing::info!(events_socket_path = %path.display(), "events socket is ready");
        let server_state_for_events = server_state.clone();
        boss_task_scope::spawn(async move {
            events_accept::run_events_accept_loop(events_listener, server_state_for_events).await;
        });
    }

    post_bind.mark("events_socket");

    // First, sweep "ghost active" rows that the previous engine left
    // behind without ever spawning a worker — `tasks.status = 'active'`
    // with no `work_runs` history at all. These are demoted back to
    // `todo` so `boss chore list --status active` and
    // `bossctl agents list` can't drift apart on the strength of a
    // chore that never reached a slot. Items with run history are
    // left alone for `reconcile_active_dispatch` below to redispatch.
    match server_state.work_db.heal_ghost_active_chores() {
        Ok(healed) if !healed.is_empty() => {
            let ids: Vec<&str> = healed.iter().map(|h| h.work_item_id.as_str()).collect();
            tracing::warn!(
                count = healed.len(),
                ids = ?ids,
                "demoted ghost-active chores with no run history",
            );
            // Publish an invalidation on each owning product topic so
            // subscribed kanban views refetch and move the card out of
            // Doing immediately — without this the engine's demotion
            // stays invisible to the UI until the next manual refresh,
            // which is the silent-divergence half of #680.
            for h in &healed {
                server_state
                    .publisher
                    .publish_work_item_changed(
                        &h.product_id,
                        &h.work_item_id,
                        "ghost-active demotion: dispatch never reached a worker",
                    )
                    .await;
            }
        }
        Ok(_) => {
            tracing::debug!("no ghost-active chores to demote at startup");
        }
        Err(err) => {
            tracing::error!(?err, "ghost-active sweep failed; continuing");
        }
    }

    post_bind.mark("ghost_active_sweep");

    // Second, sweep any `queued`/`ready`/`waiting_dependency` execution
    // stranded against a work item that is already terminal (done/archived/
    // cancelled) or soft-deleted. These can only exist from a race the
    // create-time guards missed (or a prior build that predates them) —
    // left alone they show up as phantom pending runs in `bossctl agents
    // list` / `boss chore show` for a row that will never dispatch.
    match server_state.work_db.abandon_stranded_executions_on_closed_work_items() {
        Ok(abandoned) if !abandoned.is_empty() => {
            let ids: Vec<&str> = abandoned.iter().map(|a| a.execution_id.as_str()).collect();
            tracing::warn!(
                count = abandoned.len(),
                execution_ids = ?ids,
                "abandoned stranded executions on closed work items at startup",
            );
        }
        Ok(_) => {
            tracing::debug!("no stranded executions on closed work items at startup");
        }
        Err(err) => {
            tracing::error!(?err, "stranded-execution sweep failed; continuing");
        }
    }

    post_bind.mark("stranded_execution_sweep");

    // Recover conflict-ladder attempts orphaned by the previous engine's
    // shutdown. The escalation ladder's mechanical rungs (0/1) run inline in
    // the engine with no dispatched worker; a restart mid-rung leaves the
    // `conflict_resolutions` row non-terminal and the parent stuck
    // `blocked: merge_conflict` pointing at a dead attempt that the
    // conflict-watch re-arm path mistakes for a live "old-style" attempt
    // forever (the 2026-07-18 flunge incident). This sweep abandons each
    // such attempt, frees its idempotency slot, and flips the parent back to
    // `in_review` so the merge poller re-detects the still-open conflict and
    // re-enters the ladder. Runs before the poller/watch loops spawn, so no
    // live mechanical rung can race it.
    match server_state.work_db.reconcile_orphaned_conflict_ladder_attempts() {
        Ok(recovered) if !recovered.is_empty() => {
            tracing::warn!(
                count = recovered.len(),
                "recovered orphaned conflict-ladder attempts at startup",
            );
            for r in &recovered {
                // Refetch the kanban card out of the Blocked column now that
                // the parent is back in Review — without the invalidation the
                // engine's flip stays invisible until the next manual refresh.
                server_state
                    .publisher
                    .publish_work_item_changed(
                        &r.product_id,
                        &r.work_item_id,
                        "conflict_ladder_attempt_recovered: engine restart orphaned the in-flight attempt",
                    )
                    .await;
            }
        }
        Ok(_) => {
            tracing::debug!("no orphaned conflict-ladder attempts to recover at startup");
        }
        Err(err) => {
            tracing::error!(?err, "conflict-ladder orphan recovery sweep failed; continuing");
        }
    }

    match server_state.work_db.reconcile_stale_ci_merge_rebase_progress() {
        Ok(cleared) if cleared > 0 => {
            tracing::warn!(
                count = cleared,
                "cleared leftover CI-merge rebase progress detail at startup",
            );
        }
        Ok(_) => {}
        Err(err) => {
            tracing::error!(?err, "CI-merge rebase progress recovery sweep failed; continuing");
        }
    }

    post_bind.mark("conflict_ladder_orphan_recovery");

    // Install boss-event to a stable location and heal existing worker
    // settings.json files. This ensures that hook paths baked into worker
    // settings.json survive a `bazel clean` or workspace re-lease.
    //
    // Resolution at install time intentionally skips the stable-bin-dir
    // candidate (pass None) so we always copy the real binary from its
    // original source rather than potentially re-copying a previous install.
    //
    // If boss-event cannot be located (None), log a warning and skip the
    // install+heal step — the first worker spawn will hard-fail with a
    // clear error message rather than silently baking a bare name.
    let stable_boss_event_path_opt: Option<PathBuf> = {
        let engine_path = std::env::current_exe().unwrap_or_default();
        let workspace_dir = std::env::var_os("BUILD_WORKSPACE_DIRECTORY").map(PathBuf::from);
        let env_override = std::env::var_os("BOSS_EVENT_BIN").map(PathBuf::from);
        let boss_bin_dir = std::env::var_os("BOSS_BIN_DIR").map(PathBuf::from);
        match boss_execution_runner::resolve_boss_event_binary(
            &engine_path,
            workspace_dir.as_deref(),
            env_override.as_deref(),
            boss_bin_dir.as_deref(),
            None,
        ) {
            Some(current_shim) => {
                if let Some(home) = std::env::var_os("HOME") {
                    let stable_bin_dir = PathBuf::from(home).join("Library/Application Support/Boss/bin");
                    match boss_execution_runner::install_boss_event_to_stable_bin(&current_shim, &stable_bin_dir) {
                        Ok(stable) => {
                            tracing::info!(
                                stable_path = %stable.display(),
                                source_path = %current_shim.display(),
                                "boss-event installed to stable bin dir",
                            );
                            Some(stable)
                        }
                        Err(err) => {
                            tracing::warn!(
                                ?err,
                                source_path = %current_shim.display(),
                                "failed to install boss-event to stable bin dir; \
                                 new workers will use the resolved path",
                            );
                            Some(current_shim)
                        }
                    }
                } else {
                    Some(current_shim)
                }
            }
            None => {
                tracing::warn!(
                    "boss-event binary not found at engine startup (checked BOSS_EVENT_BIN, \
                     BOSS_BIN_DIR, runfiles, bazel-bin, and engine-sibling); \
                     skipping stable-install and settings heal. \
                     Worker spawns will hard-fail until boss-event is resolvable."
                );
                None
            }
        }
    };

    post_bind.mark("boss_event_install");

    // Heal existing worker settings files so a worker whose baked hook
    // path went stale (e.g. after a `bazel clean`) picks up the stable
    // boss-event path on the next engine restart. The settings files
    // live under the system temp dir, outside every workspace — see
    // `worker_setup` module docs.
    if let Some(stable_boss_event_path) = stable_boss_event_path_opt {
        let worker_settings_dir = boss_engine_runtime::worker_setup::worker_settings_dir();
        tracing::info!(
            dir = %worker_settings_dir.display(),
            new_path = %stable_boss_event_path.display(),
            "healing boss-event path in worker settings files",
        );
        boss_engine_runtime::worker_setup::heal_worker_settings_json(&worker_settings_dir, &stable_boss_event_path);
    }

    post_bind.mark("worker_settings_heal");

    // Reap cube workspace leases orphaned by a prior engine instance's
    // conflict-ladder rung-1 attempt (see the 2026-07-18 incident:
    // `boss_engine_runtime::ladder_lease_reap`'s module doc comment has the full story).
    // Independent of the in-flight-execution reconcile below — rung-1
    // leases carry no `work_executions` row — so this runs unconditionally
    // and first. Best-effort; never blocks startup.
    let ladder_leases_reaped =
        boss_engine_runtime::ladder_lease_reap::reap_orphaned_rung1_leases(server_state.cube_client.as_ref()).await;
    if ladder_leases_reaped > 0 {
        tracing::warn!(
            count = ladder_leases_reaped,
            "engine startup: reaped conflict-ladder rung-1 leases orphaned by a prior engine instance",
        );
    }

    post_bind.mark("ladder_lease_reap");

    // Adopt tmux-hosted workers that survived the restart before the
    // cube-probe reconcile below gets a turn: enumerate the private `boss`
    // tmux server, exact-match each live session's authoritative
    // `BOSS_SPAWN_TOKEN` against the durably-recorded non-terminal runs, and
    // rebuild the slot claim / `WorkerRegistry` / `LiveWorkerState` /
    // live-status summarizer this restart just emptied. A live session whose
    // token belongs to an execution the engine already terminalized is
    // handed to `boss_engine_runtime::worker_readoption` instead. See
    // `boss_engine_runtime::tmux_adoption` for the full algorithm.
    //
    // Best-effort: a host with no `tmux` on PATH (or one that never enabled
    // tmux hosting) simply skips this pass, exactly like every other
    // best-effort startup reconciler above.
    let tmux_adoption_report = match server_state.resolve_tmux() {
        Ok(tmux) => {
            if let Err(err) = tmux.unlink_stale_socket_file() {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "engine startup: failed to unlink a stale tmux socket file (non-fatal)"
                );
            }
            let report = boss_engine_runtime::tmux_adoption::run_boot_time_adoption(
                server_state.work_db.as_ref(),
                &tmux,
                server_state.execution_coordinator.as_ref(),
                server_state.as_ref(),
                server_state.as_ref(),
                server_state.dispatch_events.as_ref(),
                &boss_engine_runtime::tmux_adoption::PsEngineOwnerProbe,
            )
            .await;
            boss_engine_runtime::tmux_adoption::drain_legacy_label_server(
                server_state.work_db.as_ref(),
                tmux.program(),
                server_state.execution_coordinator.as_ref(),
                server_state.as_ref(),
                server_state.as_ref(),
                server_state.dispatch_events.as_ref(),
                &boss_engine_runtime::tmux_adoption::PsEngineOwnerProbe,
            )
            .await;
            report
        }
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "engine startup: tmux not resolvable; skipping the boot-time tmux worker adoption pass (best-effort)",
            );
            boss_engine_runtime::tmux_adoption::TmuxAdoptionOutcome::default()
        }
    };
    if !tmux_adoption_report.adopted_execution_ids.is_empty()
        || tmux_adoption_report.terminal_handoffs > 0
        || tmux_adoption_report.refused_schema_skew > 0
        || tmux_adoption_report.owner_conflict
    {
        tracing::info!(
            adopted = tmux_adoption_report.adopted_execution_ids.len(),
            repaired_intents = tmux_adoption_report.repaired_intents,
            terminal_handoffs = tmux_adoption_report.terminal_handoffs,
            refused_schema_skew = tmux_adoption_report.refused_schema_skew,
            owner_conflict = tmux_adoption_report.owner_conflict,
            "engine startup: tmux boot-time adoption pass complete",
        );
    }

    post_bind.mark("tmux_adoption");

    // The frontend socket is already accepting connections by this point in
    // startup (everything above is a post-bind step), so an app session that
    // reconnects quickly — the engine-restart ordering, app already running
    // — can register and run its own `reattach_worker_panes_to_registered_app`
    // pass (see `sessions::handle_register_app_session`) before boot-time
    // tmux adoption above has populated `live_worker_states`, finding zero
    // candidates and leaving every readopted worker without a viewer. Run
    // the same pass again now, for whichever app session (if any) won that
    // race and is already registered.
    if server_state.app_session.lock().await.is_some() {
        server_state.reattach_worker_panes_to_registered_app().await;
    }

    // Rehydrate dispatch for any work items that were in "Doing"
    // (status=active) when the engine last shut down but whose
    // executions ended without being moved out of the column. See
    // `tools/boss/docs/designs/work-kanban.md` §3 — the Doing column
    // is supposed to mirror "running or queued," and on startup we
    // re-issue RequestExecution for items that no longer satisfy
    // either half of that contract.
    //
    // On startup the in-memory live-worker registry is empty, so we
    // can't use it as the "is the worker still attached" oracle —
    // taking it at face value would treat every persisted in-flight
    // execution as orphaned and spawn a *second* worker on top of the
    // one already running. That's the duplicate-dispatch bug observed
    // on 2026-05-07 (slot 1+7 / slot 4+8 each on the same chore).
    //
    // Instead, probe `cube workspace list` once and mark every
    // persisted in-flight execution Live / Dead / Unknown based on
    // whether its lease is still bound to the same workspace. The
    // events socket is intentionally NOT consulted (it can be the
    // first thing to break on a crash). See `boss_engine_runtime::run_reconcile`
    // for the verdict rules.
    //
    // Runs the tmux adoption pass above already claimed are excluded here —
    // tmux already proved them alive more directly than a cube lease
    // snapshot can, so `run_reconcile` covers only what adoption did not
    // claim.
    // Host-routed cube resolution for every lease operation that runs
    // OUTSIDE the dispatch loop. A cube lease is tracked only by the cube
    // daemon on the host its workspace lives on, so heartbeating,
    // confirming, or force-releasing a REMOTE lease against the engine's
    // own local cube asks the wrong machine and always fails ("lease … is
    // not tracked") — while the lease sits healthy on the remote host. This
    // resolves each execution to the cube that issued its lease, reusing
    // the coordinator's own `HostAdapterProvider` (and therefore the same
    // per-host `ControlMaster`), and falls back to the local cube for
    // `local` runs so single-host deployments are unchanged.
    let host_routed_cubes: Arc<dyn boss_engine_runtime::cube_lease_heartbeat::ExecutionCubes> =
        Arc::new(boss_engine_runtime::cube_lease_heartbeat::HostRoutedCubes::new(
            server_state.work_db.clone(),
            server_state.execution_coordinator.host_adapter_provider(),
            server_state.cube_client.clone(),
        ));

    match server_state.work_db.release_stale_claimed_executions() {
        Ok(released) if !released.is_empty() => {
            tracing::warn!(
                count = released.len(),
                ids = ?released,
                "startup: reverted leftover claimed executions to ready (spawn died with the previous process)"
            );
        }
        Ok(_) => {}
        Err(err) => {
            tracing::error!(
                ?err,
                "startup: failed to revert leftover claimed executions; they will sit unpicked until a human retries"
            );
        }
    }

    post_bind.mark("release_stale_claimed");

    // Judge review-guide attempts only with the tmux adoption pass's
    // liveness in hand: an attempt bound to an `orphaned` execution whose
    // pane adoption just observed alive (adopted, or handed to re-adoption)
    // must not be closed on the strength of a status re-adoption is about
    // to reverse. The pass also probes the durable pid of every other
    // orphaned execution itself; each attempt it acts on or keeps open is
    // logged with its ids and reason.
    let review_guide_live_runs: HashSet<String> = tmux_adoption_report
        .adopted_execution_ids
        .iter()
        .chain(tmux_adoption_report.terminal_handoff_execution_ids.iter())
        .cloned()
        .collect();
    match server_state
        .work_db
        .reconcile_pr_review_guide_attempts_with_live_runs(&review_guide_live_runs, &|id| {
            boss_engine_runtime::durable_liveness::probe_execution_worker_within(
                &server_state.work_db,
                id,
                boss_engine_runtime::durable_liveness::REDISPATCH_PID_TRUST_SECS,
                boss_engine_utils::epoch_time::now_epoch_secs(),
            )
            .is_alive()
        }) {
        Ok(acted) if acted > 0 => tracing::info!(
            acted,
            "engine startup: reconciled stranded or unbound review-guide attempts (per-attempt lines above)"
        ),
        Ok(_) => {}
        Err(err) => tracing::warn!(?err, "engine startup: review-guide attempt reconcile failed"),
    }
    post_bind.mark("review_guide_attempt_reconcile");

    // Publish guides that were submitted while their attempt was wrongly
    // closed by an earlier engine (stored as `rejected` proposals). The
    // pass validates each body with `git`, so it runs off the runtime
    // workers.
    {
        let state = server_state.clone();
        match tokio::task::spawn_blocking(move || {
            boss_engine_runtime::review_guide_validation::recover_orphaned_submissions(&state.work_db)
        })
        .await
        {
            Ok(Ok(report)) if !report.is_empty() => tracing::info!(
                published = report.published.len(),
                skipped = report.skipped.len(),
                published_ids = ?report.published,
                skipped_ids = ?report.skipped,
                "engine startup: recovered review-guide submissions that had been refused for a wrongly closed attempt",
            ),
            Ok(Ok(_)) => {}
            Ok(Err(err)) => tracing::warn!(?err, "engine startup: review-guide submission recovery failed"),
            Err(err) => tracing::warn!(?err, "engine startup: review-guide submission recovery task failed"),
        }
    }
    post_bind.mark("review_guide_submission_recovery");

    // The pass probes each candidate PR with a blocking `gh pr view`, so run
    // it off the async runtime workers.
    {
        let state = server_state.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            state.reenqueue_pre_start_failed_review_guides(&boss_work_db::GhPrStateChecker)
        })
        .await
        {
            tracing::warn!(?err, "engine startup: review-guide re-enqueue task failed");
        }
    }
    post_bind.mark("review_guide_reenqueue");

    let in_flight = match server_state.work_db.list_in_flight_executions() {
        Ok(rows) => rows
            .into_iter()
            .filter(|execution| !tmux_adoption_report.adopted_execution_ids.contains(&execution.id))
            .collect(),
        Err(err) => {
            tracing::error!(
                ?err,
                "failed to list in-flight executions for startup reconcile; continuing without per-run probe (existing reconcile path may double-dispatch)"
            );
            Vec::new()
        }
    };
    let mut probe_report = if in_flight.is_empty() {
        tracing::debug!("no persisted in-flight executions to probe at startup");
        boss_engine_runtime::run_reconcile::RunReconcileReport::default()
    } else {
        let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
        let report = boss_engine_runtime::run_reconcile::probe_in_flight_runs(
            server_state.cube_client.as_ref(),
            &in_flight,
            now_epoch_s,
        )
        .await;
        tracing::info!(
            in_flight_count = in_flight.len(),
            live = report.live_count,
            dead = report.dead_count,
            unknown = report.unknown_count,
            "engine startup: probed persisted in-flight runs against cube state",
        );
        if report.unknown_count > 0 {
            tracing::warn!(
                unknown = report.unknown_count,
                "startup reconcile produced Unknown verdicts; those work items will NOT be auto-redispatched — operator should investigate"
            );
        }
        report
    };
    // A cube lease cannot prove a historical app-hosted worker dead.
    // Only the durable process probe may authorize orphaning these rows.
    for id in &local_quarantine.protected_execution_ids {
        probe_report.verdicts.insert(
            id.clone(),
            boss_engine_runtime::run_reconcile::RunReconcileVerdict::Unknown,
        );
    }
    for id in &local_quarantine.dead_execution_ids {
        probe_report.verdicts.insert(
            id.clone(),
            boss_engine_runtime::run_reconcile::RunReconcileVerdict::Dead,
        );
    }
    post_bind.mark("in_flight_cube_probe");

    // Union, not just the probe's own verdicts: a tmux-adopted execution was
    // filtered out of `in_flight` above (so it never got a cube-probe
    // verdict at all) but must still never be treated as stale — tmux
    // already proved it alive.
    let mut skip_dispatch_ids: HashSet<String> = probe_report.skip_dispatch_ids().map(|s| s.to_owned()).collect();
    skip_dispatch_ids.extend(tmux_adoption_report.adopted_execution_ids.iter().cloned());

    // Re-adopt still-live leases across the restart. The periodic
    // heartbeat sweep keys off the in-memory live-worker registry, which
    // is empty until each worker re-sends its first post-restart hook;
    // until then a long-running worker's lease could lapse. For every run
    // the cube probe just classified `Live` (lease still bound to our id
    // and not expired), push the expiry forward now so the worker is safe
    // through that gap. Best-effort; never blocks startup.
    if !in_flight.is_empty() {
        let readopted = boss_engine_runtime::cube_lease_heartbeat::reheartbeat_live_runs(
            host_routed_cubes.as_ref(),
            &in_flight,
            &probe_report,
        )
        .await;
        if readopted > 0 {
            tracing::info!(
                readopted,
                "engine startup: re-heartbeated still-live cube leases to survive the restart gap",
            );
        }
    }

    post_bind.mark("lease_reheartbeat");

    // Reap orphans before reconcile dispatch fires. For every Dead
    // verdict the cube probe returned, mark the execution row
    // `orphaned` (terminal) so the subsequent `reconcile_active_dispatch`
    // sees it as a finished predecessor and inherits its
    // `cube_workspace_id` into the new ready row's
    // `preferred_workspace_id`. The orphan reap intentionally does NOT
    // release the cube workspace lease — the workspace may still hold
    // in-flight commits the next worker should resume against.
    //
    // See docs/post-crash-recovery.md for the full flow.
    for (execution_id, verdict) in &probe_report.verdicts {
        match server_state.work_db.reap_startup_dead_execution(execution_id, verdict) {
            Ok(None) => continue,
            Ok(Some(execution)) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    work_item_id = %execution.work_item_id,
                    cube_workspace_id = ?execution.cube_workspace_id,
                    "startup reaper: marked execution orphaned (workspace preserved for re-lease)",
                );
                // App-crash-reconciliation termination path (engine
                // startup reaper): tear down any driver-owned state
                // outside the workspace.
                boss_engine_completion::driver_teardown::teardown_driver_workspace(
                    &server_state.work_db,
                    &execution.id,
                    execution.workspace_path.as_deref().map(std::path::Path::new),
                    boss_engine_completion::driver_teardown::TeardownReason::AppCrashReconcile,
                )
                .await;
            }
            Err(err) => {
                // Already-terminal rows are benign here — a parallel
                // sweep (e.g. heal_ghost_active_chores) may have
                // closed the row first. Anything else is real and
                // worth surfacing.
                tracing::warn!(
                    execution_id,
                    error = %format!("{err:#}"),
                    "startup reaper: skipped orphan reap (likely already terminal)",
                );
            }
        }
    }

    post_bind.mark("orphan_reap");

    // Re-drive pane spawn for Live `running` executions whose lease was
    // just re-adopted but whose pane was never issued (the previous
    // process died between `run_started` and `spawn_requested`). Runs
    // with durable tmux identity can be decided from the adoption pass
    // already above; rows with no durable tmux identity yet (or a
    // transient DB read failure) emit a loud diagnostic instead of
    // guessing. The only retry trigger is app-session registration
    // (`retry_startup_pane_reconcile`); a headless engine never retries
    // these rows, and the app does not answer occupancy.
    server_state
        .reconcile_unspawned_running_panes(
            &tmux_adoption_report.adopted_execution_ids,
            &probe_report.verdicts,
            None,
        )
        .await;

    post_bind.mark("unspawned_pane_reconcile");

    match server_state.work_db.reconcile_active_dispatch(|execution_id| {
        skip_dispatch_ids.contains(execution_id) || local_quarantine.scan_failed
    }) {
        Ok(redispatched) if !redispatched.is_empty() => {
            tracing::info!(
                count = redispatched.len(),
                ids = ?redispatched,
                "reconciled active-dispatch on startup",
            );
        }
        Ok(_) => {
            tracing::debug!("no active-dispatch reconcile needed at startup");
        }
        Err(err) => {
            tracing::error!(?err, "active-dispatch reconcile failed; continuing");
        }
    }

    post_bind.mark("active_dispatch_reconcile");

    // Backfill design_doc_branch / doc_branch for in-review tasks whose PR
    // was detected before engine v1.0.135 (PR #1590). The fix in #1590 made
    // the design detector set the branch when first detecting a PR; tasks
    // already in in_review before that release still have a NULL branch,
    // causing the in-app viewer to fetch the doc from main (404 while the
    // PR is open). Fire-and-forget: spawned as a background task so it
    // never blocks startup; errors are logged and skipped per candidate.
    {
        let work_db_for_backfill = server_state.work_db.clone();
        boss_task_scope::spawn(async move {
            let candidates = match work_db_for_backfill.list_in_review_tasks_for_doc_branch_backfill() {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::warn!(?err, "doc-branch backfill: failed to query candidates; skipping");
                    return;
                }
            };
            if candidates.is_empty() {
                tracing::debug!("doc-branch backfill: no in-review tasks with null doc branch");
                return;
            }
            tracing::info!(
                count = candidates.len(),
                "doc-branch backfill: scanning in-review tasks with null doc branch",
            );
            for candidate in candidates {
                if let Some(ref project_id) = candidate.project_id {
                    boss_engine_runtime::design_detector::on_design_pr_detected(
                        &work_db_for_backfill,
                        &candidate.task_id,
                        &candidate.product_id,
                        project_id,
                        &candidate.pr_url,
                    )
                    .await;
                } else {
                    boss_engine_runtime::design_detector::on_task_doc_pr_detected(
                        &work_db_for_backfill,
                        &candidate.task_id,
                        &candidate.product_id,
                        &candidate.pr_url,
                    )
                    .await;
                }
            }
            tracing::info!("doc-branch backfill: sweep complete");
        });
    }

    // Spawn the database backup loop. Fires immediately on boot (startup
    // snapshot) and then every `backup_interval` (default: 1 hour).
    // Uses SQLite's VACUUM INTO for a crash-safe, WAL-compatible copy.
    // Interval and retention count are configurable via env vars; safe
    // defaults apply when they are not set. In-memory databases (tests)
    // are silently skipped.
    let db_backup_state_root: PathBuf = cfg
        .work
        .db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cfg.work.cwd.clone());
    let _db_backup_handle = boss_engine_runtime::database_backup::spawn_loop(
        server_state.work_db.clone(),
        boss_engine_runtime::database_backup::default_backup_dir(&db_backup_state_root),
        boss_engine_runtime::database_backup::backup_interval(),
        boss_engine_runtime::database_backup::retention_count(),
        // The runtime always exists and reloads settings each pass, including while disabled.
        Some(boss_engine_runtime::database_backup::OffsiteRuntime::from_settings(
            &boss_engine_runtime::settings::SettingsStore::default_path(&db_backup_state_root),
            server_state.metrics.clone(),
        )),
    );

    // Install the auto-populate capability before the merge poller starts,
    // so the first design-PR merge it detects can enqueue a populate. Held
    // in a process-wide OnceLock so the merge-trigger hook —
    // deep in the poller's call chain with only a `&WorkDb` — can spawn the
    // background pass without threading the provider through every signature.
    // It is the same utility-model provider the live-status summarizer uses;
    // a provider that resolves no credential degrades auto-populate to
    // "pointer set, tasks not auto-created" with an attention item.
    boss_engine_runtime::populator::install(boss_engine_runtime::populator::PopulatorConfig {
        utility: server_state.utility_model.clone(),
        max_tasks: boss_engine_runtime::populator::DEFAULT_MAX_TASKS,
        publisher: server_state.publisher.clone(),
    });

    // Spawn the merge-detection poller. Workers can land their PRs
    // long after their Stop event has fired (and lease has been
    // released), so the on-Stop completion path can't catch every
    // merge. The poller fills that gap by periodically asking GitHub
    // about every chore that's currently in_review with a pr_url and
    // promoting the merged ones to `done`. Polling cadence is
    // deliberately conservative — chores rarely sit in review for
    // long, and we don't want to spam `gh` from the engine process.
    // The same loop also drives the Trunk merge-queue observer, on its own
    // cadence tiers — see `merge_poller::spawn_loop`. It stays idle (one
    // local-DB read, zero Trunk requests) until a `trunk_queue` product's
    // merge button records an active merge intent.
    let merge_probe = overrides
        .merge_poll_probe
        .unwrap_or_else(|| Arc::new(CommandMergeProbe::new()));
    let trunk_queue_api: Arc<dyn boss_engine_merge_poller::trunk_queue_poller::TrunkQueueApi> =
        Arc::new(server_state.trunk_client.clone());
    let pr_reconcile_requests = server_state
        .event_bus
        .subscribe(TopicFilter::kind(EventKind::PrReconcileRequested));
    let _merge_handle = spawn_merge_poller(
        server_state.work_db.clone(),
        merge_probe,
        server_state.publisher.clone(),
        boss_engine_merge_poller::LoopServices::builder()
            .cube_client(server_state.cube_client.clone())
            .completion_handler(server_state.completion_handler.clone())
            .trunk_queue_api(trunk_queue_api)
            // Conflict remediation, design-doc pointer maintenance and project
            // population are carried out by the services that own them; the
            // poller reaches them through this host.
            .host(server_state.sweep_host.clone())
            // Full probes go to the active products: the product selected in
            // the app plus any named by dispatch focus. Every other product's
            // PRs are still watched for merge and close.
            .active_products(Arc::new(selected_product::PollerActiveProducts(Arc::downgrade(
                &server_state,
            ))))
            .detection_stall(server_state.merge_detection_stall.clone())
            .build(),
        Duration::from_secs(60),
        server_state.metrics.clone(),
        (server_state.pr_reconciler_kick.clone(), pr_reconcile_requests),
    );
    // An abandoned detection pass reaches the app's health banner as it
    // happens, not on the next poll.
    let _merge_detection_stall_health_handle = server_state.spawn_merge_detection_stall_health_broadcaster();

    // Periodic dead-PID reconciler: detects worker slots whose backing
    // OS process has died (kill-9, crash, OOM) and reaps them so the
    // orphan sweep can redispatch the chore. Runs every 60s and fires
    // immediately on boot. Without this, a kill-9'd worker leaves the
    // pool slot claimed forever and the orphan sweep skips the chore
    // ("already claimed"), leaving it stuck in Doing indefinitely.
    let _dead_pid_sweep_handle = boss_engine_runtime::dead_pid_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        server_state.cube_client.clone(),
        Duration::from_secs(60),
    );

    // Periodic cube-lease heartbeat: refreshes the TTL on every live
    // worker's cube workspace lease so a worker that runs longer than the
    // lease TTL (~30 min) never has its workspace TTL-reclaimed out from
    // under it. Before this, the engine never heartbeated anything, so any
    // long-running worker had its lease expire mid-run — cube flipped the
    // workspace to `free` while a live worker kept editing it, cube and the
    // engine desynced, and the pool collapsed with "phantom-free"
    // workspaces. Keys off the live-worker registry + a PID liveness probe
    // (mirrors the dead-PID sweep): a dead worker is left alone so its lease
    // expires and cube frees the workspace within ~TTL. Cadence is
    // deliberately well under the TTL (default 300 s, overridable via
    // BOSS_CUBE_LEASE_HEARTBEAT_INTERVAL_SECS). Also auto-reaps an execution
    // (same terminal path as `bossctl agents reap`) once its lease has
    // failed to heartbeat 3 consecutive times — proof cube no longer tracks
    // it even when the workspace directory is still on disk (so the
    // lost-workspace sweep never fires) and the pane never registered with
    // the live-worker registry (so the dead-pid sweep never sees it). See
    // `boss_engine_runtime::cube_lease_heartbeat`.
    let _cube_lease_heartbeat_handle = boss_engine_runtime::cube_lease_heartbeat::spawn_loop(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        server_state.execution_coordinator.clone(),
        host_routed_cubes.clone(),
        server_state.dispatch_events.clone(),
        boss_engine_runtime::cube_lease_heartbeat::heartbeat_interval(),
    );

    // Belt-and-braces short-TTL heartbeat for any cube workspace lease
    // currently held by an in-flight conflict-ladder rung-1 attempt — see
    // `boss_engine_runtime::ladder_lease_heartbeat`'s module doc comment. Normally a
    // no-op: rung-1 attempts are mechanical rebases that finish in well
    // under this sweep's interval.
    let _ladder_lease_heartbeat_handle = boss_engine_runtime::ladder_lease_heartbeat::spawn_loop(
        server_state.cube_client.clone(),
        boss_engine_runtime::ladder_lease_heartbeat::DEFAULT_INTERVAL,
    );

    // Periodic pool-claim reconciler: detects worker-pool slots still
    // claimed by an execution that is terminal in the DB and has NO live
    // worker pane, and releases the leaked claim. Every other release
    // path (completion's `release_worker_pane`, the dead-pid / stale-
    // worker / transient-recovery sweeps) keys off a *live* worker, so a
    // claim whose execution terminated without a live pane — a mid-spawn
    // cancel, a `finalize_pr_transition` DB-error early-return, a teardown
    // that dropped the run→slot mapping but not the claim, a
    // `bossctl agents stop` that freed the cube lease but not the claim —
    // is released by nothing and outlives its execution forever. Once all
    // automation slots leak this way, automation dispatch wedges with no
    // self-healing. This sweep walks the pool's OWN claimed slots (not the
    // live-state registry) to close that gap. Runs every 60s and fires on
    // boot so a pool wedged before a restart self-heals without an
    // operator restart.
    let _pool_claim_sweep_handle = boss_engine_runtime::pool_claim_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        boss_engine_runtime::pool_claim_sweep::DEFAULT_INTERVAL,
        server_state.clone(),
    );

    // Periodic terminal-work reconciler: reaps a LIVE worker pane whose
    // bound work item (or its execution) is already terminal — the O'Brien
    // zombie. A worker's normal terminal act is opening its PR, after which
    // the completion path tears it down; but when that teardown never lands
    // (laptop closed, a wedged API call), the worker sits alive holding its
    // slot for days after its task went `done` and its PR merged. Every
    // other sweep skips it: the dead-pid sweep needs a dead PID, the
    // stale-worker sweep only inspects `working` slots, transient-recovery
    // recovers unfinished work, and the pool-claim sweep leaves live-backed
    // claims to the (failed) completion path. This sweep reaps such strands
    // via the same idempotent, run-id-keyed `release_worker_pane` teardown.
    // A pane whose own completion teardown is still running is skipped
    // outright via the shared `teardown_registry` mark (two-pass
    // confirmation on top of that, for anything unmarked), so an active
    // worker is never reaped. Runs every 60s.
    let _terminal_work_sweep_handle = boss_engine_runtime::terminal_work_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        Arc::clone(&server_state) as Arc<dyn boss_engine_runtime::terminal_work_sweep::WorkerReaper>,
        server_state.cube_client.clone(),
        server_state.dispatch_events.clone(),
        server_state.teardown_registry.clone(),
        boss_engine_runtime::terminal_work_sweep::DEFAULT_INTERVAL,
    );

    // Periodic husk-session reconciler: tmux is the physical inventory
    // authority. Each pass shares the adoption classifier: non-terminal
    // sessions re-enter adoption, terminal rows are converged by
    // `worker_readoption`, and only sessions whose token has no DB row become
    // leak candidates. Two-pass confirmation and the per-pass retirement
    // breaker make the destructive final path conservative. Runs every 60s.
    let _husk_pane_sweep_handle = boss_engine_runtime::husk_pane_sweep::spawn_loop(
        Arc::clone(&server_state) as Arc<dyn boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource>,
        server_state.work_db.clone(),
        server_state.dispatch_events.clone(),
        boss_engine_runtime::husk_pane_sweep::DEFAULT_INTERVAL,
    );

    // Periodic lost-workspace reconciler: finalizes non-terminal executions
    // (`running` / `waiting_human` / …) whose recorded LOCAL cube workspace
    // directory has vanished from disk — the 2026-06-14 "waiting_human
    // zombie". A worker's workspace is its cwd for the life of its pane, so a
    // missing directory means the worker is gone; but such a row keeps
    // counting as `is_live()`, which every other sweep skips and the
    // redundant-spawn guard treats as a permanent blocker (it wedged all
    // automations for 17 days). This sweep is DB-driven, so unlike the
    // registry-driven `dead_pid_sweep` it sees zombies left by a PREVIOUS
    // engine instance — clearing them on upgrade/restart with no hand-editing
    // of the DB. Runs every 60s and fires on boot. Host-safe: it only judges
    // executions whose latest run ran on `host_id == 'local'`, so a remote
    // worker is never reaped by a local filesystem probe.
    let _lost_workspace_sweep_handle = boss_engine_runtime::lost_workspace_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.execution_coordinator.clone(),
        server_state.cube_client.clone(),
        server_state.dispatch_events.clone(),
        boss_engine_runtime::lost_workspace_sweep::DEFAULT_INTERVAL,
    );

    // Periodic durable pane/process convergence: the restart-robust companion to
    // `dead_pid_sweep`. That sweep probes the shell pid too, but reads it from
    // the in-memory live-worker registry, which is EMPTY after an engine
    // restart — so an app relaunch that killed live panes AND restarted the
    // engine (an app update) leaves those workers invisible to it. This sweep
    // reads the DB-persisted `work_runs.shell_pid` instead, so a pane killed
    // with its host app is reconciled (and its work resumed) on the next boot,
    // even though the cube lease is still green and the workspace dir survives
    // (which is why the heartbeat auto-reap and lost-workspace sweep both miss
    // it). The inverse scan also finds recent terminal rows whose durable pid
    // is still alive and hands them to the shared re-adopt/reap policy, which
    // is how a hosted pane survives neither a false terminalization nor an
    // explicit stop. Fires immediately on boot, covering startup recovery.
    let _dead_pane_sweep_handle = boss_engine_runtime::dead_pane_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        server_state.clone(),
        server_state.cube_client.clone(),
        boss_engine_runtime::dead_pane_sweep::DEFAULT_INTERVAL,
    );

    let _ended_run_lease_sweep_handle = boss_engine_runtime::workspace_lease_release::spawn_loop(
        server_state.work_db.clone(),
        server_state.cube_client.clone(),
        server_state.live_worker_states.clone(),
        boss_engine_runtime::workspace_lease_release::DEFAULT_INTERVAL,
    );

    // Periodic stranded-`answering` recovery. Every sweep above reconciles
    // `work_executions`; none of them know `work_comments` exists. So an
    // answer-agent execution that dies without a Stop hook is correctly
    // reaped while the comment it was answering stays `answering` forever —
    // showing "Thinking…" in the sidebar, and excluded from both the
    // `[Revise]` banner's count and its candidate query. This sweep is
    // comment-driven and DB-backed, so it clears strandings left by a
    // previous engine process on boot. It also subscribes to
    // `AnswerAgentDied` so a comment clears the instant the answer-agent
    // session ends; the 60s pass remains the backstop for hard pane kills
    // and dropped events.
    let _stranded_answering_sweep_handle = boss_engine_runtime::stranded_answering_sweep::spawn_loop(
        server_state.work_db.clone(),
        boss_engine_runtime::stranded_answering_sweep::DEFAULT_INTERVAL,
        server_state.event_bus.clone(),
    );

    // The execution-side counterpart of the sweep above. That one recovers a
    // COMMENT whose agent is gone; this one completes an EXECUTION whose agent
    // is done — the answer landed (or the thread moved on) but no driver turn
    // boundary ever reached `finalize_answer_agent`, so the run holds a
    // main-pool slot and its cube lease forever. `terminal_work_sweep` cannot
    // see it (an answer agent is never task bound, so it reaps only on
    // execution terminality, which is precisely what never arrives). State-
    // driven, never time-driven, and every completion files an attention item
    // because a lost completion signal is a defect, not a routine reclaim.
    let _answer_agent_completion_sweep_handle = boss_engine_runtime::answer_agent_completion_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.completion_handler.clone(),
        server_state.teardown_registry.clone(),
        boss_engine_runtime::answer_agent_completion_sweep::DEFAULT_INTERVAL,
    );

    // Periodic remote-lease reconciler: the cross-host analogue of the
    // lost-workspace sweep above. `lost_workspace_sweep` deliberately only
    // judges LOCAL runs (a `.exists()` probe is meaningless for a workspace
    // on another machine), so a REMOTE worker that dies without a `Stop`
    // (it launched then crashed — the anaplian failure-mode B — or was
    // killed) leaves its execution wedged `waiting_human` (blocking the
    // redundant-spawn guard so the work item shows "queued" forever) and
    // its cube lease stranding a remote workspace as unreclaimable waste.
    // This sweep probes each active remote run's worker pid over the host's
    // ControlMaster (`kill -0`) and, ONLY on positive evidence of death,
    // orphans the execution and force-releases the leaked lease on the
    // REMOTE cube. DB-driven (clears pre-existing strays on boot) and
    // conservative (a host outage / missing pid never triggers a reap).
    let _remote_lease_reconcile_handle = boss_engine_runtime::remote_lease_reconcile::spawn_loop(
        server_state.execution_coordinator.clone(),
        boss_engine_runtime::remote_lease_reconcile::DEFAULT_INTERVAL,
    );

    // Periodic stale-worker liveness backstop: tmux-hosted workers are
    // classified from driver-originated semantic progress (last event time
    // plus tri-state tool condition) and progress fidelity; tmux itself
    // decides only exact identity and death (`#{window_activity}` and
    // `#{pane_current_command}` are diagnostics, never health vetoes). A
    // quietly stuck but live pane raises an attention item; past the
    // longer DEFAULT_AUTO_REAP_THRESHOLD_SECS it is destructively reaped
    // (after a token-verified recheck immediately before acting); confirmed
    // death remains with the existing death reconcilers. Runs every 60s and
    // fires on boot.
    let stale_worker_terminal_inspector = match server_state.resolve_tmux() {
        Ok(tmux) => {
            let legacy_tmux = boss_tmux::Tmux::for_legacy_label_server(tmux.program().to_path_buf()).ok();
            Some(Arc::new(
                boss_engine_runtime::stale_worker_sweep::TmuxWorkerTerminalInspector::new(
                    server_state.work_db.clone(),
                    tmux,
                    legacy_tmux,
                ),
            )
                as Arc<
                    dyn boss_engine_runtime::stale_worker_sweep::WorkerTerminalInspector,
                >)
        }
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "stale-worker sweep: tmux not resolvable; terminal liveness classification is unavailable",
            );
            None
        }
    };
    let progression_pane_releaser = Arc::new(ServerStatePaneReleaser::default());
    progression_pane_releaser.set_server_state(Arc::downgrade(&server_state));
    let _progression_timeout_handle = boss_engine_runtime::progression_timeout_sweep::spawn_loop(
        boss_engine_runtime::progression_timeout_sweep::ProgressionTimeoutSweep::builder()
            .work_db(server_state.work_db.clone())
            .live_states(server_state.live_worker_states.clone())
            .coordinator(server_state.execution_coordinator.clone())
            .pane_releaser(progression_pane_releaser)
            .hold_registry(server_state.hold_registry.clone())
            .dispatch_events(server_state.dispatch_events.clone())
            .viewers(server_state.clone())
            .build(),
    );

    let _stale_worker_sweep_handle = boss_engine_runtime::stale_worker_sweep::spawn_loop(
        boss_engine_runtime::stale_worker_sweep::StaleWorkerSweepDeps {
            work_db: server_state.work_db.clone(),
            live_states: server_state.live_worker_states.clone(),
            terminal_inspector: stale_worker_terminal_inspector,
            coordinator: server_state.execution_coordinator.clone(),
            dispatch_events: server_state.dispatch_events.clone(),
            // Reap via the same `release_worker_pane` teardown as `bossctl
            // agents stop` so a reconcile-cancel kills the worker's
            // process tree before its slot/lease is freed.
            reaper: server_state.clone() as Arc<dyn boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper>,
            broadcaster: server_state.clone(),
            hold_registry: server_state.hold_registry.clone(),
            cube_client: server_state.cube_client.clone(),
        },
        Duration::from_secs(60),
        boss_engine_runtime::stale_worker_sweep::DEFAULT_STALE_THRESHOLD_SECS,
        boss_engine_runtime::stale_worker_sweep::DEFAULT_AUTO_REAP_THRESHOLD_SECS,
    );

    // Runtime envelope watchdog: signals (does NOT interrupt) a live
    // execution whose wall-clock has blown past the duration envelope its
    // effort class implies — the safety net beneath the planner
    // decomposition gate and the design-brief sizing contract for
    // under-decomposed rows that slip past both. Files one operator-visible
    // `envelope_overrun` attention item per execution and logs an
    // `envelope-calibration` line for tuning. Per-effort thresholds are
    // configurable via `BOSS_ENVELOPE_{TRIVIAL,SMALL,MEDIUM,LARGE}_SECS`.
    // Runs every 60s and fires on boot.
    let _envelope_watch_handle = boss_engine_runtime::envelope_watch::spawn_loop(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        boss_engine_runtime::envelope_watch::EnvelopeThresholds::from_env(|k| std::env::var_os(k)),
        Duration::from_secs(60),
    );

    // Timer-wheel fast path for the envelope watchdog (event-bus design doc,
    // Phase 3): schedules a per-execution deadline for each live `Working`
    // slot, re-reconciling on a floor interval so slots that start working
    // after the initial pass still get one, and re-checks a slot as soon as
    // its `Timer{deadline_id}` fires, instead of waiting out the sweep's
    // next 60s tick. The sweep above stays as the untouched backstop — this
    // is a latency win, not a replacement. The bus lives on `ServerState`
    // from construction; the wheel's background task needs a live Tokio
    // runtime (many unit tests construct `ServerState` outside one), so it
    // is initialized here via `get_or_init`, the first point in `serve`
    // that's guaranteed to be inside one.
    let envelope_watch_event_bus = server_state.event_bus.clone();
    let envelope_watch_timer_wheel = server_state
        .timer_wheel
        .get_or_init(|| Arc::new(boss_timer_wheel::TimerWheel::spawn(envelope_watch_event_bus.clone())))
        .clone();
    let _envelope_watch_timer_handle = boss_engine_runtime::envelope_watch::spawn_timer_subscriber(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        envelope_watch_timer_wheel,
        envelope_watch_event_bus,
        boss_engine_runtime::envelope_watch::EnvelopeThresholds::from_env(|k| std::env::var_os(k)),
        boss_engine_runtime::envelope_watch::DEFAULT_RECONCILE_INTERVAL,
    );

    // Runaway-run budget alarm: signals (never stops) once per execution when a
    // live run passes 25M tokens or 150 rounds, read from the tailed cost
    // snapshot. Gated by `run_budget_alarm` (default on). Runs every 60s.
    let _run_budget_watch_handle = boss_engine_runtime::run_budget_watch::spawn_loop(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        server_state.feature_flags.clone(),
        boss_engine_runtime::run_budget_watch::RunBudgetThresholds::default(),
        Duration::from_secs(60),
    );

    // Periodic spawn-ack sweep: detects worker slots whose pane came up
    // but never produced a driver-originated signal (the 2026-07-30
    // login-shell class). Distinct from `mark_stalled_spawns`, which only
    // ever promotes a slot that DOES have a pid. A pid-less `Spawning`
    // slot is a tmux-invariant violation (spawn_flow refuses to register
    // one) and is logged, not reaped as a timeout. Runs every 60s and
    // fires on boot.
    let _spawn_ack_sweep_handle = boss_engine_runtime::spawn_ack_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        server_state.clone() as Arc<dyn boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper>,
        server_state.spawn_health.clone(),
        server_state.cube_client.clone(),
        Duration::from_secs(60),
        boss_engine_live_worker_state::DRIVER_START_GRACE_SECS,
    );

    // Periodic Boss-owned Codex home reclaim: deletes recorded per-run
    // CODEX_HOME trees for terminal executions past the retention window
    // (and a total-bytes backstop). Operates only on paths stored in
    // driver_runtime_state — never scans ~/.codex or cwd under cube
    // workspaces. Live (non-terminal) executions are never touched.
    // Spawned before the execution-row prune so a reclaim pass can see
    // DB pointers that prune would otherwise remove (the prune path also
    // reclaims homes that lose their last pointer; see execution_retention).
    let _codex_home_retention_sweep_handle = boss_engine_runtime::codex_home_retention_sweep::spawn_loop(
        server_state.work_db.clone(),
        boss_engine_runtime::codex_home_retention_sweep::DEFAULT_INTERVAL,
    );

    // Periodic grok-home retention sweep: mirrors the Codex-home sweep
    // immediately above, reclaiming Boss-owned per-run Grok run containers
    // (`grok-home/` + `process-home/`) past retention policy. Operates
    // only on paths stored in driver_runtime_state — never scans ~/.grok
    // or cwd under cube workspaces. Live (non-terminal) executions are
    // never touched.
    let _grok_home_retention_sweep_handle = boss_engine_runtime::grok_home_retention_sweep::spawn_loop(
        server_state.work_db.clone(),
        boss_engine_runtime::grok_home_retention_sweep::DEFAULT_INTERVAL,
    );

    // Periodic agy-home retention sweep: mirrors the Grok-home sweep
    // immediately above, reclaiming Boss-owned per-run Antigravity run
    // containers (`process-home/` + `control/` + `rules-root/`) past
    // retention policy. Each home carries a SQLite conversation DB and a
    // `brain/` tree, so unreclaimed homes are a disk-exhaustion risk.
    // Operates only on paths stored in driver_runtime_state — never scans
    // ~/.gemini or cwd under cube workspaces. Live (non-terminal)
    // executions are never touched.
    let _agy_home_retention_sweep_handle = boss_engine_runtime::agy_home_retention_sweep::spawn_loop(
        server_state.work_db.clone(),
        boss_engine_runtime::agy_home_retention_sweep::DEFAULT_INTERVAL,
    );

    // The evidence surface: a loopback HTTP gallery for screenshots workers
    // attached with `boss attach`, and the link a reviewer clicks from a
    // GitHub PR. Bind failure is logged and the engine carries on — see
    // `attachment_server::spawn`.
    let _attachment_server_handle = boss_engine_runtime::attachment_server::spawn(
        server_state.work_db.clone(),
        server_state.attachment_store.clone(),
        server_state.evidence_port.clone(),
    )
    .await;

    post_bind.mark("background_loops_and_attachment_server");

    // Periodic evidence retention: reclaims stored screenshots past the age
    // window and the total-bytes backstop, and collects blobs no row
    // references. Live executions' evidence is never touched.
    let _attachment_retention_sweep_handle = boss_engine_runtime::attachment_retention_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.attachment_store.clone(),
        boss_engine_runtime::attachment_retention_sweep::DEFAULT_INTERVAL,
    );

    // Periodic execution-retention sweep: prunes terminal `work_executions`
    // rows (abandoned/failed/orphaned/cancelled) past the retention bound,
    // keeping a per-work-item diagnostics floor of recent failures. Bounds
    // the "Failed (retrying)" backlog a `redundant_spawn` storm leaves
    // behind (2,087 rows in one incident night) so it never drags down
    // queries over `work_executions` (and, transitively, the Automations
    // pane's run history). Fires on boot, so the first pass after this
    // ships also performs the one-time cleanup of any pre-existing
    // backlog. Each pass reclaims policy-eligible Codex homes first, then
    // prunes rows (and any homes that lose their last DB pointer). See
    // `boss_work_db::execution_retention` for the full policy.
    let _execution_retention_sweep_handle = boss_engine_runtime::execution_retention_sweep::spawn_loop(
        server_state.work_db.clone(),
        boss_engine_runtime::execution_retention_sweep::DEFAULT_INTERVAL,
    );

    // Periodic proposal-expiry sweep: expires undecided (`proposed`)
    // `effort_escalation` / `blocked` worker proposals whose owning
    // execution has reached a terminal status — their sole effect (a
    // worker-signal attention + auto-nudge pause on the live run) is
    // meaningless once the run is over. `followup_task` is never touched —
    // its pending proposals outlive their execution by design. See
    // `boss_work_db::WorkDb::expire_stale_in_flight_proposals` and
    // implementation task 6 of the worker-proposal-api design.
    let _proposal_expiry_sweep_handle = boss_engine_runtime::proposal_expiry_sweep::spawn_loop(
        server_state.work_db.clone(),
        boss_engine_runtime::proposal_expiry_sweep::DEFAULT_INTERVAL,
    );

    // Durable recovery for accepted `run_done` declarations whose finalize
    // never reached a terminal write (DB failure, inconclusive GitHub answer,
    // engine restart mid-retry), plus retained `no-changes-needed` writes.
    // See `boss_engine_runtime::run_done_finalize_sweep`.
    let _run_done_finalize_sweep_handle = boss_engine_runtime::run_done_finalize_sweep::spawn_loop(
        server_state.completion_handler.clone(),
        boss_engine_runtime::run_done_finalize_sweep::DEFAULT_INTERVAL,
    );

    // Bridges every committed work-item change (dependency, dispatch,
    // revision-settle, review-verdict application) to `work_invalidated`
    // pushes. See `boss_engine_runtime::board_notification_bridge`.
    let _board_notification_bridge = boss_engine_runtime::board_notification_bridge::spawn_notifications(
        server_state.event_bus.clone(),
        server_state.publisher.clone(),
    );

    // Asynchronous review-verdict application: a supervisor submission
    // stays `proposed` so GitHub probes and remediation task creation do
    // not block the worker socket. This sweep is the crash-recovery path;
    // `app::proposals` also applies immediately after a fresh submit.
    let _review_verdict_apply_sweep_handle = boss_engine_runtime::review_verdict_apply_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        boss_engine_runtime::review_verdict_apply_sweep::DEFAULT_INTERVAL,
    );

    // Periodic attention-reconcile sweep: lowers failure signals whose
    // condition is demonstrably over — open attention items whose declared
    // clearing evidence has arrived, and stale `tasks.dispatch_failed_*`
    // stamps (the card's red "Failed to start — …" banner) on work items
    // that have since started a run. Every rule requires the evidence to
    // postdate the signal, so an item that is still genuinely broken keeps
    // showing. See `boss_engine_runtime::attention_lifecycle` for the per-kind rules and
    // `WorkDb::reconcile_stale_attention_signals` for the queries. This is a
    // backstop for the inline resolves on the producer paths, not a
    // replacement for them.
    let _attention_reconcile_sweep_handle = boss_engine_runtime::attention_reconcile_sweep::spawn_loop(
        server_state.work_db.clone(),
        boss_engine_runtime::attention_reconcile_sweep::DEFAULT_INTERVAL,
    );

    // Periodic syspolicyd CPU monitor: detects when macOS's `syspolicyd`
    // daemon wedges in a ~100% CPU spin. While it is stuck it stops
    // servicing code-signing assessments, so every `dlopen` of a
    // signature-checked dylib blocks and ALL Bazel servers hang at JVM
    // startup — a silent, machine-wide build outage that looks like
    // "Bazel is broken" (issue #965). The monitor flips a shared flag
    // once saturation is sustained; `build_engine_health_report` reads it
    // to raise a banner naming the cause and the `sudo kill -9 <pid>`
    // remedy. Detection only — the engine cannot safely kill the daemon
    // unattended (SIP blocks `launchctl kickstart`).
    let _syspolicyd_monitor_handle = boss_engine_runtime::syspolicyd_monitor::spawn_loop(
        server_state.syspolicyd_health.clone(),
        boss_engine_runtime::syspolicyd_monitor::DEFAULT_SAMPLE_INTERVAL,
    );

    // Periodic transient-recovery reconciler: detects workers wedged by
    // a transient Claude API error (the interactive `claude` session
    // printed the error, ended its turn, and sits Idle while the chore
    // is unfinished) and auto-resumes them in a new execution on any free
    // workspace, carrying over the stalled run's preserved work, with
    // bounded retries + backoff, escalating non-retryable / cap-reached
    // failures for human attention. Runs every 60s and fires on boot;
    // also subscribes to `TransientErrorIdle` (published by
    // `events_socket.rs`'s hook-ingress path on a `Stop` hook whose
    // transcript trails an API error) so a stalled worker gets nudged
    // the moment the hook fires instead of waiting for the next tick —
    // the 60s sweep remains the backstop for any dropped event.
    let transient_error_idle = server_state
        .event_bus
        .subscribe(TopicFilter::kind(EventKind::TransientErrorIdle));
    let _transient_recovery_handle = boss_engine_runtime::transient_recovery::spawn_loop(
        server_state.work_db.clone(),
        server_state.live_worker_states.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        boss_engine_runtime::transient_recovery::RecoveryWorkers {
            nudger: Arc::clone(&server_state) as Arc<dyn boss_engine_runtime::transient_recovery::WorkerNudger>,
            reaper: Arc::clone(&server_state)
                as Arc<dyn boss_engine_runtime::transient_recovery::TransientRecoveryReaper>,
            cube_client: server_state.cube_client.clone(),
            host_adapters: server_state.execution_coordinator.host_adapter_provider(),
        },
        boss_engine_runtime::transient_recovery::DEFAULT_INTERVAL,
        transient_error_idle,
    );

    // Periodic PR-recovery sweeps (abandoned pushed branches with no PR;
    // rows bound to a PR their own branch did not open). Both fire on boot;
    // see `pr_recovery_sweeps` and the two sweep modules.
    let (_abandoned_branch_pr_sweep_handle, _pr_binding_repair_sweep_handle) =
        pr_recovery_sweeps::spawn_pr_recovery_sweeps(&server_state);

    // One-shot cleanup of the per-execution bookmarks earlier engines left in
    // the shared jj stores. It starts a minute after boot, never delays
    // dispatch, and ends once every store is clean.
    let _legacy_store_cleanup_handle = boss_engine_runtime::legacy_store_cleanup::spawn_loop(
        server_state.work_db.clone(),
        server_state.execution_coordinator.host_adapter_provider(),
    );

    // Engine-restart reattach (distributed-execution PR4): a remote
    // worker is launched detached and survives the engine restarting,
    // but the reverse events-socket forward carrying its hook stream
    // died with the previous engine's ControlMaster. Re-establish a
    // forward for every active remote run so the still-running worker's
    // events — and its eventual Stop / PR-URL completion — reach this
    // engine again; the first hook over the restored forward re-acquires
    // the worker's live-status slot in `dispatch_live_worker_state`.
    // One-shot, spawned in the background so an unreachable host cannot
    // block startup; per-run failures are logged and re-tried on a later
    // dispatch / `hosts probe`.
    {
        let coordinator = server_state.execution_coordinator.clone();
        // The socket this engine bound, not a fresh `$BOSS_EVENTS_SOCKET`
        // read — a restored reverse forward must terminate at *this* engine.
        let engine_socket = boss_engine_runtime::runner::bound_events_socket_path(&cfg)
            .display()
            .to_string();
        boss_task_scope::spawn(async move {
            coordinator.reattach_remote_runs(&engine_socket).await;
        });
    }

    // Periodic orphan-active reconciler: re-dispatches `active` work
    // items that have no live execution (the post-crash "stuck-in-Doing"
    // fix). Runs every 60s and fires immediately on boot so items left
    // orphaned by the previous crash are recovered without waiting for
    // the first interval.
    let _orphan_sweep_handle = boss_engine_runtime::orphan_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        server_state.clone(),
        Duration::from_secs(60),
    );

    // Event-driven fast path for the same reconciler: on `ExecutionTerminal`
    // redispatch the terminated execution's work item immediately if it is
    // now orphaned, instead of waiting up to 60s for the sweep above. The
    // periodic sweep stays as the unconditional backstop for whatever the
    // best-effort bus drops.
    let _orphan_sweep_event_handle = boss_engine_runtime::orphan_sweep::spawn_event_subscriber(
        server_state.work_db.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        server_state.clone(),
        server_state.event_bus.clone(),
    );

    // Fast path for a review-guide attempt that admission just superseded:
    // cancel_execution_in_tx records Cancelled but does not reap the pane.
    // Stop the cancelled worker immediately; terminal_work_sweep is the backstop.
    let cancelled_guide_completion = server_state.completion_handler.clone();
    let _cancelled_guide_stop_handle =
        boss_engine_completion::review_guide_capture::spawn_cancelled_review_guide_worker_stopper(
            server_state.work_db.clone(),
            server_state.event_bus.clone(),
            Arc::new(move |execution_id| {
                let handler = cancelled_guide_completion.clone();
                Box::pin(async move {
                    handler.force_release(&execution_id).await;
                })
            }),
        );

    // Periodic dispatch-failure recovery reconciler: the pre-spawn
    // sibling of the orphan-active sweep above. Re-enqueues work items
    // the engine bounced to Backlog after a pre-spawn dispatch failure
    // (cube repo ensure, workspace lease, host selection, ...) exhausted
    // its immediate retries, once `DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS`
    // has passed, so a transient outage doesn't require a human to
    // manually restart it. Runs every 60s and fires immediately on boot.
    let _dispatch_failure_recovery_sweep_handle = boss_engine_runtime::dispatch_failure_recovery_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        Duration::from_secs(60),
    );

    // Periodic recheck of items held by a cube positioning refusal: probes the
    // live PR state read-only and lowers the hold (attention included) once cube
    // would accept positioning again, so the item restarts without a manual launch.
    let _positioning_refusal_recheck_handle = boss_engine_runtime::positioning_refusal_recheck_sweep::spawn_loop(
        server_state.work_db.clone(),
        server_state.execution_coordinator.clone(),
        Arc::new(GhPrStateChecker),
        Duration::from_secs(300),
    );

    // Periodic pr_review dead-review recovery sweep: a `pr_review`
    // execution that dies (host failure, cube-lease reap, crash) without
    // ever finalizing leaves its PR silently unreviewed — the producing
    // task stays `active` with no live execution, but the generic
    // orphan-active sweep above deliberately excludes these items (see
    // `list_orphan_active_candidates`'s doc comment) because it has no
    // notion of `pr_review` as an execution kind and would wrongly spawn a
    // fresh implementer instead of re-running the reviewer. This sweep
    // owns that recovery exclusively. Runs every 60s and fires
    // immediately on boot, same cadence as the orphan sweep.
    let _pr_review_recovery_handle = boss_engine_runtime::pr_review_recovery::spawn_loop(
        server_state.work_db.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        Duration::from_secs(60),
    );

    // Periodic host-reconcile sweep: drains non-terminal executions off
    // hosts that have gone offline (operator `bossctl hosts disable`, the
    // dispatch-health circuit breaker, or `remove_host`). Disabling a host
    // otherwise only stops FUTURE dispatches to it — anything already routed
    // there stays stuck (queued / leased / run-started / heartbeat-erroring)
    // with no re-route, as the 2026-07-03 anaplian incident showed. This
    // sweep terminalizes each bound execution (same terminal path as
    // `bossctl agents reap`), best-effort releases its cube lease, and kicks
    // the scheduler so the orphan-active sweep re-dispatches the freed work
    // item to a still-eligible host. Runs every 60s and fires on boot so a
    // host disabled while the engine was down is drained at startup; it also
    // subscribes to `Event::HostDisabled` so an operator disable (or the
    // dispatch-health circuit breaker tripping) is drained immediately
    // instead of waiting for the next tick, with the periodic sweep as the
    // backstop for a dropped/missed event.
    let host_disabled_events = server_state
        .event_bus
        .subscribe(TopicFilter::kind(EventKind::HostDisabled));
    let _host_reconcile_handle = boss_engine_runtime::host_reconcile::spawn_loop(
        server_state.work_db.clone(),
        server_state.cube_client.clone(),
        server_state.execution_coordinator.clone(),
        server_state.dispatch_events.clone(),
        boss_engine_runtime::host_reconcile::DEFAULT_INTERVAL,
        host_disabled_events,
    );

    // External-tracker reconciler: periodically pulls upstream issue state
    // into Boss's work-item taxonomy. Default cadence: 120 s (2 min) per
    // the design doc's §"Cadence" rationale (Design Q5). Fires immediately
    // on spawn so any drift accumulated while the engine was offline is
    // reconciled at boot without waiting for the first interval.
    let _external_tracker_handle = boss_engine_runtime::external_tracker::reconcile::spawn_loop(
        server_state.work_db.clone(),
        server_state.tracker_registry.clone(),
        Duration::from_secs(120),
        server_state.metrics.clone(),
        server_state.clone(),
        server_state.tracker_credential_resolver.clone(),
    );

    // GitHub OAuth auth-state forwarder: restores any persisted token at boot,
    // then watches the controller's state machine and (a) pushes every
    // transition on the `github.auth` topic and (b) runs the org/SSO probe on
    // each freshly-Authorized state. See the OAuth device-flow design §3/§7.
    let _github_auth_handle = spawn_github_auth_forwarder(server_state.clone());

    // Dependency-unblock safety-net sweeper: periodically re-evaluates
    // every dependency-blocked work item and unblocks any whose gating
    // prerequisites have all reached a satisfied status. The primary
    // unblock path is event-driven (cascade inside the prereq-done
    // transaction), but that path can silently skip a row if the item's
    // last_status_actor was reset between the auto-block and the prereq
    // landing, or if the engine was offline at transition time. The
    // sweeper recovers those cases within one interval (≤30 s).
    // See dep_unblock_sweep.rs for the full incident trace.
    let coord_for_dep_unblock = server_state.execution_coordinator.clone();
    let _dep_unblock_handle = boss_engine_runtime::dep_unblock_sweep::spawn_loop(
        server_state.work_db.clone(),
        Duration::from_secs(boss_engine_runtime::dep_unblock_sweep::DEP_UNBLOCK_SWEEP_INTERVAL_SECS),
        server_state.metrics.clone(),
        Arc::new(move || coord_for_dep_unblock.kick()),
    );

    // Project-postmortem sweeper: when a project's implementation work
    // (project_task/design/investigation, excluding the postmortem kind
    // itself) completes, auto-schedule a `design_postmortem` task that
    // reviews the PRs merged since the last postmortem against the design
    // doc. Signal-driven and idempotent per completed wave — see
    // project_postmortem_sweep.rs for the full design.
    // Gated by the `project_postmortem_sweep` flag (default ON, re-checked
    // every pass) so the sweep — which autonomously creates dispatchable
    // work — can be killed without a rebuild or restart; see incident
    // postmortem-archived-fanout-2026-07-20.
    let coord_for_postmortem = server_state.execution_coordinator.clone();
    let _project_postmortem_handle = boss_engine_runtime::project_postmortem_sweep::spawn_loop(
        server_state.work_db.clone(),
        Duration::from_secs(boss_engine_runtime::project_postmortem_sweep::PROJECT_POSTMORTEM_SWEEP_INTERVAL_SECS),
        Arc::new(move || coord_for_postmortem.kick()),
        server_state.feature_flags.clone(),
    );

    // Progression sweep (task-persistence-parking-and-autonomous-progression.md,
    // section 2.2): queue an administrative `progression` run for every
    // non-parked work item that is stuck with nothing working it. Publishes the
    // limits the `progression_candidates` view reads at spawn, whatever the
    // flag says, so the stuck report and `bossctl dispatch diagnose` apply this
    // engine's numbers; minting is gated by the `progression_agents` flag
    // (default off), re-checked every pass.
    let coord_for_progression = server_state.execution_coordinator.clone();
    let _progression_sweep_handle = boss_engine_runtime::progression_sweep::spawn_loop(
        server_state.work_db.clone(),
        cfg.work.progression,
        Arc::new(move || coord_for_progression.kick()),
        server_state.feature_flags.clone(),
        server_state.progression_launch_backoff.clone(),
    );
    let _progression_backoff_health_handle = server_state.spawn_progression_backoff_health_broadcaster();

    // Automation scheduler (maintenance-tasks.md, Maint task 5): each tick,
    // for every enabled `schedule` automation that is due, compute its
    // cron/timezone occurrence, enforce the open-task gate, apply catch-up /
    // skip-if-imminent, and write the decision to `automation_runs`. Fires
    // immediately on boot so a daily occurrence elapsed while the engine was
    // down is caught up without waiting a full interval. With zero automations
    // configured the loop is inert.
    //
    // Maint task 6: the fire seam now dispatches a real `automation_triage`
    // work_execution via `EngineTriageDispatcher` (creates the execution row
    // bound to the automation and kicks the coordinator's drain). The existing
    // `dispatch_not_before` / `pre_start_failure_count` machinery retries a
    // transient pre-start failure transparently; the completion handler's
    // outcome detector finalises the run once the worker reaches a decision.
    //
    // The global automation pause is checked in two places, and both are
    // required. The dispatcher's check refuses to start a triage pass; the
    // scheduler loop's check stops it evaluating occurrences at all. With only
    // the former, a pause left the loop running the full per-occurrence ladder
    // and writing an `automation_runs` upsert for every due automation once a
    // second, for the entire pause, because a held occurrence's `next_due_at`
    // never advances out of the past.
    let coord_for_automation_triage = server_state.execution_coordinator.clone();
    let coord_for_automation_pause_check = server_state.execution_coordinator.clone();
    let coord_for_scheduler_pause_check = server_state.execution_coordinator.clone();
    let automation_triage_dispatcher: Arc<dyn boss_engine_runtime::automation_scheduler::TriageDispatcher> =
        Arc::new(boss_engine_runtime::automation_triage::EngineTriageDispatcher::new(
            server_state.work_db.clone(),
            Arc::new(move || coord_for_automation_triage.kick()),
            Arc::new(move || coord_for_automation_pause_check.is_automation_paused()),
        ));
    // Timer-wheel private to the automation scheduler: the scheduler
    // schedules its own next-wake deadline here, so a `Timer{deadline_id}`
    // event on `server_state.event_bus` is what wakes it. `TimerWheel::spawn`
    // requires a running Tokio reactor, so it is constructed here (in
    // `serve`'s async context) rather than in `ServerState::new`, which many
    // synchronous unit tests call directly. A future `Timer`-driven consumer
    // (e.g. `envelope_watch`) needs either its own wheel spawned the same way
    // or a refactor of `ServerState::new` to defer wheel construction until
    // first async use.
    let automation_scheduler_timer_wheel =
        Arc::new(boss_timer_wheel::TimerWheel::spawn(server_state.event_bus.clone()));
    let _automation_scheduler_handle = boss_engine_runtime::automation_scheduler::spawn_loop(
        server_state.work_db.clone(),
        automation_triage_dispatcher,
        server_state.event_bus.subscribe(boss_event_bus::TopicFilter::kinds([
            boss_event_bus::EventKind::AutomationMutation,
            boss_event_bus::EventKind::Timer,
        ])),
        Arc::new(move || coord_for_scheduler_pause_check.is_automation_paused()),
        automation_scheduler_timer_wheel,
    );

    // Scheduler heartbeat: periodic `kick()` so a ready row stranded
    // by a dropped wakeup (the `status_transition` → `request_recorded`
    // stall class — see `exec_18af3ba5259d32a8_12`, 2026-05-13) is
    // picked up within one interval instead of waiting for the 90s
    // orphan-active reconciler. Logs a `warn!` when a stranded row is
    // observed so an operator notices the dropped wakeup on the first
    // occurrence rather than only inferring it from the redispatch
    // event. PR #429's reconciler remains the safety net for execution
    // rows whose worker has died — the heartbeat only re-kicks the
    // scheduler, it does not abandon or insert rows.
    let _scheduler_heartbeat_handle = server_state
        .execution_coordinator
        .spawn_scheduler_heartbeat(Duration::from_secs(15));
    // Ask about parked spoke leases and spawns from persisted state at boot,
    // without waiting on the heartbeat's startup stagger. Later passes ride
    // the heartbeat via `spawn_in_doubt_reconcile` (single-flight).
    server_state.execution_coordinator.spawn_in_doubt_reconcile();

    // DispatchReady bus subscriber — no-op (returns `None`, spawns nothing)
    // unless `BOSS_ENABLE_DISPATCH_READY_BUS` is on. When it is, this is
    // what re-enters the kick/drain double-latch for a `kick()` that routed
    // through the bus instead of latching directly; the heartbeat above
    // stays the backstop either way. See
    // `ExecutionCoordinator::spawn_dispatch_ready_subscriber`.
    let _dispatch_ready_subscriber_handle = server_state.execution_coordinator.spawn_dispatch_ready_subscriber();

    // Pause-state → engine-health push. Keyed to the coordinator's
    // pause/resume *transition*, so the app's banner tracks a pause
    // whatever set it — `bossctl dispatch pause`, the app's own toggle, the
    // spawn-capability circuit breaker, or any future programmatic pauser.
    // See `ServerState::spawn_pause_state_health_broadcaster` for why this
    // must not live in the individual pausers.
    let _pause_state_health_handle = server_state.spawn_pause_state_health_broadcaster();
    // Same seam for pre-start spawn-failure streak alerts: raise, in-place
    // update and resolve each push a fresh health snapshot to the app.
    let _spawn_streak_health_handle = server_state.spawn_spawn_streak_health_broadcaster();
    // And for the global dispatch outage: start, end and the per-minute
    // refresh of its relative times.
    // The outage record is in memory only, so an engine restarted mid-outage
    // (an auto-update relaunch, say) restores it from the dispatch event
    // stream first: the original start time and counters then survive until
    // a new dispatch actually claims a host.
    {
        let root = server_state.dispatch_event_root.clone();
        let replay = tokio::task::spawn_blocking(move || {
            boss_dispatch_reader::read_current(&root)
                .map(|read| boss_execution_contracts::replay_outage_events(&read.events))
        })
        .await;
        match replay {
            Ok(Ok(replay)) => {
                if let Some(active) = replay.active {
                    tracing::warn!(
                        started_epoch_s = active.started_epoch_s,
                        refused_attempts = active.refused_attempts,
                        "dispatch outage was in progress when the engine stopped; restoring it",
                    );
                    server_state
                        .execution_coordinator
                        .dispatch_outage()
                        .restore(active, replay.refused_work_items);
                }
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %format!("{err:#}"), "could not read the dispatch event stream to restore an in-progress dispatch outage");
            }
            Err(err) => {
                tracing::warn!(error = %err, "dispatch outage restore task failed");
            }
        }
    }
    let _dispatch_outage_health_handle = server_state.spawn_dispatch_outage_health_broadcaster();
    if _dispatch_ready_subscriber_handle.is_some() {
        // Boot-time sanity check that the bus injected via `set_event_bus`
        // in `app.rs` is the same one the subscriber just attached to —
        // `server_state.execution_coordinator.event_bus()` is the seam a
        // future producer outside the coordinator reaches this bus through.
        tracing::debug!(
            subscriber_count = server_state.execution_coordinator.event_bus().subscriber_count(),
            "dispatch_ready bus subscriber attached",
        );
    }

    // Watch in-flight dispatch timelines for stalled stages and emit
    // a `stage_stalled` event when one sits past the threshold
    // without progressing.
    //
    // Per-stage overrides: the early dispatch handoffs (worker
    // claim → cube repo ensure → cube workspace lease) should
    // never sit for more than ~30s in healthy operation, so flag
    // them faster than the 120s default. The 2026-05-12 cube-lease
    // hang spent 46s in `worker_claimed` with no event firing
    // because the global threshold hadn't elapsed; a 30s override
    // catches it on the first sweep after the wedge.
    let stage_thresholds = boss_dispatch_reader::StageThresholds::new(Duration::from_secs(120))
        .with_override("worker_claimed", Duration::from_secs(30))
        // host_selected is a pure in-process step; flag it fast so a hang
        // before even reaching cube is caught on the first sweep.
        .with_override("host_selected", Duration::from_secs(30))
        // cube_repo_ensure_attempted wraps a cube subprocess bounded by
        // CUBE_REPO_ENSURE_TIMEOUT (60s). Match that bound so the watchdog
        // fires as soon as the subprocess timeout would have elapsed.
        .with_override("cube_repo_ensure_attempted", Duration::from_secs(60))
        .with_override("cube_repo_ensured", Duration::from_secs(60))
        .with_override("cube_workspace_lease_attempted", Duration::from_secs(30));

    // Shared, incrementally-maintained view of every live dispatch timeline,
    // used by both stall sweeps below. It reads `dispatch-events/current.jsonl`
    // once and then tails only what is appended, which is what keeps their
    // per-pass cost flat as dispatch history grows — see `dispatch_reader`'s
    // `index` module for the profile that motivated it. Read-only; never
    // modifies dispatcher behavior. Eviction horizon is the larger of the
    // widest per-stage threshold above and `STATE_EVICTION_HORIZON`, so
    // memory is bounded by accumulated stalls within that window rather than
    // by all never-terminated history — see `TimelineIndex::with_eviction_horizon_ms`.
    let dispatch_timeline_index = boss_dispatch_reader::SharedTimelineIndex::with_eviction_horizon_ms(
        server_state.dispatch_event_root.clone(),
        stage_thresholds
            .max_ms()
            .max(boss_engine_runtime::dispatch_stall_escalation::STATE_EVICTION_HORIZON.as_millis()),
    );
    let _stage_stalled_handle = boss_dispatch_reader::spawn_stage_stalled_detector(
        dispatch_timeline_index.clone(),
        server_state.dispatch_events.clone(),
        stage_thresholds,
        Duration::from_secs(15),
    );

    // Persistent-stall escalation: on a slower cadence than the detector
    // above, re-check the same timelines for stages stuck past a much larger
    // threshold and file a durable `dispatch_stage_stalled` attention item —
    // the `stage_stalled` event above is write-only telemetry with nothing
    // surfacing it to an operator. Shares the index with the detector, so the
    // dispatch stream is tailed once per pass rather than once per sweep.
    // See `dispatch_stall_escalation.rs`.
    let _dispatch_stall_escalation_handle = boss_engine_runtime::dispatch_stall_escalation::spawn_loop(
        dispatch_timeline_index,
        server_state.work_db.clone(),
        boss_engine_runtime::dispatch_stall_escalation::PERSISTENT_STALL_THRESHOLD,
        boss_engine_runtime::dispatch_stall_escalation::DEFAULT_INTERVAL,
    );

    // Periodic metrics flush — snapshots the in-memory counter /
    // gauge registry into `state.db` every 30s so monotonic totals
    // survive engine restarts (see
    // `tools/boss/docs/designs/engine-counter-metrics-framework.md`
    // §"Persistence: state.db table"). The graceful-shutdown branch
    // below runs one final flush before returning so the last 0–30s
    // window of increments isn't lost on a normal exit.
    let _metrics_flush_handle =
        boss_metrics::spawn_flush_task(server_state.metrics.clone(), server_state.work_db.clone());

    // Hourly check that stores at most one stuck report per UTC day and
    // refreshes the stuck-work gauges.
    let _stuck_metrics_handle =
        boss_engine_runtime::stuck_metrics::spawn(server_state.metrics.clone(), server_state.work_db.clone(), {
            let broker = server_state.topic_broker.clone();
            let db = server_state.work_db.clone();
            move || {
                let broker = broker.clone();
                let db = db.clone();
                async move {
                    broker.refresh_decisions(&db, false).await;
                }
            }
        });

    // Once-a-minute work DB lock-contention summary (log line + metrics).
    let _db_lock_summary_handle = boss_work_db::lock_stats::spawn_summary_task(server_state.metrics.clone());

    // Host-load sampler: direct syscalls once per interval (default 60s)
    // into the `host.*` gauges and the retained `host_load_samples`
    // series, so host contention is measured rather than inferred. Pure
    // collection — nothing in dispatch reads it, and a sampler failure
    // only logs.
    let _host_load_handle = boss_engine_runtime::host_load::spawn(
        server_state.metrics.clone(),
        server_state.work_db.clone(),
        &server_state.settings,
    );

    // Periodic stalled-spawn + stale-activity honesty timers. Two complementary
    // Spawning-lie fixes share one 10s tick so agents-list activity stays
    // trustworthy after events.sock degrades:
    //
    // 1. `mark_stalled_spawns` — Spawning with *no* hook ever
    //    (`last_event_at == None`) past STALLED_SPAWN_THRESHOLD_SECS →
    //    WaitingForInput (directory-trust prompt before SessionStart).
    // 2. `downgrade_stale_activity` — Spawning with a *stale*
    //    `last_event_at` (an event arrived, then silence) past
    //    STALE_ACTIVITY_DOWNGRADE_SECS → Idle. Covers SessionStart(Resume)
    //    reattach stamps and any other path that sets last_event_at
    //    without leaving Spawning, then loses the events stream.
    {
        let live_worker_states = server_state.live_worker_states.clone();
        let server_clone = Arc::clone(&server_state);
        boss_task_scope::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            let mut hung_workers = std::collections::HashMap::new();
            loop {
                interval.tick().await;
                let now = boss_engine_utils::epoch_time::now_epoch_secs();
                let stalled = live_worker_states
                    .mark_stalled_spawns(now, boss_engine_live_worker_state::STALLED_SPAWN_THRESHOLD_SECS);
                if !stalled.is_empty() {
                    tracing::info!(
                        slots = ?stalled,
                        "stalled-spawn sweep: transitioned slots out of Spawning \
                         (WaitingForInput for a capability-backed directory-trust stall; \
                          Idle for a capability-less driver with driver-originated evidence)",
                    );
                    // WaitingForInput promotions happen off the hook-dispatch
                    // path, so `mirror_awaiting_input` never sees them —
                    // mirror those onto the row here, or a directory-trust
                    // stall leaves `status = running` forever. Idle
                    // promotions stay in `stalled` so this timer still
                    // broadcasts them; `mirror_stalled_spawn_waits` skips
                    // them so they cannot stamp `waiting_human`.
                    boss_engine_runtime::awaiting_input_status::mirror_stalled_spawn_waits(
                        &live_worker_states,
                        &server_clone.work_db,
                        &server_clone.publisher,
                        &stalled,
                    )
                    .await;
                }
                let downgraded = live_worker_states
                    .downgrade_stale_activity(now, boss_engine_live_worker_state::STALE_ACTIVITY_DOWNGRADE_SECS);
                if !downgraded.is_empty() {
                    tracing::info!(
                        slots = ?downgraded,
                        "stale-activity sweep: downgraded slots from Spawning to Idle \
                         (last_event_at aged out — events stream silent after at least one hook)",
                    );
                }
                // The sweep reads SQLite and transcript files, so keep it off the
                // async runtime threads.
                let hung_changed = {
                    let server = Arc::clone(&server_clone);
                    let previous = std::mem::take(&mut hung_workers);
                    match tokio::task::spawn_blocking(move || {
                        let mut previous = previous;
                        let changed = server.refresh_hung_workers(&mut previous);
                        (changed, previous)
                    })
                    .await
                    {
                        Ok((changed, previous)) => {
                            hung_workers = previous;
                            changed
                        }
                        Err(error) => {
                            tracing::warn!(%error, "hung-worker sweep did not complete");
                            false
                        }
                    }
                };
                let wait_changed = boss_engine_runtime::awaiting_input_status::sweep_declared_waits(
                    &live_worker_states,
                    &server_clone.work_db,
                    &server_clone.publisher,
                    &server_clone.live_status_manager,
                    now,
                )
                .await;
                if !stalled.is_empty() || !downgraded.is_empty() || hung_changed || !wait_changed.is_empty() {
                    server_clone.broadcast_live_worker_states().await;
                }
            }
        });
    }

    // Periodic engine→app queue-depth logger. The engine→app push channel
    // wedging (small RPCs like reveal / pane-release stuck behind bulk
    // snapshot traffic) was invisible in the trace: it only showed up as
    // per-call `Send(Timeout)` WARNs with no queue context. Sample the
    // registered app session's outbound queue every 15s and log when it is
    // backed up (or the backpressure latch is set) so saturation is
    // observable before every RPC starts timing out. Quiet when the queue
    // is shallow — only emits above a small depth threshold.
    {
        let server_clone = Arc::clone(&server_state);
        boss_task_scope::spawn(async move {
            const LOG_DEPTH_THRESHOLD: usize = 32;
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            loop {
                interval.tick().await;
                let Some(stats) = server_clone.app_session_queue_stats().await else {
                    continue;
                };
                if stats.slow || stats.closed || stats.depth >= LOG_DEPTH_THRESHOLD {
                    tracing::warn!(
                        queue_depth = stats.depth,
                        priority_depth = stats.priority_depth,
                        oldest_age_ms = stats.oldest_age_ms,
                        slow = stats.slow,
                        closed = stats.closed,
                        "engine→app outbound queue backed up (periodic sample)",
                    );
                }
            }
        });
    }

    post_bind.mark("remaining_loops_spawned");

    let coordinator = server_state.execution_coordinator.clone();
    // Adoption and the boot-only reconcile have finished. Lift the recovery
    // gate independently of the capability-discovery hold; drain is permitted
    // only once both are clear.
    coordinator.set_startup_recovery_pending(false);
    coordinator.kick();

    // Orphan watcher: poll the watched parent pid every second.  When it's
    // gone (the bazel test runner that spawned us exited), fire a notify so
    // the accept loop below can exit cleanly instead of becoming a
    // long-lived orphan that holds production sockets / DB / pid file.
    // Only armed for test-fixture engines (watched_parent_pid is Some).
    let orphan_trigger = Arc::new(Notify::new());
    if let Some(ppid) = watched_parent_pid {
        let trigger = orphan_trigger.clone();
        boss_task_scope::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if !process_is_alive(ppid) {
                    tracing::warn!(
                        parent_pid = ppid,
                        "parent process exited — test-fixture engine orphaned; exiting cleanly"
                    );
                    trigger.notify_one();
                    break;
                }
            }
        });
    }

    tracing::info!(
        socket_path = %socket_path.display(),
        "frontend socket: accept loop started",
    );
    boss_engine_runtime::audit::record_accept_loop_started("frontend", &socket_path);
    post_bind.mark("accept_loop_start");
    post_bind.finish();

    let shutdown_trigger_for_loop = server_state.shutdown_trigger.clone();
    let orphan_trigger_for_loop = orphan_trigger.clone();
    loop {
        tokio::select! {
            biased;
            signal = graceful_shutdown_signal() => {
                tracing::info!(signal, "shutdown signal received; preserving workers");
                boss_engine_runtime::audit::record_shutdown(format!("signal:{signal}"));
                boss_task_scope::shutdown().await;
                boss_engine_runtime::ladder_lease_registry::release_all_on_shutdown(server_state.cube_client.as_ref()).await;
                server_state
                    .shutdown_workers()
                    .await;
                // One final metrics flush so the 0–30s window of
                // increments between the last periodic flush and the
                // shutdown signal isn't dropped on a clean exit.
                // Crash-loss is acceptable for monotonic counts; a
                // clean exit can afford to do better.
                if let Err(err) = boss_metrics::flush_all(
                    &server_state.metrics,
                    &server_state.work_db,
                ) {
                    tracing::warn!(?err, "metrics: final flush on shutdown failed");
                }
                return Ok(());
            }
            _ = shutdown_trigger_for_loop.notified() => {
                tracing::info!("shutdown rpc accepted; preserving workers");
                boss_engine_runtime::audit::record_shutdown("rpc");
                boss_task_scope::shutdown().await;
                boss_engine_runtime::ladder_lease_registry::release_all_on_shutdown(server_state.cube_client.as_ref()).await;
                server_state
                    .shutdown_workers()
                    .await;
                if let Err(err) = boss_metrics::flush_all(
                    &server_state.metrics,
                    &server_state.work_db,
                ) {
                    tracing::warn!(?err, "metrics: final flush on shutdown failed");
                }
                return Ok(());
            }
            _ = orphan_trigger_for_loop.notified() => {
                tracing::info!("orphan shutdown: test-fixture parent is gone; exiting");
                boss_engine_runtime::audit::record_shutdown("orphan");
                return Ok(());
            }
            accept = listener.accept() => {
                let (stream, _) = accept.context("socket accept failed")?;
                // Capture peer pid synchronously before any async yield so the
                // shim's quick-close (or any other peer that doesn't linger)
                // can't race us into ENOTCONN.
                let peer_pid_value = peer_pid(&stream).ok();
                let server_state = server_state.clone();
                boss_task_scope::spawn(async move {
                    if let Err(err) =
                        handle_frontend_connection(stream, server_state, peer_pid_value).await
                    {
                        tracing::error!(?err, "frontend connection failed");
                    }
                });
            }
        }
    }
}

/// Future that resolves when a graceful-shutdown signal arrives
/// (`SIGINT` or `SIGTERM`). Resolves to a static label naming which
/// signal fired so the caller can log it.
async fn graceful_shutdown_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(
                ?err,
                "failed to install SIGTERM handler; only SIGINT will trigger graceful shutdown"
            );
            tokio::signal::ctrl_c().await.ok();
            return "SIGINT";
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        _ = sigterm.recv() => "SIGTERM",
    }
}

mod engine_paths;
use engine_paths::resolve_engine_paths;
mod pr_recovery_sweeps;
#[cfg(test)]
mod startup_tests;

mod startup_attentions;
use startup_attentions::*;
