//! Per-shared-store serialization of `cube`-spawned Git remote-transport
//! subprocesses (`jj git fetch`, `git fetch`, `jj git push`).
//!
//! All workspaces of a pool repository share one underlying `.git` store.
//! External `git fetch` reads the destination `refs/remotes/<remote>/*` OIDs
//! before opening its network connection, spends seconds transferring objects,
//! and then updates those refs with compare-and-swap (`old_oid == expected`).
//! Any overlapping `git fetch` (from a distinct fetch shape or environment not
//! merged by [`super::fetch_coalesce`]) or overlapping `jj git push` (which
//! updates `refs/remotes/<remote>/<branch>` in the same `.git` store) mutates
//! the ref mid-flight and makes `git fetch` fail with exit code 1:
//! `error: cannot lock ref 'refs/remotes/origin/...': is at <B> but expected <A>`.
//!
//! Acquiring `<shared_repo_dir>/cube-git-transport.lock` around the actual
//! remote-transport subprocess (inside `coalesced_fetch`'s leader callback and
//! inside `run_jj_push`) lets identical fetches still coalesce into one leader
//! run while guaranteeing that distinct fetches and branch pushes on the same
//! shared store never overlap their Git ref transactions.
//!
//! Runtime off switch: `[pool] serialize-git-transport = false` in `cube.toml`
//! or `CUBE_SERIALIZE_GIT_TRANSPORT=0`.

use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use fs4::fs_std::FileExt;

use crate::app::errors::{CubeError, Result};
use crate::command_runner::CommandInvocation;
use crate::config;
use crate::lock::{RepoLock, shared_repo_dir};

const LOCK_FILE_NAME: &str = "cube-git-transport.lock";
const MIN_SUBPROCESS_BUDGET: Duration = Duration::from_secs(1);
const POLL_PAUSE: Duration = Duration::from_millis(25);

/// True when `invocation` runs a Git remote-transport operation (`jj git fetch`,
/// `jj git push`, or `git ... fetch`) that reads and updates remote-tracking
/// refs in the shared `.git` store.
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
    if !is_git_remote_transport_invocation(invocation) {
        return Ok(None);
    }
    let pool = config::load_config().unwrap_or_default().pool;
    if !pool.serialize_git_transport() {
        return Ok(None);
    }
    acquire_for_cwd(&invocation.cwd, invocation, deadline, pool.git_transport_lock_wait())
}

pub(super) fn acquire_for_cwd(
    cwd: &Path,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
    max_wait: Duration,
) -> Result<Option<RepoLock>> {
    let Ok(repo_dir) = shared_repo_dir(cwd) else {
        return Ok(None);
    };
    let lock_path = repo_dir.join(LOCK_FILE_NAME);
    let file = OpenOptions::new()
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
    loop {
        if let Some(deadline) = deadline
            && deadline.saturating_duration_since(Instant::now()) < MIN_SUBPROCESS_BUDGET
        {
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
            return Ok(Some(RepoLock::from_locked_file(file)));
        }
        let elapsed = started.elapsed();
        if elapsed >= max_wait {
            return Err(CubeError::LockIo {
                path: lock_path,
                source: io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "timed out after {}s waiting for shared-store git transport lock",
                        max_wait.as_secs()
                    ),
                ),
            });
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
