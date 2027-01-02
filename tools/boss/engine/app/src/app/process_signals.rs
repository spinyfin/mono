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

/// One process in a CLI ancestry walk: parent pid and short command.
#[derive(Clone, Debug)]
pub(super) struct AncestryProcess {
    pub ppid: Option<libc::pid_t>,
    pub command: String,
}

/// Source of ancestry snapshots. Production reads the live OS table;
/// tests inject a fabricated tree (including root-owned `login` / `launchd`).
pub(super) trait ProcessAncestry {
    fn inspect(&self, pid: libc::pid_t) -> std::io::Result<AncestryProcess>;
    fn has_controlling_terminal(&self, pid: libc::pid_t) -> bool;
}

struct LiveProcessAncestry;

impl ProcessAncestry for LiveProcessAncestry {
    fn inspect(&self, pid: libc::pid_t) -> std::io::Result<AncestryProcess> {
        let snapshot = boss_engine_runtime::worker_registry::inspect_ancestry(pid)?;
        Ok(AncestryProcess {
            ppid: snapshot.ppid,
            command: snapshot.command,
        })
    }

    fn has_controlling_terminal(&self, pid: libc::pid_t) -> bool {
        boss_engine_runtime::worker_registry::has_controlling_terminal(pid)
    }
}

/// Coding-agent CLIs that are not shipped as drivers in this repository.
/// Driver CLIs are derived from [`boss_engine_driver::DriverRegistry`] so a
/// new driver is excluded without editing this list.
const EXTRA_AGENT_CLIS: &[&str] = &["gemini", "cursor", "aider"];

/// Interpreters that can host a coding-agent CLI as a script. Their short
/// process name does not reveal which script is running, so an ancestor that
/// is one of these is treated as not established rather than as a person.
const SCRIPT_RUNTIME_CLIS: &[&str] = &[
    "node", "nodejs", "deno", "bun", "python", "python2", "python3", "ruby", "perl", "php",
];

fn agent_cli_names() -> &'static std::collections::HashSet<String> {
    static NAMES: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: std::collections::HashSet<String> =
            EXTRA_AGENT_CLIS.iter().map(|name| name.to_ascii_lowercase()).collect();
        let registry = boss_engine_driver::DriverRegistry::shared();
        for slug in registry.slugs() {
            if let Some(driver) = registry.get(slug) {
                let descriptor = driver.descriptor();
                names.insert(descriptor.name.to_ascii_lowercase());
                names.insert(descriptor.binary.to_ascii_lowercase());
            }
        }
        names
    })
}

fn command_basename(command: &str) -> &str {
    command.rsplit('/').next().unwrap_or(command)
}

fn is_agent_cli(command: &str) -> bool {
    let name = command_basename(command).to_ascii_lowercase();
    agent_cli_names().iter().any(|agent| {
        name == *agent
            || name
                .strip_prefix(agent)
                .and_then(|suffix| suffix.strip_prefix('-'))
                .and_then(|version| version.as_bytes().first())
                .is_some_and(u8::is_ascii_digit)
    })
}

fn is_bare_version(command: &str) -> bool {
    let name = command_basename(command);
    name.contains('.')
        && name
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_script_runtime(command: &str) -> bool {
    let name = command_basename(command);
    SCRIPT_RUNTIME_CLIS
        .iter()
        .any(|runtime| name.eq_ignore_ascii_case(runtime))
}

/// True after no agent was found and the walk reached a typical macOS
/// terminal root: `/usr/bin/login` (root) or `launchd` / pid 1.
fn is_human_terminal_root(pid: libc::pid_t, snapshot: &AncestryProcess) -> bool {
    if snapshot.ppid.is_none() || pid == 1 {
        return true;
    }
    let name = command_basename(&snapshot.command);
    name.eq_ignore_ascii_case("login") || name.eq_ignore_ascii_case("launchd") || name.eq_ignore_ascii_case("init")
}

/// True when `pid` has a controlling terminal and none of its ancestors
/// (bounded depth) is a known coding-agent CLI. A bare PID alone is never
/// evidence that a person ran the command. Other-user ancestors are readable
/// via `inspect_ancestry`; any other inspect error still returns false.
pub(super) fn has_positive_human_cli_evidence(peer_pid: Option<libc::pid_t>) -> bool {
    has_positive_human_cli_evidence_in(peer_pid, live_or_test_ancestry().as_ref())
}

pub(super) fn has_positive_human_cli_evidence_in(peer_pid: Option<libc::pid_t>, table: &dyn ProcessAncestry) -> bool {
    let Some(pid) = peer_pid else {
        return false;
    };
    if !table.has_controlling_terminal(pid) {
        return false;
    }
    const WALK_DEPTH: usize = 16;
    let mut current = pid;
    for _ in 0..WALK_DEPTH {
        let Ok(snapshot) = table.inspect(current) else {
            return false;
        };
        // Resolved native binaries may have version/platform suffixes, truncated
        // in the OS short name. A bare version reveals no executable identity.
        if is_agent_cli(&snapshot.command) || is_script_runtime(&snapshot.command) || is_bare_version(&snapshot.command)
        {
            return false;
        }
        if is_human_terminal_root(current, &snapshot) {
            return true;
        }
        match snapshot.ppid {
            Some(parent) => current = parent,
            None => return true,
        }
    }
    false
}

fn live_or_test_ancestry() -> Box<dyn ProcessAncestry> {
    #[cfg(test)]
    if let Some(table) = TEST_ANCESTRY.with(|slot| slot.borrow().clone()) {
        return Box::new(table);
    }
    Box::new(LiveProcessAncestry)
}

#[cfg(test)]
thread_local! {
    static TEST_ANCESTRY: std::cell::RefCell<Option<MapAncestry>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[derive(Clone)]
struct MapAncestry {
    tty: std::collections::HashSet<libc::pid_t>,
    procs: std::collections::HashMap<libc::pid_t, AncestryProcess>,
}

#[cfg(test)]
impl ProcessAncestry for MapAncestry {
    fn inspect(&self, pid: libc::pid_t) -> std::io::Result<AncestryProcess> {
        self.procs
            .get(&pid)
            .cloned()
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ESRCH))
    }

    fn has_controlling_terminal(&self, pid: libc::pid_t) -> bool {
        self.tty.contains(&pid)
    }
}

/// Install a fabricated ancestry tree for the rest of this test. Drop the
/// guard before returning so later tests on this thread see the live table.
#[cfg(test)]
pub(super) struct HumanCliAncestryGuard;

#[cfg(test)]
impl HumanCliAncestryGuard {
    pub(super) fn install(peer_pid: libc::pid_t) -> Self {
        let table = MapAncestry {
            tty: std::iter::once(peer_pid).collect(),
            procs: [
                (
                    peer_pid,
                    AncestryProcess {
                        ppid: Some(peer_pid.saturating_add(1)),
                        command: "boss".into(),
                    },
                ),
                (
                    peer_pid.saturating_add(1),
                    AncestryProcess {
                        ppid: Some(peer_pid.saturating_add(2)),
                        command: "zsh".into(),
                    },
                ),
                (
                    peer_pid.saturating_add(2),
                    AncestryProcess {
                        ppid: Some(1),
                        command: "login".into(),
                    },
                ),
                (
                    1,
                    AncestryProcess {
                        ppid: None,
                        command: "launchd".into(),
                    },
                ),
            ]
            .into_iter()
            .collect(),
        };
        TEST_ANCESTRY.with(|slot| *slot.borrow_mut() = Some(table));
        Self
    }
}

#[cfg(test)]
impl Drop for HumanCliAncestryGuard {
    fn drop(&mut self) {
        TEST_ANCESTRY.with(|slot| *slot.borrow_mut() = None);
    }
}

/// True when a write basis records positive evidence of a person
/// (`peer=mac_app` or a non-empty `human_evidence=` token).
pub(super) fn basis_has_human_evidence(basis: &str) -> bool {
    boss_protocol::basis_has_human_evidence(basis)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(ppid: Option<libc::pid_t>, command: &str) -> AncestryProcess {
        AncestryProcess {
            ppid,
            command: command.to_owned(),
        }
    }

    fn table(tty: &[libc::pid_t], procs: &[(libc::pid_t, Option<libc::pid_t>, &str)]) -> MapAncestry {
        MapAncestry {
            tty: tty.iter().copied().collect(),
            procs: procs
                .iter()
                .map(|(pid, ppid, command)| (*pid, proc(*ppid, command)))
                .collect(),
        }
    }

    #[test]
    fn terminal_chain_through_root_login_is_human() {
        let ancestry = table(
            &[100],
            &[
                (100, Some(101), "boss"),
                (101, Some(102), "zsh"),
                (102, Some(1), "login"),
                (1, None, "launchd"),
            ],
        );
        assert!(has_positive_human_cli_evidence_in(Some(100), &ancestry));
    }

    #[test]
    fn terminal_chain_through_claude_is_not_human() {
        let ancestry = table(
            &[200],
            &[
                (200, Some(201), "boss"),
                (201, Some(202), "zsh"),
                (202, Some(1), "claude"),
                (1, None, "launchd"),
            ],
        );
        assert!(!has_positive_human_cli_evidence_in(Some(200), &ancestry));
    }

    #[test]
    fn terminal_chain_through_grok_is_not_human() {
        let ancestry = table(
            &[210],
            &[
                (210, Some(211), "boss"),
                (211, Some(212), "zsh"),
                (212, Some(1), "grok"),
                (1, None, "launchd"),
            ],
        );
        assert!(!has_positive_human_cli_evidence_in(Some(210), &ancestry));
    }

    #[test]
    fn terminal_chain_through_versioned_grok_is_not_human() {
        let ancestry = table(
            &[210],
            &[
                (210, Some(211), "boss"),
                (211, Some(212), "zsh"),
                (212, Some(1), "grok-1.0.112-mac"),
                (1, None, "launchd"),
            ],
        );
        assert!(!has_positive_human_cli_evidence_in(Some(210), &ancestry));
    }

    #[test]
    fn terminal_chain_through_bare_version_is_not_human() {
        let ancestry = table(
            &[210],
            &[
                (210, Some(211), "boss"),
                (211, Some(212), "zsh"),
                (212, Some(1), "2.1.358"),
                (1, None, "launchd"),
            ],
        );
        assert!(!has_positive_human_cli_evidence_in(Some(210), &ancestry));
    }

    #[test]
    fn agent_version_suffix_requires_dash_and_digit() {
        assert!(is_agent_cli("/downloads/GROK-1.0.112-macos-aarch64"));
        assert!(is_agent_cli("kiro-cli-1"));
        for command in ["grok-helper", "grok-", "grok2", "grokish-1", "2.1.358"] {
            assert!(!is_agent_cli(command), "{command}");
        }
    }

    #[test]
    fn terminal_chain_through_kiro_cli_is_not_human() {
        let ancestry = table(
            &[220],
            &[
                (220, Some(221), "boss"),
                (221, Some(222), "zsh"),
                (222, Some(1), "kiro-cli"),
                (1, None, "launchd"),
            ],
        );
        assert!(!has_positive_human_cli_evidence_in(Some(220), &ancestry));
    }

    #[test]
    fn terminal_chain_through_node_hosted_agent_is_not_human() {
        let ancestry = table(
            &[230],
            &[
                (230, Some(231), "boss"),
                (231, Some(232), "zsh"),
                (232, Some(1), "node"),
                (1, None, "launchd"),
            ],
        );
        assert!(!has_positive_human_cli_evidence_in(Some(230), &ancestry));
    }

    #[test]
    fn exhausted_walk_depth_is_not_human() {
        let mut procs: Vec<(libc::pid_t, Option<libc::pid_t>, &str)> =
            (0..24).map(|i| (400 + i, Some(400 + i + 1), "wrapper")).collect();
        procs.push((424, None, "launchd"));
        let ancestry = table(&[400], &procs);
        assert!(!has_positive_human_cli_evidence_in(Some(400), &ancestry));
    }

    #[test]
    fn inspect_error_is_not_human() {
        let ancestry = table(&[300], &[(300, Some(301), "boss")]);
        assert!(!has_positive_human_cli_evidence_in(Some(300), &ancestry));
    }

    #[test]
    fn no_controlling_terminal_is_not_human() {
        let ancestry = table(
            &[],
            &[(100, Some(101), "boss"), (101, Some(1), "login"), (1, None, "launchd")],
        );
        assert!(!has_positive_human_cli_evidence_in(Some(100), &ancestry));
    }
}
