//! Per-shared-store serialization of `cube`-spawned Git remote-transport
//! subprocesses (`jj git fetch`, `git fetch`, `jj git push`, `git push`).
//!
//! All workspaces of a pool repository share one underlying `.git` store.
//! External `git fetch` reads the destination `refs/remotes/<remote>/*` OIDs
//! before opening its network connection, spends seconds transferring objects,
//! and then updates those refs with compare-and-swap (`old_oid == expected`).
//! Any overlapping `git fetch` (from a distinct fetch shape or environment not
//! merged by [`super::fetch_coalesce`]) or overlapping `jj git push` / `git
//! push` (which updates `refs/remotes/<remote>/<branch>` in the same `.git`
//! store) mutates the ref mid-flight and makes `git fetch` fail with exit
//! code 1: `error: cannot lock ref 'refs/remotes/origin/...': is at <B> but
//! expected <A>`.
//!
//! Acquiring `<shared_repo_dir>/cube-git-transport.lock` around the actual
//! remote-transport subprocess (inside `coalesced_fetch`'s leader callback,
//! inside `run_jj_push`, and around the `git push` / `jj git push` calls in
//! `cube pr push`, `cube workspace rebase`, and `cube workspace push`) lets
//! identical fetches still coalesce into one leader run while guaranteeing
//! that distinct fetches and branch pushes on the same shared store never
//! overlap their Git ref transactions.
//!
//! Runtime off switch: `[pool] serialize-git-transport = false` in `cube.toml`
//! or `CUBE_SERIALIZE_GIT_TRANSPORT=0`.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use fs4::fs_std::FileExt;

use crate::app::errors::{CubeError, Result};
use crate::audit;
use crate::command_runner::{CommandInvocation, CommandRunner, HEARTBEAT_INTERVAL};
use crate::config;
use crate::lock::{RepoLock, shared_repo_dir};

const LOCK_FILE_NAME: &str = "cube-git-transport.lock";
const MIN_SUBPROCESS_BUDGET: Duration = Duration::from_secs(1);
const POLL_PAUSE: Duration = Duration::from_millis(25);

/// True when `invocation` runs a Git remote-transport operation (`jj git fetch`,
/// `jj git push`, or `git ... fetch` / `git ... push`) that reads and updates
/// remote-tracking refs in the shared `.git` store.
pub(super) fn is_git_remote_transport_invocation(invocation: &CommandInvocation) -> bool {
    let Some(program) = Path::new(&invocation.program).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if program == "jj" {
        return invocation.args.first().map(String::as_str) == Some("git")
            && matches!(invocation.args.get(1).map(String::as_str), Some("fetch" | "push"));
    }
    if program == "git" {
        return invocation.args.iter().any(|arg| arg == "fetch" || arg == "push");
    }
    false
}

/// Acquire the per-shared-store Git transport lock if serialization is enabled,
/// `invocation` is a remote-transport command, and `invocation.cwd` resolves to
/// an on-disk shared `jj` repository directory.
///
/// Returns `Ok(None)` when serialization is switched off, when `invocation` is
/// a local query/mutation, or when `invocation.cwd` is a synthetic unit-test
/// directory with no `.jj/repo` store.
pub(super) fn acquire_if_needed(invocation: &CommandInvocation, deadline: Option<Instant>) -> Result<Option<RepoLock>> {
    acquire_if_needed_with(invocation, deadline, None, None)
}

/// [`acquire_if_needed`] with an optional audit database path and lock-wait
/// override (used by the lease-path fetch so it stays inside the engine's
/// 90s lease budget).
pub(super) fn acquire_if_needed_with(
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
    database_path: Option<&Path>,
    max_wait: Option<Duration>,
) -> Result<Option<RepoLock>> {
    if !is_git_remote_transport_invocation(invocation) {
        return Ok(None);
    }
    let pool = config::load_config().unwrap_or_default().pool;
    if !pool.serialize_git_transport() {
        return Ok(None);
    }
    let wait = max_wait.unwrap_or_else(|| pool.git_transport_lock_wait());
    acquire_for_cwd_with_heartbeat(
        &invocation.cwd,
        invocation,
        deadline,
        wait,
        database_path,
        HEARTBEAT_INTERVAL,
    )
}

/// Run `invocation` while holding the shared-store Git transport lock for the
/// subprocess only. Used by `cube pr push`, `cube workspace rebase`, and
/// `cube workspace push`, which do not retry through
/// [`super::jj::run_jj_push`]. Does not retry: a
/// `--force-with-lease` push is not safe to replay through `run_jj_push`.
pub(super) fn run_locked(runner: &dyn CommandRunner, invocation: &CommandInvocation) -> Result<String> {
    let _transport_lock = acquire_if_needed(invocation, None)?;
    runner.run_with_timeout(invocation, super::jj::push_cmd_timeout())
}

#[cfg(test)]
pub(super) fn acquire_for_cwd(
    cwd: &Path,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
    max_wait: Duration,
) -> Result<Option<RepoLock>> {
    acquire_for_cwd_with_heartbeat(cwd, invocation, deadline, max_wait, None, HEARTBEAT_INTERVAL)
}

fn acquire_for_cwd_with_heartbeat(
    cwd: &Path,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
    max_wait: Duration,
    database_path: Option<&Path>,
    heartbeat_interval: Duration,
) -> Result<Option<RepoLock>> {
    let Ok(repo_dir) = shared_repo_dir(cwd) else {
        return Ok(None);
    };
    let lock_path = repo_dir.join(LOCK_FILE_NAME);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| CubeError::LockIo {
            path: lock_path.clone(),
            source,
        })?;

    let started = Instant::now();
    let mut last_heartbeat = Duration::ZERO;
    let mut contended = false;
    loop {
        if let Some(deadline) = deadline
            && deadline.saturating_duration_since(Instant::now()) < MIN_SUBPROCESS_BUDGET
        {
            if contended {
                record_lock_wait(database_path, cwd, invocation, started.elapsed(), max_wait, false);
            }
            return Err(CubeError::DeadlineExceeded {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
            });
        }
        let locked = FileExt::try_lock_exclusive(&file).map_err(|source| CubeError::LockIo {
            path: lock_path.clone(),
            source,
        })?;
        if locked {
            let waited = started.elapsed();
            if contended {
                record_lock_wait(database_path, cwd, invocation, waited, max_wait, true);
            }
            return Ok(Some(RepoLock::from_locked_file(file)));
        }
        contended = true;
        let elapsed = started.elapsed();
        if elapsed >= max_wait {
            record_lock_wait(database_path, cwd, invocation, elapsed, max_wait, false);
            return Err(CubeError::GitTransportLockTimeout {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                path: lock_path,
                wait_secs: max_wait.as_secs(),
            });
        }
        if !heartbeat_interval.is_zero() && elapsed.saturating_sub(last_heartbeat) >= heartbeat_interval {
            eprintln!(
                "cube: waiting for shared-store git transport lock ({}s elapsed, {}s bound) before `{} {}`",
                elapsed.as_secs(),
                max_wait.as_secs(),
                invocation.program,
                invocation.args.join(" ")
            );
            last_heartbeat = elapsed;
        }
        let mut sleep_for = POLL_PAUSE.min(max_wait.saturating_sub(elapsed));
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            sleep_for = sleep_for.min(remaining);
        }
        if !sleep_for.is_zero() {
            std::thread::sleep(sleep_for);
        }
    }
}

fn record_lock_wait(
    database_path: Option<&Path>,
    cwd: &Path,
    invocation: &CommandInvocation,
    waited: Duration,
    max_wait: Duration,
    acquired: bool,
) {
    audit!(
        database_path,
        "workspace.git_transport_lock_wait",
        workspace_path = cwd.display().to_string(),
        wait_ms = waited.as_millis() as u64,
        wait_bound_secs = max_wait.as_secs(),
        program = invocation.program,
        args = invocation.args,
        acquired = acquired,
    );
}

/// True when `err` is a transport-lock wait that expired (as opposed to a
/// filesystem error opening the lock file).
pub(super) fn is_git_transport_lock_timeout(err: &CubeError) -> bool {
    match err {
        CubeError::GitTransportLockTimeout { .. } => true,
        CubeError::LockIo { source, .. } if source.kind() == io::ErrorKind::TimedOut => true,
        _ => false,
    }
}
