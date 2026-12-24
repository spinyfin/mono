//! The `jj` invocation layer: timeouts, network retry, stale-working-copy
//! recovery, and the small query helpers built on top.

use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, io};

use git_utils::pr_bookmark;

use crate::command_runner::{CommandInvocation, CommandRunner, RealCommandRunner};
use crate::{audit, config, paths};

use crate::app::errors::{
    CubeError, JJ_NO_JJ_REPO_SIGNATURE, JJ_OP_DIVERGED_SIGNATURE, JJ_STALE_OP_SIGNATURE, JJ_STALE_SIGNATURE, Result,
};

#[derive(Debug, Clone)]
pub(super) struct ChangeIdentity {
    pub(super) jj_change_id: String,
    pub(super) head_commit: String,
}

/// Default per-attempt wall-clock bound for any subprocess cube spawns
/// through [`run_jj_network`] / [`run_jj`]. Generous enough that a slow but
/// live `jj git fetch` of a large repo completes, tight enough that a
/// wedged half-open ssh connection is killed in minutes rather than the
/// 16+ the unbounded path was observed to hang. Overridable via
/// `CUBE_NETWORK_TIMEOUT_SECS` for hosts with unusual repos or links.
const DEFAULT_NETWORK_CMD_TIMEOUT_SECS: u64 = 120;

/// How many extra times a read-only network op (fetch / clone / `gh` /
/// `ls-remote`) is retried after a timeout or a transient network failure
/// before the error is surfaced.
const NETWORK_CMD_RETRIES: u32 = 2;

/// Resolve the per-attempt network command timeout, honouring the
/// `CUBE_NETWORK_TIMEOUT_SECS` override (clamped to a sane floor so an
/// operator typo can't reintroduce a near-zero/no timeout).
pub(super) fn network_cmd_timeout() -> Duration {
    let secs = config::config_env_var("CUBE_NETWORK_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s >= 5)
        .unwrap_or(DEFAULT_NETWORK_CMD_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Longest a [`run_jj_network_within`] call can legitimately run without a
/// caller deadline: every attempt at the full timeout, plus (when
/// serialization is enabled) the configured lock wait per attempt, plus the
/// total retry backoff between attempts.
pub(super) fn network_cmd_total_bound() -> Duration {
    let attempts = NETWORK_CMD_RETRIES + 1;
    let mut bound = network_cmd_timeout() * attempts;
    let pool = config::load_config().unwrap_or_default().pool;
    if pool.serialize_git_transport() {
        bound = bound.saturating_add(pool.git_transport_lock_wait() * attempts);
    }
    for attempt in 1..=NETWORK_CMD_RETRIES {
        bound = bound.saturating_add(network_retry_backoff(attempt));
    }
    bound
}

/// Default wall-clock bound for a single `jj git push` attempt. Larger than
/// [`DEFAULT_NETWORK_CMD_TIMEOUT_SECS`] on purpose: a push against a store
/// shared by many concurrent cube workspaces can legitimately queue for
/// minutes behind the fleet's other jj operations (fetches, snapshots,
/// `jj new`) serializing on the same on-disk op-log lock, not because
/// anything is actually wedged. Killing and restarting the git transport
/// every ~2 minutes (as [`DEFAULT_NETWORK_CMD_TIMEOUT_SECS`] would) throws
/// away queueing progress already made; one longer attempt with heartbeats
/// (see [`crate::command_runner::RealCommandRunner::run_with_timeout`]) is
/// cheaper and matches the multi-minute waits observed in production.
/// Overridable via `CUBE_PUSH_TIMEOUT_SECS`.
const DEFAULT_PUSH_CMD_TIMEOUT_SECS: u64 = 300;

/// How many extra times a `jj git push` is retried after a timeout or a
/// transient network failure before the error is surfaced. Safe to retry:
/// every push this wraps is a non-force `--allow-new` push of an already-
/// committed bookmark, so retrying an attempt that actually landed just
/// reconfirms the remote ref is already where we want it.
const PUSH_CMD_RETRIES: u32 = 1;

/// Resolve the per-attempt `jj git push` timeout, honouring the
/// `CUBE_PUSH_TIMEOUT_SECS` override (clamped to a sane floor so an
/// operator typo can't reintroduce a near-zero/no timeout).
pub(super) fn push_cmd_timeout() -> Duration {
    let secs = config::config_env_var("CUBE_PUSH_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s >= 5)
        .unwrap_or(DEFAULT_PUSH_CMD_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Run `jj git push` with a bounded per-attempt deadline and a bounded
/// retry on timeout or transient network failure. No silent crawl: every
/// attempt goes through [`CommandRunner::run_with_timeout`], which emits
/// its own stderr heartbeat while the child is still running, so a push
/// queued behind shared-store contention is never quiet for longer than
/// that heartbeat interval — a caller's own output-silence timeout (e.g. a
/// Bash tool's default) sees progress instead of reading silence as a hang.
///
/// Deliberately not [`run_jj`] / [`run_jj_network`]: those apply
/// stale-working-copy and colocate-init recovery aimed at read/update
/// operations on the local working copy, which doesn't fit a push (the
/// invocation already carries `--ignore-working-copy`, so there is no
/// working copy state to recover), and they use a shorter timeout tuned for
/// fetches rather than a lock-contended push.
pub(super) fn run_jj_push(runner: &dyn CommandRunner, invocation: &CommandInvocation) -> Result<String> {
    let timeout = push_cmd_timeout();
    let mut attempt: u32 = 0;
    loop {
        let result = {
            let _transport_lock = super::git_transport_lock::acquire_if_needed_with(invocation, None, None, None)?;
            runner.run_with_timeout(invocation, timeout)
        };
        match result {
            Ok(out) => return Ok(out),
            Err(err) if attempt < PUSH_CMD_RETRIES && is_retryable_network_error(&err) => {
                attempt += 1;
                let backoff = network_retry_backoff(attempt);
                eprintln!(
                    "cube: `{} {}` did not complete within {}s (attempt {attempt}/{PUSH_CMD_RETRIES}); \
                     this usually means the shared jj store is contended by concurrent workspaces — \
                     retrying: {err}",
                    invocation.program,
                    invocation.args.join(" "),
                    timeout.as_secs(),
                );
                runner.retry_backoff(backoff);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Track `<bookmark>@<remote>` if it exists untracked, so that a following
/// `jj git push` of `bookmark` is not refused with "Non-tracking remote
/// bookmark exists". jj fetches new remote bookmarks untracked, so this is the
/// state of a branch that was pushed from another clone or workspace.
///
/// Tracking merges the remote target into the local bookmark. When the two
/// have diverged that leaves the bookmark conflicted, which is returned as an
/// error: picking a side would discard someone's commits. Failed tracking is
/// undone so retrying cannot silently accept a different target.
pub(super) fn track_untracked_remote_bookmark(
    runner: &dyn CommandRunner,
    cwd: &Path,
    bookmark: &str,
    remote: &str,
) -> Result<()> {
    let jj = |args: &[&str]| runner.run(&RealCommandRunner::invocation(cwd, "jj", args));
    let untracked = jj(&[
        "log",
        "-r",
        &format!("untracked_remote_bookmarks(exact:\"{bookmark}\", exact:\"{remote}\")"),
        "--no-graph",
        "-T",
        "commit_id",
        "--ignore-working-copy",
    ])?;
    if untracked.trim().is_empty() {
        return Ok(());
    }

    let local_ref = format!("bookmarks(exact:\"{bookmark}\")");
    let target_args = [
        "log",
        "-r",
        &local_ref,
        "--no-graph",
        "-T",
        "commit_id",
        "--ignore-working-copy",
    ];
    let original_target = jj(&target_args)?;
    let remote_ref = format!("{bookmark}@{remote}");
    jj(&["bookmark", "track", &remote_ref, "--ignore-working-copy"])?;
    let conflicted = jj(&[
        "bookmark",
        "list",
        "--conflicted",
        &format!("exact:{bookmark}"),
        "--ignore-working-copy",
    ])?;
    if !conflicted.trim().is_empty() {
        jj(&["bookmark", "untrack", &remote_ref, "--ignore-working-copy"])?;
        return Err(CubeError::InvalidArgument(format!(
            "tracking `{remote_ref}` left bookmark `{bookmark}` conflicted: the local and remote branches \
             have diverged, so nothing was pushed. Inspect both sides with `jj bookmark list {bookmark}`, \
             integrate the remote commits into the revision being pushed (into `@` for `cube workspace push`), \
             then set `{bookmark}` to that revision and retry.\n\
             {conflicted}"
        )));
    }
    if jj(&target_args)?.trim() != original_target.trim() {
        jj(&["bookmark", "untrack", &remote_ref, "--ignore-working-copy"])?;
        jj(&[
            "bookmark",
            "set",
            bookmark,
            "-r",
            original_target.trim(),
            "--allow-backwards",
            "--ignore-working-copy",
        ])?;
        return Err(CubeError::InvalidArgument(format!(
            "remote bookmark `{remote_ref}` is ahead of the local bookmark `{bookmark}`, so nothing was pushed. \
             Integrate the remote commits into the revision being pushed (into `@` for `cube workspace push`), \
             then set `{bookmark}` to that revision and retry."
        )));
    }
    Ok(())
}

/// Stable substrings that mark a network failure as transient (worth a
/// bounded retry) rather than a hard error like an auth or merge failure.
/// Matched case-insensitively against a failed command's stderr.
///
/// `[pool] expanded-network-retry = false` / `CUBE_EXPANDED_NETWORK_RETRY=0`
/// selects the narrower [`LEGACY_TRANSIENT_NETWORK_SIGNATURES`] list.
const LEGACY_TRANSIENT_NETWORK_SIGNATURES: &[&str] = &[
    "connection reset",
    "connection timed out",
    "connection refused",
    "could not resolve",
    "temporary failure in name resolution",
    "network is unreachable",
    "operation timed out",
    "timed out",
    "early eof",
    "broken pipe",
    "ssh: connect to host",
];

const TRANSIENT_NETWORK_SIGNATURES: &[&str] = &[
    "connection reset",
    "connection timed out",
    "connection refused",
    "connection closed",
    "could not resolve",
    "nodename nor servname",
    "temporary failure in name resolution",
    "network is unreachable",
    "no route to host",
    "can't assign requested address",
    "operation timed out",
    "timed out",
    "not responding",
    "early eof",
    "broken pipe",
    "ssh: connect to host",
    "failed getting banner",
    "failed waiting for channel",
    "transport read",
    "failed to open ssh channel",
    "unable to exchange encryption",
];

fn transient_network_signatures() -> &'static [&'static str] {
    if config::load_config().unwrap_or_default().pool.expanded_network_retry() {
        TRANSIENT_NETWORK_SIGNATURES
    } else {
        LEGACY_TRANSIENT_NETWORK_SIGNATURES
    }
}

/// True when `err` represents a transient network condition that a bounded
/// retry might clear: a cube-side timeout, or a command failure whose
/// stderr matches a known-transient signature.
pub(super) fn is_retryable_network_error(err: &CubeError) -> bool {
    match err {
        CubeError::CommandTimedOut { .. } => true,
        CubeError::CommandFailed { stderr, .. } => {
            let lowered = stderr.to_ascii_lowercase();
            transient_network_signatures().iter().any(|sig| lowered.contains(sig))
        }
        _ => false,
    }
}

/// Git-backend lock contention: concurrent `jj` writers on a shared
/// colocated store (a lease attaching a workspace while store GC rewrites
/// keep-refs, or two attaches overlapping a collector) can fail after the
/// working copy exists. A bounded retry after forgetting the partial
/// attach is safe; a logic or auth failure is not.
const TRANSIENT_BACKEND_LOCK_SIGNATURES: &[&str] = &[
    "obtaining the lock",
    "failed to lock",
    "cannot lock ref",
    "unable to create",
];

/// True when `err` is a git/jj backend lock that a short retry can clear.
pub(super) fn is_retryable_backend_lock_error(err: &CubeError) -> bool {
    match err {
        CubeError::CommandFailed { stderr, .. } => {
            let lowered = stderr.to_ascii_lowercase();
            if !TRANSIENT_BACKEND_LOCK_SIGNATURES
                .iter()
                .any(|sig| lowered.contains(sig))
            {
                return false;
            }
            lowered.contains("lock")
        }
        _ => false,
    }
}

/// The smallest remaining budget worth handing to a freshly spawned
/// subprocess. Below this, the process has no realistic chance to finish
/// before the deadline kills it — `jj` startup alone (loading the repo,
/// resolving `@`) routinely costs low hundreds of milliseconds against a
/// shared object store under load — so treating anything under a second as
/// "no budget" turns a doomed spawn-then-kill into an honest
/// [`CubeError::DeadlineExceeded`], the same outcome a genuinely-passed
/// deadline already produces.
///
/// This is what closes the off-by-nothing bug: a caller's deadline check
/// (`Instant::now() >= deadline`) between candidates only catches a budget
/// that has hit zero *before* the next candidate starts. It says nothing
/// about a budget that is still nominally positive but too small to survive
/// even one subprocess — e.g. 40ms left after a fetch ate the rest of a
/// 5-second pass. Without this floor, [`budgeted_timeout`] would hand that
/// 40ms to `run_with_timeout` as a real bound, the subprocess would be killed
/// almost immediately, and the resulting [`CubeError::CommandTimedOut`] would
/// be indistinguishable from a genuine probe failure to every caller.
const MIN_SUBPROCESS_BUDGET: Duration = Duration::from_secs(1);

/// How long a subprocess started *right now* may run, given a caller's
/// wall-clock `deadline` and the operation's own `default` per-attempt bound:
/// the smaller of the two. `None` means the deadline has already passed, or
/// has too little left to be worth spawning into (see
/// [`MIN_SUBPROCESS_BUDGET`]) — either way, no new subprocess should be
/// started at all.
///
/// This is what makes a caller's time budget mean something. Probe *count* was
/// never a bound on probe *cost*: one `jj git fetch` against a slow remote is
/// [`DEFAULT_NETWORK_CMD_TIMEOUT_SECS`] (120s) per attempt with
/// [`NETWORK_CMD_RETRIES`] retries behind it, so a single candidate could
/// outlast a 20-second GC budget — and the engine's 90-second lease timeout —
/// several times over while the pass believed itself bounded.
pub(super) fn budgeted_timeout(deadline: Option<Instant>, default: Duration) -> Option<Duration> {
    let Some(deadline) = deadline else {
        return Some(default);
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining < MIN_SUBPROCESS_BUDGET {
        None
    } else {
        Some(default.min(remaining))
    }
}

/// Whether `err` means "we don't actually know the answer because the
/// caller's time budget ran out or the subprocess was killed on its own
/// timeout" — as opposed to a genuine command failure (bad revset, auth
/// error, corrupt repo). Budget exhaustion is a deferral, not a health
/// verdict: a caller that folds this into "probe failed" ends up reporting a
/// decision it never actually made. See [`budgeted_timeout`] and
/// [`CubeError::DeadlineExceeded`]'s doc comment.
pub(super) fn is_time_budget_error(err: &CubeError) -> bool {
    matches!(
        err,
        CubeError::DeadlineExceeded { .. } | CubeError::CommandTimedOut { .. }
    )
}

fn deadline_exceeded(invocation: &CommandInvocation) -> CubeError {
    CubeError::DeadlineExceeded {
        program: invocation.program.clone(),
        args: invocation.args.clone(),
    }
}

/// [`run_jj`] for a network operation (e.g. `jj git fetch`): the same
/// recovery behaviour, plus a bounded retry on a timeout or transient
/// network failure. A non-transient failure (auth, conflict, bad revset)
/// returns immediately. This is the wrapper the lease/release reset paths
/// use so a flaky-but-alive remote self-heals while a genuinely wedged one
/// is bounded by [`network_cmd_timeout`] rather than hanging forever.
pub(super) fn run_jj_network(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    invocation: &CommandInvocation,
) -> Result<String> {
    run_jj_network_within(runner, database_path, invocation, None)
}

/// Backoff delay before retry `attempt` (1-indexed: `2s` on attempt 1, `6s` on
/// attempt 2 by default). Returns [`Duration::ZERO`] when disabled via
/// `[pool] network-retry-backoff-ms = 0` or `CUBE_NETWORK_RETRY_BACKOFF_MS=0`.
pub(super) fn network_retry_backoff(attempt: u32) -> Duration {
    let base = config::load_config()
        .unwrap_or_default()
        .pool
        .network_retry_backoff_base();
    if base.is_zero() || attempt == 0 {
        return Duration::ZERO;
    }
    let factor = 3_u32.saturating_pow(attempt.saturating_sub(1));
    base.saturating_mul(factor)
}

fn retry_fits_deadline(deadline: Option<Instant>, backoff: Duration) -> bool {
    match deadline {
        None => true,
        Some(deadline) => {
            deadline.saturating_duration_since(Instant::now()) >= backoff.saturating_add(MIN_SUBPROCESS_BUDGET)
        }
    }
}

/// [`run_jj_network`] under a caller's wall-clock `deadline`: every attempt is
/// bounded by whatever the deadline has left (never more than
/// [`network_cmd_timeout`]), and no retry is started once it has passed.
pub(super) fn run_jj_network_within(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
) -> Result<String> {
    run_jj_network_within_opts(runner, database_path, invocation, deadline, None)
}

/// [`run_jj_network_within`] with an optional Git-transport lock-wait override
/// (lease-path fetches pass the shorter lease wait).
pub(super) fn run_jj_network_within_opts(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
    lock_wait: Option<Duration>,
) -> Result<String> {
    let mut attempt: u32 = 0;
    loop {
        match run_jj_within_opts(runner, database_path, invocation, deadline, lock_wait) {
            Ok(out) => return Ok(out),
            // A retry that cannot fit inside the caller's remaining budget
            // (including its retry backoff) is not a retry, it is an overrun:
            // surface the failure instead.
            Err(err) if attempt < NETWORK_CMD_RETRIES && is_retryable_network_error(&err) => {
                let next_attempt = attempt + 1;
                let backoff = network_retry_backoff(next_attempt);
                if !retry_fits_deadline(deadline, backoff)
                    || budgeted_timeout(deadline, network_cmd_timeout()).is_none()
                {
                    return Err(err);
                }
                attempt = next_attempt;
                eprintln!(
                    "cube: network command `{} {}` failed transiently (attempt {attempt}/{NETWORK_CMD_RETRIES}); retrying: {err}",
                    invocation.program,
                    invocation.args.join(" "),
                );
                audit!(
                    database_path,
                    "workspace.network_retry",
                    workspace_path = invocation.cwd.display().to_string(),
                    program = invocation.program,
                    args = invocation.args,
                    attempt = attempt,
                    backoff_ms = backoff.as_millis() as u64,
                    error = err.to_string(),
                );
                runner.retry_backoff(backoff);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Run a `jj` command against a workspace, transparently recovering
/// from a stale working copy, op-log divergence, or a missing jj repo
/// alongside an existing git repo. If the underlying command fails with
/// `working copy is stale` or `seems to be a sibling`, runs
/// `jj workspace update-stale` once and retries. If it fails with
/// `there is no jj repo` and a `.git/` directory is present, runs
/// `jj git init --colocate` once and retries. If it fails with
/// `there is no jj repo` and neither `.git/` nor `.jj/` is present,
/// surfaces a clear `NoAvailableWorkspace` error naming the broken
/// workspace path instead of the raw jj message. Other failures and
/// non-`jj` invocations pass through untouched.
///
/// Every attempt is bounded by [`network_cmd_timeout`] so a wedged
/// subprocess (most importantly a half-open `jj git fetch`) is killed
/// rather than hanging cube — and, critically, any lock cube holds is
/// released instead of starving the whole repo pool.
pub(super) fn run_jj(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    invocation: &CommandInvocation,
) -> Result<String> {
    run_jj_within(runner, database_path, invocation, None)
}

/// Raw Git pushes update Git's remote-tracking refs, but secondary jj
/// workspaces do not auto-import them. Complete publication locally before
/// reporting success, so all readers of remote bookmarks see the pushed tip.
/// This imports existing refs only; it neither fetches nor invents a remote head.
pub(super) fn import_after_git_push(runner: &dyn CommandRunner, cwd: &Path) -> Result<()> {
    run_jj(
        runner,
        None,
        &RealCommandRunner::invocation(cwd, "jj", &["git", "import", "--ignore-working-copy"]),
    )
    .map_err(|error| {
        CubeError::InvalidArgument(format!(
            "Git push succeeded, but importing its remote-tracking refs into jj failed: {error}"
        ))
    })?;
    Ok(())
}

/// Engine-owned pointer namespaces: per-execution recovery and base
/// bookmarks, teardown-preserved tips, and archived unpublished heads. They
/// are never the branch a PR is published from, nor stacked-PR boundaries.
pub(super) const ENGINE_POINTER_BOOKMARK_PREFIXES: [&str; 4] =
    ["boss-recovery/", "boss-base/", "preserved/", "preserved-archive/"];

/// Bookmarks that are local bookkeeping, not a published PR branch or a
/// stacked-PR boundary: obsolete `pr/<n>` aliases and the engine pointer
/// namespaces. Branch inference and the replay-only collapse guard must
/// share this so a new pointer prefix cannot drift between the two.
pub(super) fn is_bookkeeping_bookmark(name: &str) -> bool {
    pr_bookmark::is_pr_bookmark(name)
        || ENGINE_POINTER_BOOKMARK_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Rebase `branch` and its descendants onto `destination`. `-b` rewrites the
/// whole descendant closure; branch bookmarks follow their commits, and no
/// other pointer is saved or restored around it. Legacy `pr/<n>` bookmarks
/// in the rewritten range also follow their commits, including into conflicts.
pub(super) fn rebase_branch_onto(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    cwd: &Path,
    branch: &str,
    destination: &str,
) -> Result<String> {
    run_jj(
        runner,
        database_path,
        &RealCommandRunner::invocation(
            cwd,
            "jj",
            &["rebase", "-b", branch, "-d", destination, "--ignore-immutable"],
        ),
    )
}

/// [`run_jj`] under a caller's wall-clock `deadline`. Every subprocess this
/// spawns — the invocation itself and each recovery retry — is bounded by
/// whatever the deadline has left, and a deadline that has already passed
/// yields [`CubeError::DeadlineExceeded`] without spawning anything.
pub(super) fn run_jj_within(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
) -> Result<String> {
    run_jj_within_opts(runner, database_path, invocation, deadline, None)
}

fn run_jj_within_opts(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
    lock_wait: Option<Duration>,
) -> Result<String> {
    if budgeted_timeout(deadline, network_cmd_timeout()).is_none() {
        return Err(deadline_exceeded(invocation));
    }
    let run_invocation = || -> Result<String> {
        let _transport_lock =
            super::git_transport_lock::acquire_if_needed_with(invocation, deadline, database_path, lock_wait)?;
        let Some(timeout) = budgeted_timeout(deadline, network_cmd_timeout()) else {
            return Err(deadline_exceeded(invocation));
        };
        runner.run_with_timeout(invocation, timeout)
    };
    match run_invocation() {
        Ok(out) => Ok(out),
        Err(err) => {
            // Sibling heal: workspace has .git but no .jj — colocate-init jj.
            // This is workspace-local and must not hold the shared-store lock.
            if jj_needs_colocate_init(&err, &invocation.cwd) {
                let init = RealCommandRunner::invocation(&invocation.cwd, "jj", &["git", "init", "--colocate"]);
                let Some(timeout) = budgeted_timeout(deadline, network_cmd_timeout()) else {
                    return Err(deadline_exceeded(&init));
                };
                eprintln!(
                    "cube: initialised jj on existing git workspace {}",
                    invocation.cwd.display()
                );
                if let Err(init_err) = runner.run_with_timeout(&init, timeout) {
                    if is_time_budget_error(&init_err) {
                        return Err(init_err);
                    }
                    return Err(err);
                }
                audit!(
                    database_path,
                    "workspace.jj_colocate_initialised",
                    workspace_path = invocation.cwd.display().to_string(),
                    program = invocation.program,
                    args = invocation.args,
                );
                return match run_invocation() {
                    Ok(out) => Ok(out),
                    Err(retry_err) if is_time_budget_error(&retry_err) => Err(retry_err),
                    Err(_) => Err(err),
                };
            }

            // Broken-empty: workspace has neither .jj/ nor .git/ — the
            // directory was likely wiped externally. Surface a clear error
            // naming the path and what's missing rather than the raw jj
            // "no jj repo" message, which gives no actionable information.
            if jj_workspace_broken_empty(&err, &invocation.cwd) {
                return Err(CubeError::NoAvailableWorkspace(format!(
                    "workspace at `{}` has neither .jj/ nor .git/ (broken-empty): \
                     the workspace directory exists but no jj or git repository was found. \
                     Re-clone manually or `cube workspace force-release` and retry.",
                    invocation.cwd.display()
                )));
            }

            let Some(recovery_kind) = jj_update_stale_recovery_kind(&err) else {
                return Err(err);
            };
            if recovery_kind == "workspace.op_diverged_recovered" {
                eprintln!(
                    "cube: jj op-log diverged on {}; running `jj workspace update-stale` to recover",
                    invocation.cwd.display()
                );
            }
            // `jj workspace update-stale` is workspace-local; drop the
            // shared-store lock so a slow recovery cannot block every other
            // workspace's fetch/push.
            let update_stale = RealCommandRunner::invocation(&invocation.cwd, "jj", &["workspace", "update-stale"]);
            let Some(timeout) = budgeted_timeout(deadline, network_cmd_timeout()) else {
                return Err(deadline_exceeded(&update_stale));
            };
            if let Err(update_err) = runner.run_with_timeout(&update_stale, timeout) {
                return Err(CubeError::StaleRecoveryFailed {
                    workspace_path: invocation.cwd.clone(),
                    cause: Box::new(update_err),
                });
            }
            audit!(
                database_path,
                recovery_kind,
                workspace_path = invocation.cwd.display().to_string(),
                program = invocation.program,
                args = invocation.args,
            );
            match run_invocation() {
                Ok(out) => Ok(out),
                // Only classify as StaleRecoveryFailed when the working copy is
                // still stale/diverged after `update-stale`, unless the
                // expanded-network-retry switch is off (which restores wrapping
                // every post-`update-stale` error). If `update-stale` succeeded
                // and the retried command failed on its own (e.g. a transient
                // DNS/SSH error on `jj git fetch`), preserve the real command
                // error so network retries and audit diagnostics see it.
                Err(retry_err)
                    if wrap_post_update_stale_as_recovery_failed()
                        || jj_update_stale_recovery_kind(&retry_err).is_some() =>
                {
                    Err(CubeError::StaleRecoveryFailed {
                        workspace_path: invocation.cwd.clone(),
                        cause: Box::new(retry_err),
                    })
                }
                Err(retry_err) => Err(retry_err),
            }
        }
    }
}

fn wrap_post_update_stale_as_recovery_failed() -> bool {
    !config::load_config().unwrap_or_default().pool.expanded_network_retry()
}

fn is_jj_program(program: &str) -> bool {
    Path::new(program).file_name().is_some_and(|name| name == "jj")
}

/// Returns `true` when the error is `jj`'s "no jj repo" diagnostic AND a
/// `.git/` directory exists at `cwd`, meaning `jj git init --colocate` can
/// recover the workspace. Returns `false` for all other errors or when
/// `.git/` is absent (truly broken state — do not paper over it).
pub(super) fn jj_needs_colocate_init(err: &CubeError, cwd: &Path) -> bool {
    let CubeError::CommandFailed { program, stderr, .. } = err else {
        return false;
    };
    if !is_jj_program(program) {
        return false;
    }
    let lower = stderr.to_lowercase();
    lower.contains(JJ_NO_JJ_REPO_SIGNATURE) && cwd.join(".git").is_dir()
}

/// Returns `true` when the error is `jj`'s "no jj repo" diagnostic AND
/// neither `.jj/` nor `.git/` exists at `cwd`. This is the shorter error
/// variant jj emits when the directory has no repo at all (as opposed to
/// the longer hint-bearing form jj emits when `.git/` is present without
/// `.jj/`). Directory state is checked directly rather than by inspecting
/// jj's error text — the text is brittle; the directory check is not.
fn jj_workspace_broken_empty(err: &CubeError, cwd: &Path) -> bool {
    let CubeError::CommandFailed { program, stderr, .. } = err else {
        return false;
    };
    if !is_jj_program(program) {
        return false;
    }
    let lower = stderr.to_lowercase();
    lower.contains(JJ_NO_JJ_REPO_SIGNATURE) && !cwd.join(".jj").is_dir() && !cwd.join(".git").is_dir()
}

/// Returns the audit event name if the error is one that `jj workspace
/// update-stale` can fix, or `None` if the error is unrelated.
pub(super) fn jj_update_stale_recovery_kind(err: &CubeError) -> Option<&'static str> {
    let CubeError::CommandFailed { program, stderr, .. } = err else {
        return None;
    };
    if !is_jj_program(program) {
        return None;
    }
    let lower = stderr.to_lowercase();
    if lower.contains(JJ_STALE_SIGNATURE) || lower.contains(JJ_STALE_OP_SIGNATURE) {
        return Some("workspace.stale_recovered");
    }
    if lower.contains(JJ_OP_DIVERGED_SIGNATURE) {
        return Some("workspace.op_diverged_recovered");
    }
    None
}

pub(super) fn current_workspace_commit(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    workspace_path: &Path,
) -> Result<String> {
    run_jj(
        runner,
        database_path,
        &CommandInvocation {
            cwd: workspace_path.to_path_buf(),
            program: "jj".to_string(),
            args: vec![
                "log".to_string(),
                "--no-graph".to_string(),
                "-r".to_string(),
                "@".to_string(),
                "-T".to_string(),
                "commit_id.short()".to_string(),
            ],
            env: vec![],
        },
    )
}

pub(super) fn current_change_identity(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    workspace_path: &Path,
) -> Result<ChangeIdentity> {
    let output = run_jj(
        runner,
        database_path,
        &CommandInvocation {
            cwd: workspace_path.to_path_buf(),
            program: "jj".to_string(),
            args: vec![
                "log".to_string(),
                "--no-graph".to_string(),
                "-r".to_string(),
                "@".to_string(),
                "-T".to_string(),
                "change_id ++ \"\\n\" ++ commit_id.short()".to_string(),
            ],
            env: vec![],
        },
    )?;
    let mut lines = output.lines().map(str::trim).filter(|line| !line.is_empty());
    let jj_change_id = lines
        .next()
        .ok_or_else(|| CubeError::InvalidArgument("jj change query did not return a change id".to_string()))?
        .to_string();
    let head_commit = lines
        .next()
        .ok_or_else(|| CubeError::InvalidArgument("jj change query did not return a head commit".to_string()))?
        .to_string();
    Ok(ChangeIdentity {
        jj_change_id,
        head_commit,
    })
}

pub(super) fn workspace_path_exists(record: &crate::metadata::WorkspaceRecord) -> bool {
    record.workspace_path.is_dir()
}

pub(super) fn cleanup_workspace_logs(workspace_id: &str) -> Result<()> {
    if let Ok(logs_path) = paths::workspace_logs_path(workspace_id) {
        match fs::remove_dir_all(&logs_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(CubeError::Io(err)),
        }
    }
    Ok(())
}
