//! Process-liveness and OS-signal helpers used across the app module:
//! pid-ancestry trust checks, and the SIGTERM/SIGKILL reap paths used both by
//! the pane-release flow and by engine shutdown.
//!
//! Split out of `server.rs`; pure structural move — no behavioural change.

use super::*;

/// Walk up `pid`'s process tree (bounded depth) checking whether
/// any ancestor matches one of `trust_roots`. Used to implement
/// `LOCAL_PEERPID` subtree-match auth: a peer running inside a
/// trusted process tree is treated as that tree's tier.
pub(super) fn is_descendant_of_any(pid: libc::pid_t, trust_roots: &[libc::pid_t]) -> bool {
    use boss_engine_runtime::worker_registry::parent_pid;
    const TRUST_WALK_DEPTH: usize = 16;
    let mut current = pid;
    for _ in 0..TRUST_WALK_DEPTH {
        if trust_roots.contains(&current) {
            return true;
        }
        match parent_pid(current) {
            Ok(Some(parent)) => current = parent,
            Ok(None) | Err(_) => return false,
        }
    }
    false
}

/// Whether `pid` names a live process. Implemented with `kill(pid, 0)`,
/// which delivers no signal but performs the existence + permission
/// check: `Ok` means the process exists, `EPERM` means it exists but is
/// owned by another user (still alive), and `ESRCH` means no such
/// process. Used by `RegisterAppSession` to decide whether a stale app
/// trust root can be superseded by a relaunched app — only when the old
/// app process is genuinely gone.
pub fn pid_is_alive(pid: libc::pid_t) -> bool {
    // Reject pid <= 0: `kill(0, _)` targets the caller's process group
    // and `kill(-pid, _)` a process group, neither of which is the
    // single-process liveness probe we want — interpreting their result
    // as "alive" would be wrong.
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill` with signal 0 performs no action beyond the
    // existence/permission probe; we only read `errno` on failure.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Decide whether a `RegisterAppSession` from `peer_pid` should be
/// trusted, given the currently-pinned app trust root `current_app_pid`
/// and the engine's own pid. Extracted from the connection handler so
/// the trust transitions (matching pid, engine-ancestor, dead-old-app
/// reattach) are unit-testable. See the call site for the rationale of
/// each branch.
pub fn register_app_session_trust_ok(
    current_app_pid: Option<libc::pid_t>,
    peer_pid: Option<libc::pid_t>,
    engine_pid: libc::pid_t,
) -> bool {
    match (current_app_pid, peer_pid) {
        (None, _) => true, // tests / no-trust-root mode
        (Some(expected), Some(observed)) => {
            observed == expected || is_descendant_of_any(engine_pid, &[observed]) || !pid_is_alive(expected)
        }
        (Some(_), None) => false,
    }
}

/// Resolve the `last_status_actor` string for an RPC-driven status change.
///
/// Returns `"progression"` for a registered progression session,
/// `"bg_coordinator"` for the authenticated background session, `"boss"
/// when the caller's process ancestry matches the registered Boss-coordinator
/// session pid; `"human"` otherwise. Engine-internal writers
/// stamp `"engine"` directly in SQL and never call this function.
pub(super) fn resolve_status_actor(server_state: &ServerState, peer_pid: Option<libc::pid_t>) -> &'static str {
    match server_state.classify_peer(peer_pid) {
        PeerClass::Progression { .. } => boss_protocol::LAST_STATUS_ACTOR_PROGRESSION,
        PeerClass::BackgroundCoordinator => boss_protocol::StatusActor::BgCoordinator.as_str(),
        PeerClass::Coordinator => boss_protocol::LAST_STATUS_ACTOR_BOSS,
        PeerClass::Worker { .. } | PeerClass::Other => {
            if let Some(peer_pid) = peer_pid
                && is_descendant_of_any(peer_pid, &server_state.all_coordinator_pids())
            {
                return boss_protocol::LAST_STATUS_ACTOR_BOSS;
            }
            boss_protocol::LAST_STATUS_ACTOR_HUMAN
        }
    }
}

/// True when `pid` has a controlling terminal and none of its ancestors
/// (bounded depth) is a known coding-agent CLI. A bare PID alone is never
/// evidence that a person ran the command.
pub(super) fn has_positive_human_cli_evidence(peer_pid: Option<libc::pid_t>) -> bool {
    let Some(pid) = peer_pid else {
        return false;
    };
    if !boss_engine_runtime::worker_registry::has_controlling_terminal(pid) {
        return false;
    }
    const WALK_DEPTH: usize = 16;
    let mut current = pid;
    for _ in 0..WALK_DEPTH {
        let Ok(snapshot) = boss_engine_runtime::worker_registry::inspect_process(current) else {
            return false;
        };
        let command = snapshot.command.to_ascii_lowercase();
        if matches!(
            command.as_str(),
            "claude" | "codex" | "gemini" | "agy" | "cursor" | "opencode" | "aider"
        ) {
            return false;
        }
        match snapshot.ppid {
            Some(parent) => current = parent,
            None => return true,
        }
    }
    true
}

/// True when a write basis records positive evidence of a person
/// (`peer=mac_app` or a non-empty `human_evidence=` token).
pub(super) fn basis_has_human_evidence(basis: &str) -> bool {
    basis
        .split_whitespace()
        .any(|token| token == "peer=mac_app" || token.strip_prefix("human_evidence=").is_some_and(|v| !v.is_empty()))
}

/// The ledger basis for a work-item write that arrived over the socket: the
/// handler that applied it (`source`) and the caller, so a `deferred` or
/// `autostart` change can be traced to a process and joined to the engine log
/// by session and request id. `actor` stays the coarse tier
/// ([`resolve_status_actor`]); this is the part that tells two `human` callers
/// apart.
pub(super) async fn resolve_write_basis(
    server_state: &Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    session_id: &str,
    request_id: &str,
    source: &str,
) -> String {
    let peer_class = server_state.classify_peer(peer_pid);
    let peer = match peer_class.worker_run_id() {
        Some(run_id) if peer_class.is_progression() => format!("progression:{run_id}"),
        Some(run_id) => format!("worker:{run_id}"),
        None if transport_default_created_via(server_state, session_id).await == boss_protocol::CREATED_VIA_MAC_APP => {
            "mac_app".to_owned()
        }
        // The CLI, `bossctl` and any other socket client: the engine cannot
        // tell them apart beyond the pid and terminal/ancestry check below.
        None => "socket_client".to_owned(),
    };
    let evidence = if peer == "socket_client" && has_positive_human_cli_evidence(peer_pid) {
        " human_evidence=tty"
    } else {
        ""
    };
    let pid = peer_pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string());
    format!("{source} peer={peer} pid={pid}{evidence} session={session_id} request={request_id}")
}

pub fn current_parent_pid() -> Option<libc::pid_t> {
    // BOSS_APP_PID is the only signal we trust to identify the app
    // tier. The macOS app sets it to its own pid before spawning the
    // engine — necessary because `bazel run` daemonizes its server,
    // reparenting the engine away from the app's process tree, so
    // `getppid()` lands on `bazel` (or launchd) instead of the app.
    //
    // When BOSS_APP_PID is unset we leave app_pid as None rather than
    // guessing from `getppid()`. Falling back to the parent yields a
    // wrong-but-confident answer in every dev setup that launches the
    // engine independently of the app (`bazel run` from a terminal,
    // direct invocation of the binary, etc.) — the engine pins its
    // trust root to bazel/launchd and then rejects every legitimate
    // `RegisterAppSession` from the real app, which kills dispatch
    // (every `AttachWorkerPane` request fails because no app session
    // is registered to receive it). With None, the trust gate becomes
    // a no-op (matches the test path), the app registers, and the
    // coordinator tmux pane becomes the real trust root once created.
    // Production is unaffected: the app always sets BOSS_APP_PID via
    // `EngineProcessController`.
    //
    // Liveness matches `audit::app_pid_from_env`: an inherited PID from an
    // exited app is dropped so the trust root stays unset until
    // `RegisterAppSession` pins the live app.
    boss_engine_runtime::audit::app_pid_from_env().and_then(|pid| libc::pid_t::try_from(pid).ok())
}

/// Await cleanup of the execution's registered and inherited process identities.
/// Session absence is not process absence: detached shells outlive the pane.
pub(super) async fn reap_worker_process_tree(tmux: &boss_tmux::Tmux, token: &str) -> anyhow::Result<()> {
    tmux.cleanup_worker_processes(token).await
}

pub(super) fn signal_shell_pids(pids: &[libc::pid_t], grace: Duration) {
    if pids.is_empty() {
        return;
    }
    for &pid in pids {
        // SAFETY: `kill` with a pid we recorded ourselves; failure is
        // logged but not fatal.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        if rc != 0 {
            tracing::debug!(
                pid,
                errno = std::io::Error::last_os_error().raw_os_error(),
                "shutdown_workers: SIGTERM returned non-zero (likely already exited)",
            );
        }
    }
    if grace > Duration::from_secs(0) {
        std::thread::sleep(grace);
    }
    for &pid in pids {
        // SAFETY: same as above.
        let rc = unsafe { libc::kill(pid, libc::SIGKILL) };
        if rc != 0 {
            tracing::debug!(
                pid,
                errno = std::io::Error::last_os_error().raw_os_error(),
                "shutdown_workers: SIGKILL returned non-zero",
            );
        }
    }
}
