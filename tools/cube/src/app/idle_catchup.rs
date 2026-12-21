//! Background op-log catch-up for idle free workspaces.
//!
//! Every secondary workspace on a shared `jj` store records the operation id it
//! last observed in `.jj/working_copy/checkout`. While a free workspace sits
//! idle, sibling workspaces keep appending operations to the shared store
//! (thousands per day on busy repositories), or store upkeep rewrites old
//! operations. The next `jj status` in that idle workspace must walk the
//! operation DAG from the current head back to its recorded operation — and
//! when that walk exceeds the 3-second pre-lease health-probe budget, the probe
//! is killed before `.jj/working_copy/checkout` is updated, leaving the
//! workspace perpetually slow without losing any of its warm build state.
//!
//! This module moves that catch-up off the lease path into a detached,
//! low-priority background pass (`cube periodic-catchup`):
//!
//! - **Never on the lease hot path**: leases inspect SQLite metadata, release
//!   abandoned reservations, and spawn the detached worker when due; a workspace that times out a
//!   pre-lease probe is placed into temporary probe backoff and wakes an urgent
//!   background catch-up immediately.
//! - **Never deletes or recreates the workspace**: catch-up runs `jj status`
//!   (and `jj workspace update-stale` when the working copy is stale or
//!   op-diverged) in place with a generous 10-minute command bound, preserving
//!   the checkout and its warm Bazel output base.
//! - **Staggered and low priority**: the detached worker lowers its Unix `nice`
//!   level (`+10`) and macOS disk I/O policy (`IOPOL_UTILITY`), processes
//!   probe-timed-out workspaces first (in repository and workspace id order),
//!   then the stalest idle workspaces, skips stores whose single operation head has not
//!   moved, and pauses between workspaces.
//! - **Lease-safe reservation**: each workspace is reserved under the
//!   registry's `cleanup_status = 'catchup'` mark (disjoint from repo
//!   cleanup's `running`/`failed`) while its `jj` command runs so a
//!   concurrent lease skips it immediately instead of blocking or mistaking
//!   the catch-up `jj` child for an orphaned occupant.
//! - **Effective-free only**: dirty, conflicted and quarantined free
//!   workspaces are excluded. They hold recoverable work that a recovery
//!   lease (`--allow-dirty`) must be able to claim, and `jj workspace
//!   update-stale` would rewrite their working copy. Cached-dirty rows are
//!   still probed by the lease scan's rotating revalidation window; catch-up
//!   does not try to make those probes cheaper.

use std::collections::HashSet;
use std::path::Path;
#[cfg(not(test))]
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Serialize;
use workspace_procs::WorkspaceProcessTable;

use crate::command_runner::{CommandRunner, JjGate, RealCommandRunner};
use crate::lock::{RepoLock, workspace_repo_dir};
use crate::metadata::WorkspaceHealth;
use crate::store::{CleanupStatus, Store};
use crate::{audit, config};

use crate::app::errors::{CubeError, Result, RunResult};
use crate::app::health::{WorkspaceHealthOutcome, check_workspace_health_within};
use crate::app::process_guard::{inspect_workspace_processes, is_occupied};
use crate::app::util::{current_epoch_s, idle_catchup_lock_path, repo_lock_path};

/// Pool-metadata key stamped when a background idle-catchup pass finishes.
pub(super) const IDLE_CATCHUP_LAST_AT_KEY: &str = "last_idle_catchup_at";
/// Pool-metadata key stamped right before spawning a detached `periodic-catchup`
/// worker so concurrent leases do not fork a herd before the child acquires its
/// pass lock.
pub(super) const IDLE_CATCHUP_SPAWNED_AT_KEY: &str = "last_idle_catchup_spawned_at";

/// Minimum retry interval, in seconds, when an urgent (probe-backed-off) free
/// workspace still needs catch-up after an earlier attempt.
pub(super) const CATCHUP_URGENT_RETRY_SECS: i64 = 60;

/// Per-command wall-clock bound for `jj status` and `jj workspace update-stale`
/// during background catch-up.
///
/// Ten minutes is a conservative operational bound, not a measured live-pool
/// margin. Calibrate it from `workspace.idle_catchup` audit durations, including
/// stale recovery and urgent attempts; synthetic op-log throughput does not
/// establish a bound for real stale working copies.
pub(super) const DEFAULT_CATCHUP_CMD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Age after which a `catchup` reservation left behind by a killed catch-up
/// worker may be taken over once its per-workspace `.catchup.lock` is free.
const CATCHUP_RESERVATION_STALE_SECS: i64 = 30 * 60;

/// Cap on exponential retry after a failed catch-up attempt, matching the
/// routine interval so a persistently failing workspace is not retried more
/// often than a quiet idle one.
const CATCHUP_FAIL_MAX_RETRY_SECS: i64 = config::DEFAULT_CATCHUP_INTERVAL_SECS as i64;

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct CatchupOptions {
    pub(super) repo: Option<String>,
    #[builder(default = config::DEFAULT_CATCHUP_MIN_IDLE_SECS as i64)]
    pub(super) min_idle_secs: i64,
    #[builder(default = Duration::from_millis(config::DEFAULT_CATCHUP_STAGGER_MS))]
    pub(super) stagger: Duration,
    #[builder(default = DEFAULT_CATCHUP_CMD_TIMEOUT)]
    pub(super) cmd_timeout: Duration,
}

impl CatchupOptions {
    pub(super) fn from_pool_config(pool: &config::PoolConfig) -> Self {
        Self::builder()
            .min_idle_secs(pool.catchup_min_idle_secs())
            .stagger(pool.catchup_stagger())
            .build()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct CatchupReport {
    #[builder(default)]
    pub(super) disabled: bool,
    #[builder(default)]
    pub(super) lock_busy: bool,
    #[builder(default)]
    pub(super) caught_up: usize,
    #[builder(default)]
    pub(super) stale_recovered: usize,
    #[builder(default)]
    pub(super) cleared_probe_backoff: usize,
    #[builder(default)]
    pub(super) unchanged_op_head: usize,
    #[builder(default)]
    pub(super) skipped: usize,
    #[builder(default)]
    pub(super) failed: usize,
    #[builder(default)]
    pub(super) elapsed_ms: u64,
}

impl CatchupReport {
    pub(super) fn changed_or_failed(&self) -> bool {
        self.caught_up > 0 || self.failed > 0
    }

    pub(super) fn summary(&self) -> String {
        format!(
            "caught up {} workspace(s) ({} stale-recovered, {} cleared probe backoff, {} already at op head, {} failed) in {}ms",
            self.caught_up,
            self.stale_recovered,
            self.cleared_probe_backoff,
            self.unchanged_op_head,
            self.failed,
            self.elapsed_ms,
        )
    }
}

#[cfg(not(test))]
pub(super) fn spawn(database: Option<&Path>) -> std::io::Result<()> {
    let executable = std::env::current_exe()?;
    let mut command = Command::new(executable);
    command.arg("periodic-catchup");
    if let Some(database) = database {
        command.arg("--database").arg(database);
    }
    let state_dir = match database.and_then(Path::parent) {
        Some(path) => path.to_path_buf(),
        None => crate::paths::data_dir().map_err(std::io::Error::other)?,
    };
    let mut child = crate::app::periodic_cleanup::spawn_command(&mut command, &state_dir.join("periodic-catchup.log"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(super) static SPAWN_REQUESTS: std::cell::RefCell<Vec<Option<std::path::PathBuf>>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(super) fn spawn(database: Option<&Path>) -> std::io::Result<()> {
    SPAWN_REQUESTS.with(|requests| requests.borrow_mut().push(database.map(Path::to_path_buf)));
    Ok(())
}

/// Check (DB + non-blocking flock only, never spawning `jj`) whether a
/// detached idle-catchup pass should start now, and spawn it if due.
pub(super) fn maybe_trigger(store: &Store, database_path: Option<&Path>, now_epoch_s: i64) -> Result<bool> {
    maybe_trigger_with_spawner(store, database_path, now_epoch_s, &spawn)
}

pub(super) fn maybe_trigger_with_spawner(
    store: &Store,
    database_path: Option<&Path>,
    now_epoch_s: i64,
    spawn_catchup: &dyn Fn(Option<&Path>) -> std::io::Result<()>,
) -> Result<bool> {
    clear_expired_reservations(store, database_path, now_epoch_s)?;
    let pool_config = config::load_config().unwrap_or_default().pool;
    if !pool_config.catchup_idle_workspaces() {
        return Ok(false);
    }

    // If a detached pass is already running, let it finish.
    let lock_path = idle_catchup_lock_path(database_path)?;
    let Some(probe_lock) = RepoLock::try_acquire(&lock_path)? else {
        return Ok(false);
    };
    drop(probe_lock);

    let last_completed = store.get_pool_metadata_i(IDLE_CATCHUP_LAST_AT_KEY)?;
    let last_spawned = store.get_pool_metadata_i(IDLE_CATCHUP_SPAWNED_AT_KEY)?;
    let stale_before = now_epoch_s.saturating_sub(CATCHUP_RESERVATION_STALE_SECS);

    let due = if let Some(latest_timeout) = store.latest_urgent_catchup_timeout_epoch_s(now_epoch_s, stale_before)? {
        // Immediate wake when no catch-up worker has been spawned since the
        // latest recorded probe timeout; otherwise retry every
        // CATCHUP_URGENT_RETRY_SECS while an urgent candidate remains.
        let unspawned = last_spawned.is_none_or(|sp| sp < latest_timeout);
        let retry_elapsed = last_spawned.is_none_or(|sp| now_epoch_s.saturating_sub(sp) >= CATCHUP_URGENT_RETRY_SECS);
        unspawned || retry_elapsed
    } else {
        let interval = pool_config.catchup_interval_secs();
        let interval_elapsed = last_completed.is_none_or(|done| now_epoch_s.saturating_sub(done) >= interval)
            && last_spawned.is_none_or(|sp| now_epoch_s.saturating_sub(sp) >= CATCHUP_URGENT_RETRY_SECS);
        interval_elapsed
            && store.has_routine_catchup_candidates(now_epoch_s, pool_config.catchup_min_idle_secs(), stale_before)?
    };

    if !due {
        return Ok(false);
    }

    store.set_pool_metadata_i(IDLE_CATCHUP_SPAWNED_AT_KEY, now_epoch_s)?;
    if let Err(error) = spawn_catchup(database_path) {
        eprintln!("cube: auto gc: cannot launch idle workspace catch-up: {error}");
        return Ok(false);
    }
    Ok(true)
}

/// Release abandoned reservations without running jj, including when catch-up
/// is disabled. A live worker retains its mark even beyond the stale age.
fn clear_expired_reservations(store: &Store, database_path: Option<&Path>, now_epoch_s: i64) -> Result<()> {
    let stale_before = now_epoch_s.saturating_sub(CATCHUP_RESERVATION_STALE_SECS);
    for mark in store.list_workspace_cleanup_states(None)? {
        if mark.status != Some(CleanupStatus::Catchup) {
            continue;
        }
        let Some(started) = mark.started_at_epoch_s.filter(|started| *started <= stale_before) else {
            continue;
        };
        let lock_path =
            repo_lock_path(&mark.repo, database_path)?.with_extension(format!("{}.catchup.lock", mark.workspace_id));
        let Some(_lock) = RepoLock::try_acquire(&lock_path)? else {
            continue;
        };
        if store.finish_catchup_reservation(&mark.repo, &mark.workspace_id, started)? {
            audit!(
                database_path,
                "workspace.catchup_reservation_expired",
                repo = mark.repo,
                workspace_id = mark.workspace_id,
                started_at_epoch_s = started
            );
        }
    }
    Ok(())
}

/// Lower CPU scheduling and disk I/O priority for the detached `periodic-catchup`
/// worker and the `jj` subprocesses it spawns.
fn lower_process_priority() {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn nice(inc: std::ffi::c_int) -> std::ffi::c_int;
        }
        // SAFETY: `nice` adjusts only the calling process's scheduling niceness
        // and has no memory-safety preconditions.
        let _ = unsafe { nice(10) };
    }
    #[cfg(target_os = "macos")]
    {
        const IOPOL_TYPE_DISK: std::ffi::c_int = 0;
        const IOPOL_SCOPE_PROCESS: std::ffi::c_int = 0;
        const IOPOL_UTILITY: std::ffi::c_int = 4;
        unsafe extern "C" {
            fn setiopolicy_np(
                iotype: std::ffi::c_int,
                scope: std::ffi::c_int,
                policy: std::ffi::c_int,
            ) -> std::ffi::c_int;
        }
        // SAFETY: `setiopolicy_np` sets the kernel disk-I/O QoS policy for this
        // process (inherited by children) using documented XNU constants.
        let _ = unsafe { setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_UTILITY) };
    }
}

/// CLI entry point for `cube periodic-catchup`.
pub(super) fn run(database: Option<&Path>) -> Result<RunResult> {
    lower_process_priority();
    let store = match database {
        Some(path) => Store::open_at(path)?,
        None => Store::open_default()?,
    };
    let pool_config = config::load_config().unwrap_or_default().pool;
    let options = CatchupOptions::from_pool_config(&pool_config);
    let report = run_pass(
        &RealCommandRunner,
        &workspace_procs::SystemWorkspaceProcessTable,
        &store,
        database,
        &options,
    )?;
    if report.changed_or_failed() {
        eprintln!("cube: auto gc: idle catch-up: {}", report.summary());
    }
    RunResult::new(
        "",
        serde_json::to_value(&report).unwrap_or_else(|_| serde_json::json!({})),
    )
}

/// Run one background idle-catchup pass with injected dependencies.
pub(super) fn run_pass(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &Store,
    database_path: Option<&Path>,
    options: &CatchupOptions,
) -> Result<CatchupReport> {
    clear_expired_reservations(store, database_path, current_epoch_s()?)?;
    let pool_config = config::load_config().unwrap_or_default().pool;
    if !pool_config.catchup_idle_workspaces() {
        return Ok(CatchupReport {
            disabled: true,
            ..Default::default()
        });
    }

    let lock_path = idle_catchup_lock_path(database_path)?;
    let Some(_pass_lock) = RepoLock::try_acquire(&lock_path)? else {
        return Ok(CatchupReport {
            lock_busy: true,
            ..Default::default()
        });
    };

    let pass_started = Instant::now();
    let start_epoch_s = current_epoch_s()?;
    let cutoff = start_epoch_s.saturating_sub(options.min_idle_secs);

    let mut report = CatchupReport::default();
    let mut attempted = HashSet::new();
    let mut stagger_due = false;

    loop {
        // Sleep before selecting again so a timeout during the stagger is urgent.
        if std::mem::take(&mut stagger_due) && !options.stagger.is_zero() {
            std::thread::sleep(options.stagger);
        }
        let step_now = current_epoch_s().unwrap_or(start_epoch_s);
        let stale_before = step_now.saturating_sub(CATCHUP_RESERVATION_STALE_SECS);
        let mut candidates: Vec<_> = store
            .list_idle_catchup_candidates(options.repo.as_deref(), step_now, stale_before)?
            .into_iter()
            .filter(|c| !attempted.contains(&(c.repo.clone(), c.workspace_id.clone())))
            .filter(|c| c.is_urgent() || c.is_idle_past(cutoff))
            .collect();

        // Refresh between workspaces so new probe timeouts precede the routine
        // backlog. Urgent workspaces use repository and workspace id order;
        // routine workspaces are ordered stalest-first.
        candidates.sort_by(|a, b| {
            b.is_urgent()
                .cmp(&a.is_urgent())
                .then_with(|| {
                    if a.is_urgent() {
                        std::cmp::Ordering::Equal
                    } else {
                        a.last_fresh_epoch_s()
                            .unwrap_or(0)
                            .cmp(&b.last_fresh_epoch_s().unwrap_or(0))
                    }
                })
                .then_with(|| a.repo.cmp(&b.repo))
                .then_with(|| a.workspace_id.cmp(&b.workspace_id))
        });

        let Some(candidate) = candidates.into_iter().next() else {
            break;
        };
        attempted.insert((candidate.repo.clone(), candidate.workspace_id.clone()));
        if !candidate.workspace_path.is_dir() {
            report.skipped += 1;
            continue;
        }
        if !candidate.workspace_path.join(".jj").is_dir() && !candidate.workspace_path.join(".git").is_dir() {
            report.skipped += 1;
            continue;
        }

        // Fast-path skip for quiet repos: if this workspace has no probe-timeout
        // record and the shared store's single operation head is identical to
        // what we observed when this workspace was last caught up, no op-log
        // walk is needed.
        if !candidate.is_urgent()
            && let Some(current_head) = single_store_op_head(&candidate.workspace_path)
            && candidate.last_catchup_op_head.as_deref() == Some(current_head.as_str())
        {
            let now = current_epoch_s().unwrap_or(start_epoch_s);
            let _ =
                store.touch_workspace_catchup_timestamp(&candidate.repo, &candidate.workspace_id, now, &current_head);
            report.unchanged_op_head += 1;
            continue;
        }

        let Ok(repo_lock_file) = repo_lock_path(&candidate.repo, database_path) else {
            report.skipped += 1;
            continue;
        };
        let ws_catchup_lock = repo_lock_file.with_extension(format!("{}.catchup.lock", candidate.workspace_id));
        let Ok(Some(_ws_lock)) = RepoLock::try_acquire(&ws_catchup_lock) else {
            report.skipped += 1;
            continue;
        };

        let occupancy = inspect_workspace_processes(process_table, &candidate.workspace_path);
        if is_occupied(&occupancy) {
            report.skipped += 1;
            continue;
        }

        // Coordinate with shared-store op-log rewrites (`cube repo gc`): hold a
        // reader reservation only across this single workspace's `jj` commands
        // and drop it before the next workspace's stagger sleep. If exclusive
        // store maintenance is active, yield cleanly without marking failure.
        let Ok(jj_gate) = JjGate::shared_for_database_with_runner(database_path, runner) else {
            report.skipped += 1;
            continue;
        };

        let step_now = current_epoch_s().unwrap_or(start_epoch_s);
        {
            // Hold the repo lock only for the single SQLite reservation
            // statement, matching `cleanup::begin`, so pool trim cannot remove
            // the row out from under us while the `jj` walk itself runs unlocked.
            let Ok(_repo_lock) = RepoLock::acquire(&repo_lock_file) else {
                report.skipped += 1;
                continue;
            };
            let stale_before = step_now.saturating_sub(CATCHUP_RESERVATION_STALE_SECS);
            if !store
                .begin_catchup_reservation(&candidate.repo, &candidate.workspace_id, step_now, stale_before)
                .unwrap_or(false)
            {
                report.skipped += 1;
                continue;
            }
        }
        let reservation = CatchupReservation {
            store,
            repo: &candidate.repo,
            workspace_id: &candidate.workspace_id,
            started: step_now,
        };

        // Re-check occupancy after publishing the reservation mark.
        if is_occupied(&inspect_workspace_processes(process_table, &candidate.workspace_path)) {
            report.skipped += 1;
            continue;
        }

        stagger_due = true;
        let ws_started = Instant::now();
        let outcome = catchup_working_copy(
            runner,
            database_path,
            &candidate.repo,
            &candidate.workspace_id,
            &candidate.workspace_path,
            options.cmd_timeout,
        );
        drop(jj_gate);
        let duration_ms = ws_started.elapsed().as_millis() as u64;

        match outcome {
            Ok((health, recovered_kind)) => {
                let done_now = current_epoch_s().unwrap_or(step_now);
                let head_after = single_store_op_head(&candidate.workspace_path);
                // Persist the updated health and clear probe backoff BEFORE
                // dropping `reservation`, so no concurrent lease can observe the
                // workspace un-reserved while still marked backed off.
                let updated = store
                    .record_workspace_catchup_succeeded(
                        &candidate.repo,
                        &candidate.workspace_id,
                        health,
                        done_now,
                        head_after.as_deref(),
                    )
                    .unwrap_or(false);
                drop(reservation);

                if updated {
                    report.caught_up += 1;
                    if recovered_kind.is_some() {
                        report.stale_recovered += 1;
                    }
                    if candidate.probe_backoff_until_epoch_s.is_some() {
                        report.cleared_probe_backoff += 1;
                    }
                    audit!(
                        database_path,
                        "workspace.idle_catchup",
                        repo = candidate.repo,
                        workspace_id = candidate.workspace_id,
                        outcome = "caught_up",
                        health = health.as_str(),
                        stale_recovery = recovered_kind,
                        urgent = candidate.is_urgent(),
                        cleared_probe_backoff = candidate.probe_backoff_until_epoch_s.is_some(),
                        duration_ms = duration_ms,
                        op_head = head_after.as_deref(),
                    );
                } else {
                    report.skipped += 1;
                }
            }
            Err(CubeError::MaintenanceBusy | CubeError::MaintenanceQuarantined(_)) => {
                drop(reservation);
                report.skipped += 1;
            }
            Err(error) => {
                let retry = store
                    .record_workspace_catchup_failed(
                        &candidate.repo,
                        &candidate.workspace_id,
                        current_epoch_s().unwrap_or(step_now),
                        CATCHUP_URGENT_RETRY_SECS,
                        CATCHUP_FAIL_MAX_RETRY_SECS,
                    )
                    .ok()
                    .flatten();
                drop(reservation);
                report.failed += 1;
                let err_str = error.to_string();
                eprintln!(
                    "cube: idle catch-up: {}/{}: failed after {}ms: {err_str}",
                    candidate.repo, candidate.workspace_id, duration_ms
                );
                audit!(
                    database_path,
                    "workspace.idle_catchup",
                    repo = candidate.repo,
                    workspace_id = candidate.workspace_id,
                    outcome = "failed",
                    urgent = candidate.is_urgent(),
                    had_probe_backoff = candidate.probe_backoff_until_epoch_s.is_some(),
                    duration_ms = duration_ms,
                    error = err_str,
                    catchup_retry_after_epoch_s = retry.map(|r| r.retry_after_epoch_s),
                    catchup_fail_count = retry.map(|r| r.fail_count),
                );
            }
        }
    }

    let finished_now = current_epoch_s().unwrap_or(start_epoch_s);
    let _ = store.set_pool_metadata_i(IDLE_CATCHUP_LAST_AT_KEY, finished_now);
    report.elapsed_ms = pass_started.elapsed().as_millis() as u64;
    Ok(report)
}

/// Bring one workspace's `.jj/working_copy/checkout` current with its shared
/// operation store and classify its working-copy health.
fn catchup_working_copy(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    repo: &str,
    workspace_id: &str,
    workspace_path: &Path,
    cmd_timeout: Duration,
) -> Result<(WorkspaceHealth, Option<&'static str>)> {
    let outcome = check_workspace_health_within(runner, database_path, workspace_path, None, cmd_timeout)?;
    let (outcome, recovered_kind) = match outcome {
        WorkspaceHealthOutcome::StaleWorkingCopy(recovery_kind) => {
            let update_stale = RealCommandRunner::invocation(workspace_path, "jj", &["workspace", "update-stale"]);
            runner.run_with_timeout(&update_stale, cmd_timeout)?;
            audit!(
                database_path,
                recovery_kind,
                workspace_path = workspace_path.display().to_string(),
                repo = repo,
                workspace_id = workspace_id,
            );
            let retried = check_workspace_health_within(runner, database_path, workspace_path, None, cmd_timeout)?;
            (retried, Some(recovery_kind))
        }
        other => (other, None),
    };
    match outcome {
        WorkspaceHealthOutcome::Clean => Ok((WorkspaceHealth::Clean, recovered_kind)),
        WorkspaceHealthOutcome::DirtyWorkingCopy => Ok((WorkspaceHealth::Dirty, recovered_kind)),
        WorkspaceHealthOutcome::StaleWorkingCopy(_) => Err(CubeError::InvalidArgument(format!(
            "working copy still stale after update-stale in {}",
            workspace_path.display()
        ))),
        WorkspaceHealthOutcome::BrokenEmpty => Err(CubeError::InvalidArgument(format!(
            "workspace {} has neither .jj nor .git",
            workspace_path.display()
        ))),
    }
}

/// Read the shared store's single operation head directly from
/// `.jj/repo/op_heads/heads` without spawning a `jj` process. Returns `None`
/// when the directory cannot be read or holds zero or multiple heads.
pub(super) fn single_store_op_head(workspace_path: &Path) -> Option<String> {
    let repo_dir = workspace_repo_dir(workspace_path)?;
    let entries = std::fs::read_dir(repo_dir.join("op_heads").join("heads")).ok()?;
    let mut head: Option<String> = None;
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        if name == "lock" {
            continue;
        }
        if head.is_some() {
            return None;
        }
        head = Some(name.to_owned());
    }
    head
}

struct CatchupReservation<'a> {
    store: &'a Store,
    repo: &'a str,
    workspace_id: &'a str,
    started: i64,
}

impl Drop for CatchupReservation<'_> {
    fn drop(&mut self) {
        if let Err(error) = self
            .store
            .finish_catchup_reservation(self.repo, self.workspace_id, self.started)
        {
            eprintln!(
                "cube: idle catch-up: failed to release reservation on {}/{}: {error}",
                self.repo, self.workspace_id
            );
        }
    }
}
