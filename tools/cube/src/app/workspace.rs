//! `cube workspace` — the lease/release/list/status/remove lifecycle that
//! hands a worker a ready-to-use workspace and takes it back afterwards.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use uuid::Uuid;

use crate::cli::WorkspaceCommand;
use crate::command_runner::{CommandInvocation, CommandRunner, JjGate};
use crate::lock::RepoLock;
use crate::metadata::{WorkspaceHealth, WorkspaceRecord, WorkspaceState};
use crate::setup::StepStatus;
use crate::store::{EffectiveState, Store, WorkspaceListFilter};
use crate::{audit, config};

use crate::app::bazel_output_base::{
    BazelUserRootCache, CleanupOutcome, cleanup_output_base_for_workspace, discover_bazel_user_root,
};
use crate::app::cleanup::{CleanupOptions, CleanupTrigger, run_cleanup_pass};
use crate::app::display::{
    cleanup_marks_by_workspace, effective_state_display, format_age, format_retention_summary, format_workspace_list,
    retention_summary,
};
use crate::app::errors::{CubeError, Result, RunResult};
use crate::app::excludes::ensure_boss_infra_excluded;
use crate::app::gc::{
    gc_aged_unhealthy_workspaces, gc_workspace_bookmarks, maybe_trigger_pool_gc, reclaim_quarantined_workspace,
    store_key, sweep_path,
};
use crate::app::health::{WorkspaceHealthOutcome, check_workspace_health_within, read_head_status};
use crate::app::jj::{cleanup_workspace_logs, current_workspace_commit, workspace_path_exists};
use crate::app::jj_registrations::{reconcile_jj_registrations, retire_registration, unregistered_record};
use crate::app::lease_reclaim::{
    ProvisionPath, ProvisioningContext, ReclaimLimits, ReclaimUndo, ScanProbes, reclaim_unhealthy_workspace_for_lease,
    report_provisioning,
};
use crate::app::lease_scan::{
    advance_free_cursor, free_health_cursor_key, is_probe_backed_off, lease_probe_deadline, order_effective_free,
    probe_backoff_secs, probe_error_is_scan_budget_exhaustion, scan_should_truncate,
};
use crate::app::orphan_bazel_bases::{OrphanReclaimOptions, reclaim_orphaned_bazel_output_bases};
use crate::app::process_guard::{
    ProcessSnapshot, SweepPhase, audit_sweep, ensure_no_live_processes_or, inspect_workspace_processes, is_occupied,
    sweep_is_noteworthy, sweep_json, sweep_workspace_processes,
};
use crate::app::provision::{
    auto_create_workspace, discover_workspaces, find_workspace_record, format_lease_message, format_setup_message,
    gc_broken_empty_workspace, run_setup_for_lease, run_setup_for_workspace,
};
use crate::app::reclaim::{DiskPressureContext, relieve_disk_pressure};
use crate::app::reconcile::{
    reconcile_free_workspace_health, reconcile_missing_workspaces, reconcile_missing_workspaces_in_repo,
};
use crate::app::reset::{
    PRESERVED_UNPUSHED_RELEASE_REASON, PreservedWorkingCopy, ReleaseResetError, ReleaseResetOutcome,
    reset_workspace_guarded, reset_workspace_on_release,
};
use crate::app::salvage::list_salvage_records;
use crate::app::stuck_prune::prune_stuck_workspaces;
use crate::app::util::{current_epoch_s, holder_identity, repo_lock_path, resolve_release_lease};
use crate::app::workspace_ops::{workspace_goto, workspace_push, workspace_rebase};

/// Default lease TTL: 24 hours from acquisition.
///
/// Was 30 minutes until the 2026-07-23 crash-and-restart incident: a worker's
/// lease that had never been heartbeated (e.g. the holder died before its
/// first heartbeat pass, or the engine itself was down) expired on cube's own
/// clock, and a fresh dispatch grabbed the now-`free` workspace out from under
/// a resume-in-place execution trying to reclaim the same one — a race lost
/// by seconds. The workspace still held the prior holder's uncommitted work,
/// which then sat unused while the resumed execution rebuilt it from scratch.
///
/// Workspaces are cheap and provisioned on demand (no fixed pool); in-flight
/// work is not. A long default TTL means a dead-but-unreaped holder keeps its
/// claim — rather than an eager fresh dispatch being able to grab the
/// workspace via ordinary TTL expiry before a resume ever gets a chance —
/// while genuinely dead leases are still reclaimed promptly through paths
/// that do not depend on this TTL at all: `cube workspace force-release`
/// (admin/engine-initiated, bypasses TTL entirely) and the Boss engine's own
/// heartbeat-failure-streak + confirm-dead auto-reap (also calls
/// force-release directly, see `cube_lease_heartbeat.rs`). This TTL is only
/// the last-resort backstop for leases nothing else is watching.
// `pub(super)` so unit tests can pin the value (and keep it in lockstep
// with the Boss engine's `LEASE_TTL_SECS` heartbeat backstop).
pub(super) const DEFAULT_LEASE_TTL_SECS: i64 = 24 * 60 * 60;

/// `last_release_reason` recorded when the dirty-reclaim guard in
/// `reset_workspace_guarded` refuses a destructive reset and the workspace
/// is quarantined instead of the lease call hard-failing. See
/// [`crate::metadata::WorkspaceHealth::Quarantined`].
pub(super) const DIRTY_RECLAIM_QUARANTINE_REASON: &str = "dirty_reclaim_quarantined";

/// Hard cap on live `jj status` probes performed by one lease's pre-claim
/// health scan, across both candidate categories.
///
/// The scan needs exactly one hit — the first clean workspace ends it — so
/// running it to exhaustion was pure waste. Before this cap, a repo whose free
/// pool had gone all-dirty spent ~17s per lease serially re-probing every free
/// workspace (measured: 106 probes at 2.1–10.0/s depending on host load, 100%
/// of them skipped for `dirty_working_copy`) and then provisioned a fresh
/// workspace anyway. Dispatch timed out at the caller's 30s bound while cube
/// was still walking a list whose answer it had already written to SQLite.
///
/// Eight is deliberately small: a workspace that fails its probe has just had
/// its cached health corrected in the registry, so the next lease's candidate
/// set is smaller. Stopping early and provisioning costs ~6s and always
/// succeeds; scanning further is a gamble on the Nth entry being clean when
/// N-1 were not.
const LEASE_HEALTH_SCAN_MAX_PROBES: usize = 8;

/// How many of [`LEASE_HEALTH_SCAN_MAX_PROBES`] one lease may spend
/// re-validating workspaces the registry *already* records as unhealthy.
///
/// This is the staleness policy for the cached `health_status`. Cached
/// verdicts are trusted by default — that is the whole point — but a
/// workspace an operator cleaned out of band should not be withheld longer
/// than necessary, so a lease that walks past its effective-free candidates
/// without finding one usable spends its remaining probe budget re-checking a
/// small rotating window of the cached-unhealthy set (cursor persisted in
/// `pool_metadata`, see [`STALE_HEALTH_CURSOR_KEY_PREFIX`]).
///
/// ## What this does and does not guarantee
///
/// Lease revalidation is **opportunistic, not a coverage guarantee.** The scan
/// stops at the first clean workspace it finds, and effective-free candidates
/// are probed before this window, so in a healthy pool a lease returns before
/// the window is ever reached — no revalidation happens at all, by design:
/// paying for it would re-add exactly the per-lease cost this scan exists to
/// remove. The cursor advances only across entries a lease actually probed
/// (see [`stale_revalidation_window`] and its caller), so the rotation never
/// skips an entry it did not look at; what it does not promise is that any
/// particular lease reaches the window.
///
/// Revalidation therefore kicks in exactly when it matters — when the
/// effective-free set is empty or all-dirty and the pool is under pressure —
/// and the reliable recovery paths are the other three: the pool GC's
/// `reconcile_free_workspace_health` pass promotes recovered workspaces
/// wholesale, `cube workspace reconcile` does it on demand, and `--prefer`
/// always probes its named target regardless of this window. Do not read lease
/// traffic alone as healing stale dirty cache.
const STALE_HEALTH_REVALIDATE_PER_LEASE: usize = 3;

/// Wall-clock budget for the whole pre-claim health scan. Belt to
/// [`LEASE_HEALTH_SCAN_MAX_PROBES`]'s braces: probe *count* is a poor proxy
/// for probe *cost* on a loaded host (the same 106-workspace scan took 46s at
/// one point and 182s at another), so the scan also stops at a deadline and
/// provisions instead.
const LEASE_HEALTH_SCAN_BUDGET: Duration = Duration::from_secs(5);

/// Leave room to try another candidate when an op-log rewrite makes one
/// working copy expensive to inspect. A timed-out probe never authorizes reuse.
/// Under 20 parallel stress actions, 1,368 successful probes took up to
/// 1.877s (p99 0.916s), leaving only 0.123s of the old two-second budget;
/// four more were killed. Three seconds adds 1.123s over that observed max
/// while preserving the whole scan's five-second bound.
const LEASE_HEALTH_PROBE_BUDGET: Duration = Duration::from_secs(3);

/// Wall-clock budget for the quarantine-reclaim scan that runs after the
/// health scan when nothing usable was found. Its probes each include a
/// `jj git fetch`, so it is bounded in time as well as in probe count.
const QUARANTINE_RECLAIM_BUDGET: Duration = Duration::from_secs(5);

/// Wall-clock budget for the cached-unhealthy reclaim that runs after the
/// quarantine reclaim, when the pool still has nothing usable to hand out.
/// Each attempt is a fetch plus a head-status read, and a candidate with
/// unpushed work adds one `jj diff` per salvaged commit; ten seconds covers
/// a couple of attempts on a healthy remote and is a small price against
/// the alternative, which is a fresh workspace and a cold Bazel build.
/// See [`crate::app::lease_reclaim`].
const LEASE_UNHEALTHY_RECLAIM_BUDGET: Duration = Duration::from_secs(10);

/// Wall-clock budget for the compaction pass a lease runs when it finds the
/// pool's volume below its free-space floor.
///
/// Deliberately small, for two reasons that both point the same way.
///
/// It runs while this lease holds the repo lock, which is the right call —
/// nothing can then claim a workspace out from under an `rm -rf` of its build
/// tree — but holding that lock is exactly what once let a single slow
/// workspace wedge every other lease and release for the repo, so the window
/// must stay short.
///
/// And the deadline is only consulted *between* workspaces, never inside one:
/// unlinking a 20 GiB `target/` (the largest observed) is tens of seconds of
/// syscalls that cannot be interrupted partway. So the budget's real job is to
/// decide how many trees this lease starts, and ten seconds means
/// approximately one. That is the correct amount of work for a single lease to
/// absorb: one big tree is tens of GiB recovered, and the next lease under
/// pressure picks up where this one stopped. A pass is never *needed* to
/// complete — it is opportunistic relief, and the periodic pool GC does the
/// unhurried version.
const DISK_PRESSURE_RECLAIM_BUDGET: Duration = Duration::from_secs(10);

/// `pool_metadata` key prefix for the per-repo cursor that rotates which
/// cached-unhealthy workspaces get re-probed. Persisting it (rather than, say,
/// randomising) is what makes the rotation cover the whole set instead of
/// re-checking whichever entries a random draw happens to favour.
const STALE_HEALTH_CURSOR_KEY_PREFIX: &str = "stale_health_cursor:";

pub(super) fn stale_health_cursor_key(repo: &str) -> String {
    format!("{STALE_HEALTH_CURSOR_KEY_PREFIX}{repo}")
}

/// Pick the rotating slice of `cached_unhealthy` this lease *may* re-probe,
/// starting at `cursor`.
///
/// Returns indices only. Deliberately does NOT return a next-cursor value:
/// the cursor is advanced by [`advanced_stale_cursor`] afterwards, using the
/// number of these entries the scan actually reached. Computing it here is
/// what produced the original bug — the cursor was persisted up front, off the
/// *planned* window, and the scan then usually exited at the first clean
/// effective-free candidate without probing any of them. Three entries were
/// skipped per lease while the audit trail and the comments claimed they had
/// been revalidated, so a workspace cleaned out of band could stay cached
/// dirty indefinitely.
pub(super) fn stale_revalidation_window(len: usize, cursor: i64, per_lease: usize) -> Vec<usize> {
    if len == 0 || per_lease == 0 {
        return Vec::new();
    }
    let start = cursor.rem_euclid(len as i64) as usize;
    let take = per_lease.min(len);
    (0..take).map(|offset| (start + offset) % len).collect()
}

/// Where the rotation cursor lands after a lease probed `probed` entries of
/// the window that started at `cursor`.
///
/// `probed` is the count of window entries the scan genuinely reached, which
/// is what makes the rotation honest: a lease that probed none leaves the
/// cursor where it was, and the next lease re-offers the same entries rather
/// than the set being silently skipped past.
pub(super) fn advanced_stale_cursor(len: usize, cursor: i64, probed: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    let start = cursor.rem_euclid(len as i64) as usize;
    ((start + probed) % len) as i64
}

/// Record a lease-time probe failure when the switch is on. Logs and
/// swallows a registry write error so a stuck DB row cannot fail the lease.
fn record_lease_probe_failure(store: &Store, repo: &str, workspace_id: &str, now_epoch_s: i64) -> Option<(u32, i64)> {
    match store.record_workspace_probe_backoff(repo, workspace_id, now_epoch_s, probe_backoff_secs) {
        Ok(info) => info,
        Err(db_err) => {
            eprintln!("warning: cube could not record probe backoff for `{workspace_id}`: {db_err}");
            None
        }
    }
}

fn maybe_record_lease_probe_failure(
    store: &Store,
    repo: &str,
    workspace_id: &str,
    now_epoch_s: i64,
    enabled: bool,
    err: &CubeError,
    scan_deadline_clamped: bool,
) -> Option<(u32, i64)> {
    if !enabled || probe_error_is_scan_budget_exhaustion(err, scan_deadline_clamped) {
        None
    } else {
        record_lease_probe_failure(store, repo, workspace_id, now_epoch_s)
    }
}

pub(super) fn run_workspace(
    command: WorkspaceCommand,
    database_path: Option<&Path>,
    runner: &dyn CommandRunner,
) -> Result<RunResult> {
    run_workspace_with_process_table(
        command,
        database_path,
        runner,
        &workspace_procs::SystemWorkspaceProcessTable,
    )
}

pub(super) fn run_workspace_with_process_table(
    command: WorkspaceCommand,
    database_path: Option<&Path>,
    runner: &dyn CommandRunner,
    process_table: &dyn workspace_procs::WorkspaceProcessTable,
) -> Result<RunResult> {
    let status_phase = match &command {
        WorkspaceCommand::Status { workspace } => Some(super::workspace_status::StatusPhase::start(
            "registry_open",
            Path::new(workspace),
        )),
        _ => None,
    };
    let mut store = if let Some(path) = database_path {
        Store::open_at(path)?
    } else {
        Store::open_default()?
    };

    drop(status_phase);

    match command {
        WorkspaceCommand::Lease {
            repo,
            task,
            prefer,
            allow_dirty,
            mut exclude,
            release_on_setup_failure,
        } => {
            let repo_record = store
                .get_repo(&repo)?
                .ok_or_else(|| CubeError::RepoNotFound(repo.clone()))?;

            let leased_at_epoch_s = current_epoch_s()?;
            // Kick a background pool-wide gc pass at most once per 24h.
            maybe_trigger_pool_gc(runner, process_table, &mut store, database_path, leased_at_epoch_s)?;
            // Kick detached low-priority op-log catch-up for idle free
            // workspaces when due, outside the repo lock and lease scan.
            let _ = super::idle_catchup::maybe_trigger(&store, database_path, leased_at_epoch_s);

            let mut maintenance = Some(JjGate::shared_for_database_with_runner(database_path, runner)?);
            let _lock = RepoLock::acquire(&repo_lock_path(&repo, database_path)?)?;
            let mut candidates = discover_workspaces(&repo_record)?;
            super::provision::sync_workspaces(runner, &mut store, database_path, &repo, &candidates)?;
            // Sweep any leases that have already exceeded their TTL so they
            // become claimable again. Audit each reclaimed lease before
            // doing anything else so the timeline shows the prior
            // holder/task — when a worker's `@` is observed to move
            // mid-flight, this is the first thing to grep.
            let expired = store.expire_stale_leases(&repo, leased_at_epoch_s)?;
            for swept in &expired {
                audit!(
                    database_path,
                    "lease.expired_reclaimed",
                    repo = repo,
                    workspace_id = swept.workspace_id,
                    prior_lease_id = swept.lease_id,
                    prior_holder = swept.holder.as_deref(),
                    prior_task = swept.task.as_deref(),
                    prior_leased_at_epoch_s = swept.leased_at_epoch_s,
                    prior_lease_expires_at_epoch_s = swept.lease_expires_at_epoch_s,
                );
            }
            // A free row, including one whose TTL just expired, can still
            // have a live holder. Never signal it or reset its working copy.
            let free = store.list_workspaces_filtered(&WorkspaceListFilter {
                repo: Some(&repo),
                // A row reserved for retention or repo cleanup is being worked
                // on by another cube process; its jj/sh subprocesses must not
                // be mistaken for a live holder, and this lease cannot select it.
                exclude_cleanup_marked: true,
                ..Default::default()
            })?;
            // One read of the process table covers every free workspace. A row
            // already quarantined stays quarantined, but quarantine reclaim
            // selects such rows, so an occupied one is still excluded here
            // (without rewriting its health or re-auditing it) to keep reclaim
            // from probing inside a live holder's working copy.
            let process_snapshot = ProcessSnapshot::capture(process_table);
            process_snapshot.warn_verification();
            for workspace in free.into_iter().filter(|w| w.state == WorkspaceState::Free) {
                let already_quarantined = workspace.health_status == Some(WorkspaceHealth::Quarantined);
                let phase = if expired.iter().any(|e| e.workspace_id == workspace.workspace_id) {
                    SweepPhase::Expire
                } else {
                    SweepPhase::Lease
                };
                let report = process_snapshot.inspect(&workspace.workspace_path);
                if is_occupied(&report) {
                    exclude.push(workspace.workspace_id.clone());
                    if already_quarantined {
                        continue;
                    }
                    store.update_workspace_health(&repo, &workspace.workspace_id, WorkspaceHealth::Quarantined)?;
                    audit!(
                        database_path,
                        "workspace.processes_quarantined",
                        repo = repo,
                        workspace_id = workspace.workspace_id,
                        phase = phase.as_str(),
                        processes = sweep_json(&report)
                    );
                    eprintln!(
                        "cube {}: {}: quarantined: {}",
                        phase.as_str(),
                        workspace.workspace_id,
                        report.survivor_summary()
                    );
                }
            }
            super::registration::quarantine_obsolete(
                &store,
                database_path,
                &repo_record,
                &mut candidates,
                if allow_dirty { prefer.as_deref() } else { None },
            )?;
            let expired_ids: Vec<String> = expired.iter().map(|e| e.workspace_id.clone()).collect();
            let expired_by_workspace_id: std::collections::HashMap<&str, &crate::store::ExpiredLease> =
                expired.iter().map(|e| (e.workspace_id.as_str(), e)).collect();
            // Self-heal any rows whose on-disk directory has been deleted
            // out from under cube. The repo lock is already held by this
            // lease call, so use the `_in_repo` variant that skips its own
            // locking. After expire_stale_leases above, any leased rows
            // whose lease has aged out are now `free`, and reconcile will
            // forget them too if their directory is also missing.
            reconcile_missing_workspaces_in_repo(runner, &mut store, database_path, &repo, leased_at_epoch_s)?;

            // Free space is an input to this call, not a side effect of it.
            // Reclaim-then-proceed: below the floor, compact every free
            // workspace for this repo (build output only, no network, bounded)
            // and re-measure. The lease itself is never refused for this —
            // reusing a workspace costs no disk. Only growing the pool is, and
            // only if compaction could not recover the shortfall; that refusal
            // lives in `auto_create_workspace` so both mint sites below are
            // covered by construction.
            let disk_relief = relieve_disk_pressure(
                &DiskPressureContext {
                    runner,
                    process_table,
                    store: &store,
                    database_path,
                },
                &repo,
                &repo_record.workspace_root,
                leased_at_epoch_s,
                Some(Instant::now() + DISK_PRESSURE_RECLAIM_BUDGET),
            );

            let lease_id = Uuid::new_v4().to_string();
            let holder = holder_identity();
            let lease_expires_at = Some(leased_at_epoch_s + DEFAULT_LEASE_TTL_SECS);

            // ── Dirty-recovery phase ────────────────────────────────────────
            // `--allow-dirty` (always paired with `--prefer`, enforced by
            // clap) reclaims the named workspace *with its working copy
            // intact* so a recovery re-dispatch can land back on the only
            // copy of a crashed worker's unpushed work. This deliberately
            // bypasses everything the normal path does to a dirty
            // workspace — it is NOT health-skipped, and the destructive
            // `jj git fetch && jj new main` reset is suppressed so the
            // uncommitted tree survives the lease.
            //
            // Unlike best-effort `--prefer`, this never silently falls
            // back to a fresh workspace: routing the recovering worker
            // away from the dirty tree is exactly the bug this flag
            // exists to fix (spinyfin/mono#963). If the named workspace
            // cannot be reclaimed as-is, fail loudly.
            if allow_dirty {
                let pref = prefer
                    .as_deref()
                    .expect("clap enforces --prefer when --allow-dirty is set");

                let target = store
                    .list_workspaces_filtered(&WorkspaceListFilter {
                        repo: Some(&repo),
                        workspace_id: Some(pref),
                        ..Default::default()
                    })?
                    .into_iter()
                    .next()
                    .ok_or_else(|| CubeError::WorkspaceNotFound(pref.to_string()))?;

                if target.state == WorkspaceState::Leased {
                    // Held by a live worker (or an unexpired lease). We must
                    // not stomp on it; the operator should force-release
                    // first if the holder is genuinely gone.
                    return Err(CubeError::InvalidArgument(format!(
                        "workspace `{pref}` is currently leased; cannot reclaim it dirty. \
                         Use `cube workspace force-release` first if the prior holder is gone."
                    )));
                }

                let occupancy = inspect_workspace_processes(process_table, &target.workspace_path);
                if is_occupied(&occupancy) {
                    return Err(CubeError::WorkspaceOccupied {
                        path: target.workspace_path.clone(),
                        processes: occupancy.survivor_summary(),
                    });
                }

                if !workspace_path_exists(&target) {
                    return Err(CubeError::WorkspaceNotFound(pref.to_string()));
                }
                // A directory with neither .jj/ nor .git/ holds no
                // recoverable work — there is nothing dirty to reclaim.
                if !target.workspace_path.join(".jj").is_dir() && !target.workspace_path.join(".git").is_dir() {
                    return Err(CubeError::InvalidArgument(format!(
                        "workspace `{pref}` has neither a .jj nor a .git directory; \
                         there is no in-flight work to reclaim with --allow-dirty."
                    )));
                }

                let mut workspace = store
                    .claim_specific_workspace(
                        &repo,
                        pref,
                        &holder,
                        &task,
                        &lease_id,
                        leased_at_epoch_s,
                        lease_expires_at,
                    )?
                    .ok_or_else(|| CubeError::NoAvailableWorkspace(repo.clone()))?;

                // The workspace is now claimed (state=leased) and exclusively
                // ours, so release the per-repo lock before the local jj probe
                // and setup below — none of that needs to serialize against
                // other leases, and holding the lock across it would let one
                // slow workspace wedge the whole repo pool.
                drop(_lock);

                // No reset: the working copy is handed over exactly as the
                // prior holder left it. Record whatever `@` currently is so
                // the registry's head_commit reflects the recovered state.
                let head_commit = current_workspace_commit(runner, database_path, &workspace.workspace_path)?;
                store.update_workspace_head_commit(&lease_id, Some(&head_commit))?;
                workspace.head_commit = Some(head_commit);

                // Positive recovery check. `--allow-dirty` says "hand me this
                // workspace without resetting it"; it does NOT establish that
                // there is still anything in it to recover. A workspace that
                // was already reset (by a release before the preservation
                // guard existed, by `--force-reset`, or by pool GC) is handed
                // over just as happily — and a caller that assumes recovery
                // succeeded because the lease succeeded will silently start
                // from an empty tree.
                //
                // So probe and report. `dirty_verified: false` is the signal
                // that cube could NOT recover the work and the caller must
                // fall back to its own artifact (the Boss engine's recovery
                // patch). No fetch here: an extra network round trip on the
                // recovery path is not worth it, and the verdict only turns on
                // the remote view when `@` is non-empty — in which case there
                // is demonstrably a working copy to hand back either way.
                let recovery_probe = read_head_status(
                    runner,
                    database_path,
                    &workspace.workspace_path,
                    &repo_record.main_branch,
                );
                let (dirty_verified, dirty_probe_error) = match &recovery_probe {
                    Ok(status) => (!status.is_reusable(), None),
                    Err(e) => {
                        eprintln!(
                            "warning: cube could not probe {} for recoverable state: {e}; \
                             reporting dirty_verified=false so the caller falls back rather than \
                             assuming a recovery that may not have happened",
                            workspace.workspace_id,
                        );
                        (false, Some(e.to_string()))
                    }
                };
                if !dirty_verified {
                    eprintln!(
                        "cube: reclaimed {} with --allow-dirty but its working copy holds no \
                         unrecovered work (dirty_verified=false); nothing was recovered in place.",
                        workspace.workspace_id,
                    );
                }

                audit!(
                    database_path,
                    "lease.acquired_dirty",
                    repo = workspace.repo,
                    workspace_id = workspace.workspace_id,
                    lease_id = lease_id,
                    holder = holder,
                    task = task,
                    head_commit = workspace.head_commit,
                    dirty_verified = dirty_verified,
                    dirty_head_change_id = recovery_probe.as_ref().ok().map(|s| s.head_change_id()),
                    dirty_unpushed_commits = recovery_probe.as_ref().ok().map(|s| s.unpushed_summary()),
                    dirty_probe_error = dirty_probe_error.as_deref(),
                );

                let setup_report = release_if_setup_not_run(
                    &store,
                    database_path,
                    &workspace,
                    &lease_id,
                    run_setup_for_lease(&store, runner, &workspace, false),
                )?;

                let lease_message = format!(
                    "Reclaimed {} (dirty) at {}.",
                    workspace.workspace_id,
                    workspace.workspace_path.display()
                );

                if let Some(failure) = setup_report.first_failure() {
                    let StepStatus::Failed { error, .. } = &failure.status else {
                        unreachable!("first_failure returned non-failure step");
                    };
                    return Err(CubeError::SetupStepFailed {
                        step: failure.id.clone(),
                        error: error.clone(),
                    });
                }

                let message = format_lease_message(&lease_message, &setup_report);
                return RunResult::new(
                    message,
                    json!({
                        "workspace": workspace,
                        "setup": setup_report,
                        "health_check": [json!({
                            "workspace_id": pref,
                            "allow_dirty": true,
                            "reset_skipped": true,
                            // Whether the workspace still held unrecovered work
                            // at reclaim time. See the probe above: `false`
                            // means cube recovered nothing and the caller must
                            // fall back to its own recovery artifact.
                            "dirty_verified": dirty_verified,
                            "dirty_head_change_id": recovery_probe
                                .as_ref()
                                .ok()
                                .map(|s| s.head_change_id().to_string()),
                            "dirty_unpushed_commits": recovery_probe
                                .as_ref()
                                .ok()
                                .map(|s| s.unpushed_summary()),
                            "dirty_probe_error": dirty_probe_error,
                        })],
                    }),
                );
            }

            // ── Health-scan phase ───────────────────────────────────────────
            // Before claiming any workspace, inspect a *bounded* set of free
            // candidates:
            //   - Clean → use immediately (update DB if stale-dirty)
            //   - DirtyWorkingCopy → skip and mark in the store so
            //     `cube workspace list` surfaces it
            //
            // The repo lock is held throughout, so no concurrent lease can
            // steal a workspace between the health check and the claim.
            //
            // ## Why this is bounded, and what "bounded" means here
            //
            // The registry already records each free workspace's health in
            // SQLite (`health_status`, plus `unhealthy_since_epoch_s`). This
            // scan used to ignore that and re-derive it from the filesystem
            // for *every* free workspace on *every* lease — an O(free pool)
            // serial walk of `jj status` calls whose answer was already
            // committed. On a pool whose free workspaces had all gone dirty
            // that cost ~17s per lease and produced 18,374
            // `workspace.health_check_skipped reason=dirty_working_copy`
            // events against 259 leases: every single probe re-confirmed a
            // fact the DB held, and the lease provisioned a fresh workspace at
            // the end regardless.
            //
            // So: the cached verdict is authoritative, and the scan is bounded
            // three ways —
            //   1. Workspaces cached as unhealthy are NOT probed, except for a
            //      small rotating revalidation window (see
            //      [`STALE_HEALTH_REVALIDATE_PER_LEASE`]) that a lease reaches
            //      only after its effective-free candidates come up empty.
            //      That window is opportunistic; pool GC's reconcile pass is
            //      what reliably un-sticks a cleaned-out-of-band workspace.
            //   2. At most [`LEASE_HEALTH_SCAN_MAX_PROBES`] live probes run.
            //   3. The whole scan stops at [`LEASE_HEALTH_SCAN_BUDGET`].
            // Hitting any bound is not a failure: provisioning is the designed
            // fallback and always succeeds for a reachable repo.
            //
            // Retention itself (why the cached-unhealthy set grows without
            // limit in the first place) is bounded separately by the pool GC's
            // aged-unhealthy reclaim, not here.
            let scan_started = Instant::now();
            let scan_deadline = scan_started + LEASE_HEALTH_SCAN_BUDGET;

            let pool_config = config::load_config().unwrap_or_default().pool;
            let probe_backoff_enabled = pool_config.lease_probe_backoff();
            let mru_ordering_enabled = pool_config.lease_mru_ordering();

            let effective_free = store.list_workspaces_filtered(&WorkspaceListFilter {
                repo: Some(&repo),
                effective_state: Some(EffectiveState::Free),
                exclude_cleanup_marked: true,
                ..Default::default()
            })?;

            // Free workspaces whose recent lease-time health probe timed out or
            // errored and whose exponential backoff has not yet expired. Skipped
            // until backoff expires or background maintenance clears them
            // (explicit `--prefer` still probes them).
            let effective_free_backed_off: Vec<String> = if probe_backoff_enabled {
                effective_free
                    .iter()
                    .filter(|w| is_probe_backed_off(w, leased_at_epoch_s))
                    .map(|w| w.workspace_id.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let eligible_free_raw: Vec<&WorkspaceRecord> = effective_free
                .iter()
                .filter(|w| !probe_backoff_enabled || !is_probe_backed_off(w, leased_at_epoch_s))
                .collect();

            // Prefer the most recently released healthy workspaces first (their
            // working copy is current so `jj status` is fast), with a persisted
            // per-repo rotation cursor breaking ties. Off switch restores the
            // legacy fixed `workspace_id` scan order.
            let free_cursor_key = free_health_cursor_key(&repo);
            let free_cursor = store.get_pool_metadata_i(&free_cursor_key).unwrap_or(None).unwrap_or(0);
            let ordered_eligible_free: Vec<&WorkspaceRecord> = if mru_ordering_enabled {
                order_effective_free(&eligible_free_raw, free_cursor)
            } else {
                eligible_free_raw
            };
            let eligible_free_ids: std::collections::HashSet<&str> =
                ordered_eligible_free.iter().map(|w| w.workspace_id.as_str()).collect();
            // Scan order includes currently backed-off free workspaces so the
            // loop can count them as `probe_backoff` skips. They are not
            // probed unless `--prefer` names them. Eligible-only MRU order
            // would hide those skips (main's pre-filter) and break catch-up's
            // health_scan accounting.
            let effective_free_refs: Vec<&WorkspaceRecord> = effective_free.iter().collect();
            let ordered_scan_free: Vec<&WorkspaceRecord> = if mru_ordering_enabled {
                order_effective_free(&effective_free_refs, free_cursor)
            } else {
                effective_free_refs
            };

            // Free workspaces whose cached health in the DB is dirty or
            // conflicted. These are NOT scanned wholesale any more; only the
            // rotating revalidation window below (and an explicit `--prefer`)
            // reaches them.
            let cached_unhealthy: Vec<WorkspaceRecord> = {
                let mut d = store.list_workspaces_filtered(&WorkspaceListFilter {
                    repo: Some(&repo),
                    effective_state: Some(EffectiveState::FreeDirty),
                    exclude_cleanup_marked: true,
                    ..Default::default()
                })?;
                let mut c = store.list_workspaces_filtered(&WorkspaceListFilter {
                    repo: Some(&repo),
                    effective_state: Some(EffectiveState::FreeConflicted),
                    exclude_cleanup_marked: true,
                    ..Default::default()
                })?;
                d.append(&mut c);
                d.sort_by(|a, b| a.workspace_id.cmp(&b.workspace_id));
                d
            };

            // Rotate the revalidation window across leases so the
            // cached-unhealthy set is covered evenly rather than the same few
            // entries being re-probed. The cursor is persisted per repo; a
            // failure to read or write it degrades to "start from the top",
            // never to a longer scan.
            //
            // It is advanced AFTER the scan, by the number of these entries
            // the scan actually probed — see `advanced_stale_cursor`. The scan
            // below orders effective-free candidates first and breaks at the
            // first clean one, so a lease frequently returns without reaching
            // this window at all; advancing up front (as this did originally)
            // silently skipped those entries and left an out-of-band-cleaned
            // workspace cached dirty indefinitely.
            let cursor_key = stale_health_cursor_key(&repo);
            let cursor = store.get_pool_metadata_i(&cursor_key).unwrap_or(None).unwrap_or(0);
            // Filter backed-off entries *before* slicing the window so a run
            // of backed-off rows at the cursor cannot pin rotation on the
            // same three ids for the whole backoff. The full cached-unhealthy
            // list is kept for `--prefer`, health_scan totals, and
            // ProvisioningContext.
            let revalidate_pool: Vec<&WorkspaceRecord> = cached_unhealthy
                .iter()
                .filter(|w| !probe_backoff_enabled || !is_probe_backed_off(w, leased_at_epoch_s))
                .collect();
            let revalidate_idx =
                stale_revalidation_window(revalidate_pool.len(), cursor, STALE_HEALTH_REVALIDATE_PER_LEASE);
            let revalidate: Vec<&WorkspaceRecord> = revalidate_idx.iter().map(|i| revalidate_pool[*i]).collect();
            // Which ids belong to the window, so the post-scan cursor advance
            // counts only those — a `--prefer` that happens to name a
            // cached-unhealthy workspace outside the window is an explicit
            // request, not a rotation step, and must not move the cursor.
            let revalidate_ids: std::collections::HashSet<&str> =
                revalidate.iter().map(|w| w.workspace_id.as_str()).collect();

            // All free candidates, used only so `--prefer` can name a
            // cached-unhealthy or backed-off workspace outside the default scan.
            let all_free: Vec<&WorkspaceRecord> = effective_free.iter().chain(cached_unhealthy.iter()).collect();

            // Ordering: the --prefer workspace first (from either category —
            // an explicit request always earns its probe), then ordered
            // eligible effective-free candidates, then this lease's
            // revalidation window (skipping backed-off entries).
            // Workspaces listed in --exclude are skipped entirely so the engine
            // can avoid re-offering a workspace it just refused (e.g. occupancy
            // guard) without looping forever on the same candidate.
            let ordered: Vec<&WorkspaceRecord> = {
                let mut queue: Vec<&WorkspaceRecord> = Vec::new();
                if let Some(pref) = prefer.as_deref()
                    && let Some(w) = all_free.iter().find(|w| w.workspace_id == pref)
                {
                    queue.push(w);
                }
                queue.extend(ordered_scan_free.iter().copied());
                queue.extend(revalidate.iter().copied());

                let mut v: Vec<&WorkspaceRecord> = Vec::new();
                for w in queue {
                    if !v.iter().any(|e| e.workspace_id == w.workspace_id) && !exclude.contains(&w.workspace_id) {
                        v.push(w);
                    }
                }
                v
            };

            let mut health_checks: Vec<serde_json::Value> = Vec::new();
            // Live probes actually performed, and how the scan ended.
            let mut probes = 0usize;
            let mut effective_free_probed = 0usize;
            let mut revalidations = 0usize;
            // Of those, the ones drawn from this lease's rotation window —
            // the only ones that may advance the persisted cursor.
            let mut window_revalidations = 0usize;
            let mut promoted_to_clean = 0usize;
            let mut scan_truncated: Option<&'static str> = None;
            // first clean workspace found
            let mut clean_candidate: Option<String> = None;
            // Free workspaces whose directory exists but has neither .jj/ nor
            // .git/ — husks holding no recoverable work. Collected as
            // (workspace_id, path) so the lease path can GC them and reuse the
            // freed slot rather than surfacing a "broken-empty" failure.
            let mut broken_empty: Vec<(String, PathBuf)> = Vec::new();
            // What this lease's own probes learned about each workspace they
            // found unusable, so a later reclaim of one of them (see
            // `reclaim_unhealthy_workspace_for_lease`) does not pay for a
            // second `jj status` to learn the same thing.
            let mut scan_probes: ScanProbes = ScanProbes::new();
            let pool_config = config::load_config().unwrap_or_default().pool;
            let backoff_enabled = pool_config.probe_timeout_backoff();
            let initial_backoff_secs = pool_config.probe_backoff_initial_secs();
            let active_backoffs = if backoff_enabled {
                store.active_probe_backoffs(&repo, leased_at_epoch_s)?
            } else {
                std::collections::HashMap::new()
            };
            let mut probe_backoff_skips = 0usize;
            let mut recorded_probe_timeout = false;
            let prefer_id = prefer.as_deref();
            let backoff_gate = |granted_full_budget: bool| ProbeBackoffGate {
                enabled: backoff_enabled,
                granted_full_budget,
                initial_secs: initial_backoff_secs,
            };

            for ws in &ordered {
                let ws_id = &ws.workspace_id;
                let timeout_backoff = active_backoffs.get(ws_id.as_str());
                let lease_backoff = probe_backoff_enabled && is_probe_backed_off(ws, leased_at_epoch_s);
                if prefer_id != Some(ws_id.as_str()) && (timeout_backoff.is_some() || lease_backoff) {
                    probe_backoff_skips += 1;
                    health_checks.push(json!({
                        "workspace_id": ws_id,
                        "skipped": true,
                        "reason": "probe_backoff",
                        "backoff_until_epoch_s": timeout_backoff
                            .map(|backoff| backoff.backoff_until_epoch_s)
                            .or(ws.probe_backoff_until_epoch_s),
                        "timeout_count": timeout_backoff.map(|backoff| backoff.timeout_count),
                    }));
                    continue;
                }
                if probes >= LEASE_HEALTH_SCAN_MAX_PROBES {
                    scan_truncated = Some("max_probes");
                    break;
                }
                if Instant::now() >= scan_deadline
                    || crate::app::jj::budgeted_timeout(Some(scan_deadline), LEASE_HEALTH_PROBE_BUDGET).is_none()
                {
                    scan_truncated = Some("time_budget");
                    break;
                }

                if !workspace_path_exists(ws) {
                    // Will be reconciled; skip for health-check purposes.
                    health_checks.push(json!({
                        "workspace_id": ws_id,
                        "skipped": true,
                        "reason": "directory_missing",
                    }));
                    continue;
                }

                probes += 1;
                if eligible_free_ids.contains(ws_id.as_str()) && prefer.as_deref() != Some(ws_id.as_str()) {
                    effective_free_probed += 1;
                }
                if matches!(
                    ws.health_status,
                    Some(WorkspaceHealth::Dirty) | Some(WorkspaceHealth::Conflicted)
                ) {
                    revalidations += 1;
                    if revalidate_ids.contains(ws_id.as_str()) {
                        window_revalidations += 1;
                    }
                }

                // Any error from check_workspace_health skips this workspace
                // rather than hard-failing the lease. Record backoff so the
                // next lease does not spend its budget on the same stuck
                // workspace until the backoff expires or background reconcile
                // clears it. A timeout caused by the remaining scan budget
                // (DeadlineExceeded, or CommandTimedOut after the scan
                // deadline clamped this probe) is budget exhaustion, not a
                // probe failure.
                let (probe_deadline, scan_deadline_clamped) =
                    lease_probe_deadline(Instant::now(), scan_deadline, LEASE_HEALTH_PROBE_BUDGET);
                let outcome = match check_workspace_health_within(
                    runner,
                    database_path,
                    &ws.workspace_path,
                    Some(probe_deadline),
                    LEASE_HEALTH_PROBE_BUDGET,
                ) {
                    Ok(o) => o,
                    Err(e) => {
                        let err_str = e.to_string();
                        let budget_exhausted = probe_error_is_scan_budget_exhaustion(&e, scan_deadline_clamped);
                        let backoff_info = maybe_record_lease_probe_failure(
                            &store,
                            &repo,
                            ws_id,
                            leased_at_epoch_s,
                            probe_backoff_enabled,
                            &e,
                            scan_deadline_clamped,
                        );
                        health_checks.push(json!({
                            "workspace_id": ws_id,
                            "health": "error",
                            "skipped": true,
                            "reason": "health_check_error",
                            "error": err_str,
                            "probe_failures": backoff_info.map(|(n, _)| n),
                            "probe_backoff_until_epoch_s": backoff_info.map(|(_, until)| until),
                        }));
                        audit!(
                            database_path,
                            "workspace.health_check_error",
                            repo = repo,
                            workspace_id = ws_id,
                            error = err_str,
                            probe_failures = backoff_info.map(|(n, _)| n),
                            probe_backoff_until_epoch_s = backoff_info.map(|(_, until)| until),
                        );
                        // A probe that never spawned (the scan ran out of
                        // budget) says nothing about this workspace.
                        if !budget_exhausted {
                            let _ = store.record_workspace_probe_failure(&repo, ws_id, leased_at_epoch_s);
                        }
                        if scan_should_truncate(&e, scan_deadline, scan_deadline_clamped) {
                            scan_truncated = Some("time_budget");
                            break;
                        }
                        if maybe_record_probe_timeout(
                            &mut store,
                            database_path,
                            &repo,
                            ws_id,
                            current_epoch_s().unwrap_or(leased_at_epoch_s),
                            backoff_gate(!scan_deadline_clamped),
                            &e,
                        )? {
                            recorded_probe_timeout = true;
                        }
                        continue;
                    }
                };
                match outcome {
                    WorkspaceHealthOutcome::Clean => {
                        let was_stale_dirty = matches!(
                            ws.health_status,
                            Some(WorkspaceHealth::Dirty) | Some(WorkspaceHealth::Conflicted)
                        );
                        let had_probe_backoff = ws.probe_failures > 0 || ws.probe_backoff_until_epoch_s.is_some();
                        health_checks.push(json!({
                            "workspace_id": ws_id,
                            "health": "clean",
                            "skipped": false,
                            "was_stale_dirty": was_stale_dirty,
                        }));
                        // If the workspace was previously marked unhealthy in the
                        // DB (stale dirty/conflicted), update the DB so
                        // subsequent `list` and GC passes see the correct state.
                        let _ = store.clear_workspace_probe_failure(&repo, ws_id);
                        if was_stale_dirty {
                            promoted_to_clean += 1;
                            store.update_workspace_health(&repo, ws_id, WorkspaceHealth::Clean)?;
                            audit!(
                                database_path,
                                "workspace.health_reconciled",
                                repo = repo,
                                workspace_id = ws_id,
                                prior_health = ws.health_status.map(|h| h.as_str()).unwrap_or("unknown"),
                                new_health = "clean",
                            );
                        } else if had_probe_backoff {
                            store.clear_workspace_probe_backoff(&repo, ws_id)?;
                            audit!(
                                database_path,
                                "workspace.health_reconciled",
                                repo = repo,
                                workspace_id = ws_id,
                                prior_health = "probe_backoff",
                                new_health = "clean",
                            );
                        } else {
                            let _ = store.clear_workspace_probe_backoff(&repo, ws_id);
                        }
                        clean_candidate = Some(ws_id.clone());
                        break;
                    }
                    WorkspaceHealthOutcome::StaleWorkingCopy(recovery_kind) => {
                        // Run `jj workspace update-stale` to recover the working
                        // copy, then retry the health check. If recovery or the
                        // retry fails, skip this workspace and record backoff so
                        // subsequent leases skip it instead of retrying every time.
                        let update_stale_inv = CommandInvocation {
                            cwd: ws.workspace_path.clone(),
                            program: "jj".to_string(),
                            args: vec!["workspace".to_string(), "update-stale".to_string()],
                            env: vec![],
                        };
                        match crate::app::jj::budgeted_timeout(Some(probe_deadline), LEASE_HEALTH_PROBE_BUDGET)
                            .ok_or_else(|| CubeError::DeadlineExceeded {
                                program: update_stale_inv.program.clone(),
                                args: update_stale_inv.args.clone(),
                            })
                            .and_then(|timeout| runner.run_with_timeout(&update_stale_inv, timeout))
                        {
                            Ok(_) => {
                                audit!(
                                    database_path,
                                    recovery_kind,
                                    workspace_path = ws.workspace_path.display().to_string(),
                                    repo = repo,
                                    workspace_id = ws_id,
                                );
                                match check_workspace_health_within(
                                    runner,
                                    database_path,
                                    &ws.workspace_path,
                                    Some(probe_deadline),
                                    LEASE_HEALTH_PROBE_BUDGET,
                                ) {
                                    Ok(WorkspaceHealthOutcome::Clean) => {
                                        let was_stale_dirty = matches!(
                                            ws.health_status,
                                            Some(WorkspaceHealth::Dirty) | Some(WorkspaceHealth::Conflicted)
                                        );
                                        let had_probe_backoff =
                                            ws.probe_failures > 0 || ws.probe_backoff_until_epoch_s.is_some();
                                        health_checks.push(json!({
                                            "workspace_id": ws_id,
                                            "health": "stale_recovered_clean",
                                            "skipped": false,
                                            "was_stale_dirty": was_stale_dirty,
                                        }));
                                        if was_stale_dirty {
                                            promoted_to_clean += 1;
                                            store.update_workspace_health(&repo, ws_id, WorkspaceHealth::Clean)?;
                                            audit!(
                                                database_path,
                                                "workspace.health_reconciled",
                                                repo = repo,
                                                workspace_id = ws_id,
                                                prior_health =
                                                    ws.health_status.map(|h| h.as_str()).unwrap_or("unknown"),
                                                new_health = "clean",
                                            );
                                        } else if had_probe_backoff {
                                            store.clear_workspace_probe_backoff(&repo, ws_id)?;
                                            audit!(
                                                database_path,
                                                "workspace.health_reconciled",
                                                repo = repo,
                                                workspace_id = ws_id,
                                                prior_health = "probe_backoff",
                                                new_health = "clean",
                                            );
                                        } else {
                                            let _ = store.clear_workspace_probe_backoff(&repo, ws_id);
                                        }
                                        clean_candidate = Some(ws_id.clone());
                                        break;
                                    }
                                    Ok(other) => {
                                        let reason = match &other {
                                            WorkspaceHealthOutcome::DirtyWorkingCopy => "dirty_after_stale_recovery",
                                            WorkspaceHealthOutcome::StaleWorkingCopy(_) => "still_stale_after_recovery",
                                            WorkspaceHealthOutcome::BrokenEmpty => "broken_empty_after_stale_recovery",
                                            WorkspaceHealthOutcome::Clean => unreachable!(),
                                        };
                                        let backoff_info = match &other {
                                            WorkspaceHealthOutcome::DirtyWorkingCopy => {
                                                store.update_workspace_health(&repo, ws_id, WorkspaceHealth::Dirty)?;
                                                scan_probes.insert(ws_id.clone());
                                                None
                                            }
                                            WorkspaceHealthOutcome::StaleWorkingCopy(_) if probe_backoff_enabled => {
                                                record_lease_probe_failure(&store, &repo, ws_id, leased_at_epoch_s)
                                            }
                                            _ => None,
                                        };
                                        health_checks.push(json!({
                                            "workspace_id": ws_id,
                                            "health": "stale",
                                            "skipped": true,
                                            "reason": reason,
                                            "probe_failures": backoff_info.map(|(n, _)| n),
                                            "probe_backoff_until_epoch_s": backoff_info.map(|(_, until)| until),
                                        }));
                                        audit!(
                                            database_path,
                                            "workspace.health_check_skipped",
                                            repo = repo,
                                            workspace_id = ws_id,
                                            reason = reason,
                                            probe_failures = backoff_info.map(|(n, _)| n),
                                            probe_backoff_until_epoch_s = backoff_info.map(|(_, until)| until),
                                        );
                                    }
                                    Err(e) => {
                                        let err_str = e.to_string();
                                        let backoff_info = maybe_record_lease_probe_failure(
                                            &store,
                                            &repo,
                                            ws_id,
                                            leased_at_epoch_s,
                                            probe_backoff_enabled,
                                            &e,
                                            scan_deadline_clamped,
                                        );
                                        health_checks.push(json!({
                                            "workspace_id": ws_id,
                                            "health": "stale",
                                            "skipped": true,
                                            "reason": "health_check_failed_after_stale_recovery",
                                            "error": err_str,
                                            "probe_failures": backoff_info.map(|(n, _)| n),
                                            "probe_backoff_until_epoch_s": backoff_info.map(|(_, until)| until),
                                        }));
                                        audit!(
                                            database_path,
                                            "workspace.health_check_skipped",
                                            repo = repo,
                                            workspace_id = ws_id,
                                            reason = "health_check_failed_after_stale_recovery",
                                            error = err_str,
                                            probe_failures = backoff_info.map(|(n, _)| n),
                                            probe_backoff_until_epoch_s = backoff_info.map(|(_, until)| until),
                                        );
                                        if scan_should_truncate(&e, scan_deadline, scan_deadline_clamped) {
                                            scan_truncated = Some("time_budget");
                                            break;
                                        }
                                        if maybe_record_probe_timeout(
                                            &mut store,
                                            database_path,
                                            &repo,
                                            ws_id,
                                            current_epoch_s().unwrap_or(leased_at_epoch_s),
                                            backoff_gate(!scan_deadline_clamped),
                                            &e,
                                        )? {
                                            recorded_probe_timeout = true;
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let err_str = e.to_string();
                                let backoff_info = maybe_record_lease_probe_failure(
                                    &store,
                                    &repo,
                                    ws_id,
                                    leased_at_epoch_s,
                                    probe_backoff_enabled,
                                    &e,
                                    scan_deadline_clamped,
                                );
                                health_checks.push(json!({
                                    "workspace_id": ws_id,
                                    "health": "stale",
                                    "skipped": true,
                                    "reason": "stale_recovery_failed",
                                    "error": err_str,
                                    "probe_failures": backoff_info.map(|(n, _)| n),
                                    "probe_backoff_until_epoch_s": backoff_info.map(|(_, until)| until),
                                }));
                                audit!(
                                    database_path,
                                    "workspace.health_check_skipped",
                                    repo = repo,
                                    workspace_id = ws_id,
                                    reason = "stale_recovery_failed",
                                    error = err_str,
                                    probe_failures = backoff_info.map(|(n, _)| n),
                                    probe_backoff_until_epoch_s = backoff_info.map(|(_, until)| until),
                                );
                                if scan_should_truncate(&e, scan_deadline, scan_deadline_clamped) {
                                    scan_truncated = Some("time_budget");
                                    break;
                                }
                                if maybe_record_probe_timeout(
                                    &mut store,
                                    database_path,
                                    &repo,
                                    ws_id,
                                    current_epoch_s().unwrap_or(leased_at_epoch_s),
                                    backoff_gate(!scan_deadline_clamped),
                                    &e,
                                )? {
                                    recorded_probe_timeout = true;
                                }
                            }
                        }
                    }
                    WorkspaceHealthOutcome::DirtyWorkingCopy => {
                        health_checks.push(json!({
                            "workspace_id": ws_id,
                            "health": "dirty",
                            "skipped": true,
                            "reason": "dirty_working_copy",
                        }));
                        // `update_workspace_health` also clears the probe-fail
                        // clock: `jj status` completed, even if the tree is dirty.
                        store.update_workspace_health(&repo, ws_id, WorkspaceHealth::Dirty)?;
                        scan_probes.insert(ws_id.clone());
                        audit!(
                            database_path,
                            "workspace.health_check_skipped",
                            repo = repo,
                            workspace_id = ws_id,
                            reason = "dirty_working_copy",
                        );
                    }
                    WorkspaceHealthOutcome::BrokenEmpty => {
                        let ws_path_str = ws.workspace_path.display().to_string();
                        health_checks.push(json!({
                            "workspace_id": ws_id,
                            "workspace_path": ws_path_str,
                            "health": "broken_empty",
                            "has_git": false,
                            "has_jj": false,
                            "skipped": true,
                            "reason": "neither_git_nor_jj",
                        }));
                        broken_empty.push((ws_id.clone(), ws.workspace_path.clone()));
                        audit!(
                            database_path,
                            "workspace.broken_empty",
                            repo = repo,
                            workspace_id = ws_id,
                            workspace_path = ws_path_str,
                        );
                    }
                }
            }

            // Advance the rotation cursor by what this lease genuinely
            // revalidated, now that the scan is over and that number is known.
            // A lease that never reached the window leaves the cursor where it
            // was, so the next lease re-offers the same entries instead of the
            // set being skipped past unprobed.
            if window_revalidations > 0 {
                let next_cursor = advanced_stale_cursor(revalidate_pool.len(), cursor, window_revalidations);
                if let Err(e) = store.set_pool_metadata_i(&cursor_key, next_cursor) {
                    eprintln!("warning: cube could not persist the health revalidation cursor for `{repo}`: {e}");
                }
            }
            if mru_ordering_enabled && effective_free_probed > 0 {
                let next_free_cursor = advance_free_cursor(free_cursor, effective_free_probed);
                if let Err(e) = store.set_pool_metadata_i(&free_cursor_key, next_free_cursor) {
                    eprintln!("warning: cube could not persist the free health scan cursor for `{repo}`: {e}");
                }
            }

            // One aggregate event for the whole scan, instead of one per
            // candidate. The per-candidate `workspace.health_check_skipped`
            // events above still fire for workspaces this lease actually
            // probed — they are now bounded to LEASE_HEALTH_SCAN_MAX_PROBES
            // per lease rather than one per free workspace, which is what
            // turned the audit log into 18k rows of the same fact.
            let scan_elapsed_ms = scan_started.elapsed().as_millis() as u64;
            let scan_outcome = if clean_candidate.is_some() { "clean" } else { "none" };
            audit!(
                database_path,
                "workspace.health_scan",
                repo = repo,
                effective_free = effective_free.len(),
                probe_backed_off = effective_free_backed_off.len(),
                cached_unhealthy = cached_unhealthy.len(),
                trusted_cache_skips = cached_unhealthy.len().saturating_sub(revalidations),
                probed = probes,
                probe_backoff_skips = probe_backoff_skips,
                revalidated = revalidations,
                revalidation_window = revalidate_idx.len(),
                window_revalidated = window_revalidations,
                promoted_to_clean = promoted_to_clean,
                truncated = scan_truncated,
                elapsed_ms = scan_elapsed_ms,
                outcome = scan_outcome,
            );
            let scan_summary = json!({
                "effective_free": effective_free.len(),
                "probe_backed_off": effective_free_backed_off.len(),
                "cached_unhealthy": cached_unhealthy.len(),
                "trusted_cache_skips": cached_unhealthy.len().saturating_sub(revalidations),
                "probed": probes,
                "probe_backoff_skips": probe_backoff_skips,
                "max_probes": LEASE_HEALTH_SCAN_MAX_PROBES,
                "revalidated": revalidations,
                "revalidation_window": revalidate_idx.len(),
                "window_revalidated": window_revalidations,
                "promoted_to_clean": promoted_to_clean,
                "truncated": scan_truncated,
                "elapsed_ms": scan_elapsed_ms,
                "outcome": scan_outcome,
            });

            // Decide which workspace to use: prefer clean, then a quarantined one
            // that can be verifiably reclaimed, otherwise auto-create a fresh
            // one. No pool state (dirty, husk, occupied) is ever a hard stop —
            // cube always provisions new capacity for a reachable repo.
            let mut chosen_id = clean_candidate;

            // Growing the pool is the last resort, not the first: a quarantined
            // workspace nobody is working in is perfectly good capacity, and
            // minting instead of reclaiming it is how the pool grew to hundreds
            // of permanently ineligible entries. The reclaim is verified (see
            // `reclaim_quarantined_workspace`), so one whose `@` still holds an
            // unpushed working copy stays quarantined and we do mint.
            if chosen_id.is_none() {
                match reclaim_quarantined_workspace(
                    runner,
                    &store,
                    database_path,
                    &repo,
                    &repo_record.main_branch,
                    &exclude,
                    Some(Instant::now() + QUARANTINE_RECLAIM_BUDGET),
                ) {
                    Ok(Some(reclaimed_id)) => {
                        health_checks.push(json!({
                            "workspace_id": reclaimed_id,
                            "health": "quarantine_reclaimed",
                            "skipped": false,
                        }));
                        chosen_id = Some(reclaimed_id);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("cube: quarantine reclaim: scan failed, provisioning instead: {e}");
                    }
                }
            }

            // Still nothing: before growing the pool, reclaim a free workspace
            // the registry holds as dirty or conflicted (released with
            // unpushed work preserved, returned by an expired lease, or
            // tainted by a store-wide bookmark conflict). Any unpushed work is
            // salvaged first; a candidate that cannot be salvaged is left
            // exactly as it was. Workspaces whose lease expired in this very
            // call are not candidates: the reset guard below refuses them.
            let mut lease_reclaim_report = None;
            let mut lease_reclaim_undo: Option<ReclaimUndo> = None;
            if chosen_id.is_none() {
                match reclaim_unhealthy_workspace_for_lease(
                    runner,
                    &store,
                    database_path,
                    &repo,
                    &repo_record.main_branch,
                    &scan_probes,
                    &ReclaimLimits {
                        exclude: &exclude,
                        expired_this_call: &expired_ids,
                        now_epoch_s: leased_at_epoch_s,
                        deadline: Some(Instant::now() + LEASE_UNHEALTHY_RECLAIM_BUDGET),
                    },
                ) {
                    Ok((reclaimed, report)) => {
                        if let Some(reclaimed) = reclaimed {
                            health_checks.push(json!({
                                "workspace_id": reclaimed.workspace_id,
                                "health": "unhealthy_reclaimed",
                                "skipped": false,
                            }));
                            lease_reclaim_undo = Some(reclaimed.undo);
                            chosen_id = Some(reclaimed.workspace_id);
                        }
                        lease_reclaim_report = Some(report);
                    }
                    Err(e) => {
                        eprintln!("cube: unhealthy reclaim: scan failed, provisioning instead: {e}");
                    }
                }
            }

            // A claim can still be refused (a cleanup began on the row after
            // the scan listed it); that is a reason to provision, not an error.
            let claimed_chosen = match chosen_id {
                Some(ws_id) => store
                    .claim_specific_workspace(
                        &repo,
                        &ws_id,
                        &holder,
                        &task,
                        &lease_id,
                        leased_at_epoch_s,
                        lease_expires_at,
                    )?
                    .map(|ws| (ws, ws_id)),
                None => None,
            };
            if claimed_chosen.is_none()
                && let Some(undo) = lease_reclaim_undo.take()
            {
                undo.roll_back(&store, database_path, "claim_refused");
            }
            let (mut workspace, mut was_auto_created) = if let Some((ws, _ws_id)) = claimed_chosen {
                (ws, false)
            } else {
                // No clean or repairable workspace. Self-heal any broken-empty
                // husks first: a directory with neither .jj/ nor .git/ holds no
                // recoverable work, so delete it and free its slot instead of
                // surfacing it to the caller. A husk must never be a reason to
                // deny a lease for a reachable repo (issue #845 part 2b).
                for (ws_id, ws_path) in &broken_empty {
                    if gc_broken_empty_workspace(process_table, &mut store, database_path, &repo, ws_id, ws_path)? {
                        let husk = unregistered_record(&repo, ws_id, ws_path.clone());
                        retire_registration(runner, &store, database_path, &husk);
                        candidates.retain(|c| &c.workspace_id != ws_id);
                    }
                }

                // Pool is empty, fully leased, only had broken-empty husks
                // (now GC'd), or every free slot is dirty or conflicted and
                // the lease-time reclaim could not salvage any of them: grow
                // the pool by one. Those slots are left untouched. The pool is an
                // optimisation (reuse a known-good checkout), never a hard
                // cap — a lease for a reachable repo always succeeds.
                //
                // That still holds, and no count of workspaces can change it.
                // What bounds the pool's disk is reclamation (the free-workspace
                // high-water mark and build-artifact compaction in
                // `crate::app::reclaim`), applied by GC after the fact rather
                // than by refusing anyone here. The single exception is a
                // volume below its free-space floor that compaction could not
                // recover — a fact about the host, not the pool — which
                // `auto_create_workspace` surfaces loudly.
                // Say why, before growing: for every free workspace, the
                // reason this lease did not use it.
                report_provisioning(
                    database_path,
                    &ProvisioningContext::builder()
                        .repo(&repo)
                        .path(ProvisionPath::NoEligibleFree)
                        .effective_free(&effective_free)
                        .cached_unhealthy(&cached_unhealthy)
                        .exclude(&exclude)
                        .probe_backed_off(&effective_free_backed_off)
                        .probes(probes)
                        .maybe_scan_truncated(scan_truncated)
                        .health_checks(&health_checks)
                        .maybe_reclaim(lease_reclaim_report.as_ref())
                        .build(),
                );
                let new_candidate =
                    auto_create_workspace(runner, database_path, &repo_record, &candidates, &mut maintenance)?;
                let new_id = new_candidate.workspace_id.clone();
                candidates.push(new_candidate);
                super::provision::sync_workspaces(runner, &mut store, database_path, &repo, &candidates)?;
                // Claim the workspace we just created by id. A generic claim
                // could otherwise grab a leftover free-but-dirty workspace and
                // destructively reset it — the free dirty slots the reclaim
                // could not salvage are left untouched.
                let ws = store
                    .claim_specific_workspace(
                        &repo,
                        &new_id,
                        &holder,
                        &task,
                        &lease_id,
                        leased_at_epoch_s,
                        lease_expires_at,
                    )?
                    .ok_or_else(|| CubeError::NoAvailableWorkspace(repo.clone()))?;
                (ws, true)
            };

            if !workspace_path_exists(&workspace) {
                // Reconcile above should have caught this on the pre-claim
                // pass, but a concurrent `rm -rf` between reconcile and
                // claim can still land here. Drop the row and surface a
                // warning so the operator sees what happened.
                eprintln!(
                    "warning: cube workspace `{}/{}` directory disappeared between reconcile \
                     and claim at {}; dropping the dangling registry row",
                    workspace.repo,
                    workspace.workspace_id,
                    workspace.workspace_path.display(),
                );
                audit!(
                    database_path,
                    "workspace.dir_missing_reconciled",
                    repo = workspace.repo,
                    workspace_id = workspace.workspace_id,
                    workspace_path = workspace.workspace_path.display().to_string(),
                    prior_state = workspace.state.as_str(),
                    lease_id = lease_id,
                );
                retire_registration(runner, &store, database_path, &workspace);
                store.forget_workspace(&workspace.repo, &workspace.workspace_id)?;
                return Err(CubeError::NoAvailableWorkspace(repo));
            }

            // ── Critical section ends here ──────────────────────────────────
            // The workspace is claimed (state=leased) and exclusively ours.
            // Release the per-repo lock before the network-bound reset/resume
            // and setup below: those operate only on this one workspace, and
            // the bounded lease TTL (24h) far exceeds the bounded reset, so no
            // concurrent lease can expire-and-reclaim it mid-reset. Holding
            // the lock across `jj git fetch` is exactly what let one stalled
            // workspace wedge every other lease/release for the repo.
            drop(_lock);
            if recorded_probe_timeout {
                let now = current_epoch_s().unwrap_or(leased_at_epoch_s);
                let _ = super::idle_catchup::maybe_trigger(&store, database_path, now);
            }

            // Recheck after claiming, before any reset or setup mutation.
            let occupancy = inspect_workspace_processes(process_table, &workspace.workspace_path);
            if sweep_is_noteworthy(&occupancy, SweepPhase::Lease) {
                audit!(
                    database_path,
                    "workspace.processes_inspected",
                    workspace_id = workspace.workspace_id,
                    phase = "lease",
                    processes = sweep_json(&occupancy)
                );
            }

            // If the workspace we just claimed was reclaimed-from-expired
            // in this lease call, guard the reset: a destructive
            // `jj new <main>` against a workspace whose prior lease
            // holder is still active would silently destroy their
            // working copy. This is exactly the race Worf reported on
            // 2026-05-12 ("`@` got re-pointed at unrelated commits").
            //
            // Auto-created workspaces just came out of `jj git clone`,
            // so there is no prior worker's `@` to protect — skip the
            // guard in that case to avoid spurious refusals after the
            // reconcile-and-replace path discards a dangling row.
            let prior_expired = if was_auto_created {
                None
            } else {
                expired_by_workspace_id.get(workspace.workspace_id.as_str()).copied()
            };
            let reset_result = if !is_occupied(&occupancy) {
                reset_workspace_guarded(
                    runner,
                    database_path,
                    &workspace.workspace_path,
                    &repo_record.main_branch,
                    prior_expired,
                )
            } else {
                Err(CubeError::WorkspaceOccupied {
                    path: workspace.workspace_path.clone(),
                    processes: occupancy.survivor_summary(),
                })
            };
            if let Err(error) = reset_result {
                let (refused_prior_lease_id, refused_prior_holder, quarantine_reason) = match error {
                    CubeError::LeaseExpiredWorkspaceDirty {
                        prior_lease_id,
                        prior_holder,
                        ..
                    } => (prior_lease_id, prior_holder, DIRTY_RECLAIM_QUARANTINE_REASON.to_owned()),
                    CubeError::WorkspaceOccupied { processes, .. } => {
                        (String::new(), String::new(), format!("live processes: {processes}"))
                    }
                    error => {
                        let report = sweep_workspace_processes(
                            process_table,
                            &workspace.workspace_id,
                            &workspace.workspace_path,
                            SweepPhase::SetupFailed,
                        );
                        audit!(
                            database_path,
                            "workspace.processes_reaped",
                            workspace_id = workspace.workspace_id,
                            phase = "setup_failed",
                            processes = sweep_json(&report)
                        );
                        let _ = store.release_workspace(&lease_id, Some("lease_setup_failed"));
                        if let Some(undo) = &lease_reclaim_undo {
                            undo.roll_back(&store, database_path, "reset_failed");
                        }
                        return Err(error);
                    }
                };

                // The health check a few hundred lines up only tests for
                // uncommitted *file* changes (`jj status`'s "Working copy
                // changes:" section); the guard above tests a stricter
                // condition (`@` empty AND its parent is `main`). A
                // workspace whose prior expired-lease holder ran `jj
                // describe` (committing their WIP) but never pushed can
                // pass the health check as Clean yet still fail the guard
                // above — so a workspace can pass selection and still hit
                // this refusal. No pool state is ever allowed to hard-fail
                // a lease call for a reachable repo (see "No pool state
                // ... is ever a hard stop" above), so: durably quarantine
                // this workspace — unlike `prior_expired` above (which only
                // guards this one lease call), the quarantine health status
                // persists across the release below and blocks every later
                // lease call from selecting it — and fall back to a
                // freshly auto-created workspace, which can never trip
                // this guard (a brand new `jj workspace add` has no prior
                // holder's work to protect, so `prior_expired` is always
                // `None` for it below — this cannot recurse).
                store.quarantine_workspace(&lease_id, &quarantine_reason)?;
                let quarantine_event = if !is_occupied(&occupancy) {
                    "workspace.dirty_reclaim_quarantined"
                } else {
                    "workspace.processes_quarantined"
                };
                audit!(
                    database_path,
                    quarantine_event,
                    repo = workspace.repo,
                    workspace_id = workspace.workspace_id,
                    prior_lease_id = refused_prior_lease_id,
                    prior_holder = refused_prior_holder,
                    reason = quarantine_reason,
                    phase = "lease",
                    processes = sweep_json(&occupancy),
                );

                report_provisioning(
                    database_path,
                    &ProvisioningContext::builder()
                        .repo(&repo)
                        .path(ProvisionPath::ResetRefused)
                        .effective_free(&effective_free)
                        .cached_unhealthy(&cached_unhealthy)
                        .exclude(&exclude)
                        .probe_backed_off(&effective_free_backed_off)
                        .probes(probes)
                        .maybe_scan_truncated(scan_truncated)
                        .health_checks(&health_checks)
                        .maybe_reclaim(lease_reclaim_report.as_ref())
                        .refused(&workspace.workspace_id)
                        .build(),
                );

                let retry_lock = RepoLock::acquire(&repo_lock_path(&repo, database_path)?)?;
                let mut retry_candidates = discover_workspaces(&repo_record)?;
                super::registration::quarantine_obsolete(
                    &store,
                    database_path,
                    &repo_record,
                    &mut retry_candidates,
                    None,
                )?;
                super::provision::sync_workspaces(runner, &mut store, database_path, &repo, &retry_candidates)?;
                let new_candidate =
                    auto_create_workspace(runner, database_path, &repo_record, &retry_candidates, &mut maintenance)?;
                let new_id = new_candidate.workspace_id.clone();
                retry_candidates.push(new_candidate);
                super::provision::sync_workspaces(runner, &mut store, database_path, &repo, &retry_candidates)?;
                workspace = store
                    .claim_specific_workspace(
                        &repo,
                        &new_id,
                        &holder,
                        &task,
                        &lease_id,
                        leased_at_epoch_s,
                        lease_expires_at,
                    )?
                    .ok_or_else(|| CubeError::NoAvailableWorkspace(repo.clone()))?;
                was_auto_created = true;

                if !workspace_path_exists(&workspace) {
                    eprintln!(
                        "warning: cube workspace `{}/{}` directory disappeared between provisioning \
                         and claim at {}; dropping the dangling registry row",
                        workspace.repo,
                        workspace.workspace_id,
                        workspace.workspace_path.display(),
                    );
                    retire_registration(runner, &store, database_path, &workspace);
                    store.forget_workspace(&workspace.repo, &workspace.workspace_id)?;
                    return Err(CubeError::NoAvailableWorkspace(repo));
                }
                drop(retry_lock);

                if let Err(error) = reset_workspace_guarded(
                    runner,
                    database_path,
                    &workspace.workspace_path,
                    &repo_record.main_branch,
                    None,
                ) {
                    let report = sweep_workspace_processes(
                        process_table,
                        &workspace.workspace_id,
                        &workspace.workspace_path,
                        SweepPhase::SetupFailed,
                    );
                    audit!(
                        database_path,
                        "workspace.processes_reaped",
                        workspace_id = workspace.workspace_id,
                        phase = "setup_failed",
                        processes = sweep_json(&report)
                    );
                    let _ = store.release_workspace(&lease_id, Some("lease_setup_failed"));
                    return Err(error);
                }
            }

            let head_commit = current_workspace_commit(runner, database_path, &workspace.workspace_path)?;
            store.update_workspace_head_commit(&lease_id, Some(&head_commit))?;
            workspace.head_commit = Some(head_commit);

            audit!(
                database_path,
                "lease.acquired",
                repo = workspace.repo,
                workspace_id = workspace.workspace_id,
                lease_id = lease_id,
                holder = holder,
                task = task,
                head_commit = workspace.head_commit,
                was_auto_created = was_auto_created,
            );

            // Defense-in-depth (issue #1174): keep Boss/host infra files —
            // an empty `logs/<workspace>.log`, the engine's `.boss/` scratch
            // dir — out of the worker's jj snapshot so they never get
            // committed into a PR. Done before setup runs, so a setup step
            // that drops such a file is already covered.
            ensure_boss_infra_excluded(&workspace.workspace_path, &workspace.workspace_id);

            let setup_report = release_if_setup_not_run(
                &store,
                database_path,
                &workspace,
                &lease_id,
                run_setup_for_lease(&store, runner, &workspace, true),
            )?;

            let lease_message = format!(
                "Leased {} at {}.",
                workspace.workspace_id,
                workspace.workspace_path.display()
            );

            if let Some(failure) = setup_report.first_failure() {
                let StepStatus::Failed { error, .. } = &failure.status else {
                    unreachable!("first_failure returned non-failure step");
                };
                if release_on_setup_failure {
                    // Fail-closed for the engine (the anaplian failure-mode A
                    // leak): a setup failure the caller can't repair must not
                    // leave a leased-but-unusable workspace stranded — cube
                    // granted the lease, a setup step exited non-zero, and the
                    // caller never learned the lease id to release it. Hand the
                    // workspace straight back (force-release skips the reset;
                    // the next lease resets and re-runs setup), then surface the
                    // original setup error with nothing left leased.
                    let report = sweep_workspace_processes(
                        process_table,
                        &workspace.workspace_id,
                        &workspace.workspace_path,
                        SweepPhase::SetupFailed,
                    );
                    audit!(
                        database_path,
                        "workspace.processes_reaped",
                        repo = workspace.repo,
                        workspace_id = workspace.workspace_id,
                        phase = "setup_failed",
                        processes = sweep_json(&report)
                    );
                    match store.force_release_lease(&lease_id, Some("setup_failed")) {
                        Ok(_) => audit!(
                            database_path,
                            "lease.released_on_setup_failure",
                            repo = workspace.repo,
                            workspace_id = workspace.workspace_id,
                            lease_id = lease_id,
                            failed_step = failure.id,
                        ),
                        Err(release_err) => {
                            // Best-effort: still surface the original setup
                            // failure even if the compensating release fails,
                            // but make the release failure visible.
                            eprintln!(
                                "warning: failed to release lease {lease_id} after setup step `{}` failed: {release_err}",
                                failure.id,
                            );
                        }
                    }
                }
                // Default (interactive) behavior: the lease is retained so the
                // workspace can be repaired via `cube workspace setup` or
                // released explicitly. The error surfaces the failed step so
                // callers can decide how to recover.
                return Err(CubeError::SetupStepFailed {
                    step: failure.id.clone(),
                    error: error.clone(),
                });
            }

            let message = format_lease_message(&lease_message, &setup_report);
            let payload = json!({
                "workspace": workspace,
                "setup": setup_report,
                "health_check": health_checks,
                "health_scan": scan_summary,
                // Present only when the scan found nothing usable and the
                // lease tried to reclaim a cached-unhealthy workspace.
                "unhealthy_reclaim": lease_reclaim_report.as_ref().map(|r| r.to_json()),
                // Present only when this lease found the volume below its
                // free-space floor and reclaimed. Absent is the normal case
                // and means "there was nothing to relieve".
                "disk_pressure": disk_relief.as_ref().map(|r| r.lease_summary()),
            });
            drop(maintenance);
            RunResult::new(message, payload)
        }
        WorkspaceCommand::Release {
            workspace,
            lease,
            repo,
            reason,
            keep_dirty,
            force_reset,
        } => {
            let release_started = Instant::now();
            let lease = resolve_release_lease(&mut store, workspace, lease, repo)?;
            let workspace = store
                .get_workspace_by_lease(&lease)?
                .ok_or_else(|| CubeError::LeaseNotFound(lease.clone()))?;

            // Missing-dir handling mutates the registry, so it needs the lock;
            // take it only for that and return.
            if !workspace_path_exists(&workspace) {
                let _lock = RepoLock::acquire(&repo_lock_path(&workspace.repo, database_path)?)?;
                eprintln!(
                    "warning: cube workspace `{}/{}` directory is missing at {}; \
                     removing the dangling registry row instead of running release reset",
                    workspace.repo,
                    workspace.workspace_id,
                    workspace.workspace_path.display(),
                );
                audit!(
                    database_path,
                    "workspace.dir_missing_reconciled",
                    repo = workspace.repo,
                    workspace_id = workspace.workspace_id,
                    workspace_path = workspace.workspace_path.display().to_string(),
                    prior_state = workspace.state.as_str(),
                    lease_id = lease,
                );
                retire_registration(runner, &store, database_path, &workspace);
                store.forget_workspace(&workspace.repo, &workspace.workspace_id)?;
                return Err(CubeError::LeaseNotFound(lease));
            }

            // Nothing the lease's holder started may outlive the lease. Kill
            // whatever is still running inside the workspace (see
            // `process_guard`) before the reset below rewrites the tree under
            // it, and before the slot is handed to the next holder. The sweep
            // never blocks the release: survivors are logged and audited.
            let process_sweep = sweep_workspace_processes(
                process_table,
                &workspace.workspace_id,
                &workspace.workspace_path,
                SweepPhase::Release,
            );
            if sweep_is_noteworthy(&process_sweep, SweepPhase::Release) {
                audit!(
                    database_path,
                    "workspace.processes_reaped",
                    repo = workspace.repo,
                    workspace_id = workspace.workspace_id,
                    lease_id = lease,
                    phase = "release",
                    processes = sweep_json(&process_sweep),
                );
            }

            // Reset the workspace OUTSIDE the per-repo lock. This is the
            // root-cause fix: the workspace is still `leased` (so no concurrent
            // lease can claim it) and its TTL (24h) far exceeds the now-bounded
            // reset, so running `jj git fetch && jj new <main>` here cannot be
            // raced — and a stalled remote can no longer hold the lock and
            // wedge every other lease/release for the repo. A failed or
            // timed-out reset degrades to "release the lease anyway, mark the
            // workspace dirty" instead of blocking the release.
            let mut reset_error: Option<ReleaseResetError> = None;
            let mut used_cached_upstream = false;
            // Set when the release-time reuse guard refused the destructive
            // reset because `@` still holds work that exists on no remote.
            let mut preserved: Option<PreservedWorkingCopy> = None;
            let reset_started = Instant::now();
            if !keep_dirty {
                let repo_record = store
                    .get_repo(&workspace.repo)?
                    .ok_or_else(|| CubeError::RepoNotFound(workspace.repo.clone()))?;
                // Refresh the lease expiry before the unlocked reset so a
                // concurrent `cube workspace lease` cannot expire-and-reclaim
                // this still-`leased` workspace while we are mid-reset (the
                // window that opened up once the reset stopped holding the repo
                // lock). Best-effort: if the lease is already gone the reset
                // and release below surface it as LeaseNotFound as before.
                let _ = store.heartbeat_lease(&lease, Some(current_epoch_s()? + DEFAULT_LEASE_TTL_SECS));
                match reset_workspace_on_release(
                    runner,
                    database_path,
                    &workspace.workspace_path,
                    &repo_record.main_branch,
                    force_reset,
                ) {
                    Ok(ReleaseResetOutcome::Reset) => {}
                    Ok(ReleaseResetOutcome::ResetCachedUpstream) => {
                        used_cached_upstream = true;
                    }
                    Ok(ReleaseResetOutcome::PreservedUnpushedWork(kept)) => {
                        eprintln!(
                            "cube: release of {} preserved the working copy: `@` ({}) holds work that \
                             exists on no remote. The workspace is freed but left dirty so the work \
                             stays reachable; re-lease it with `--prefer {} --allow-dirty` to resume, \
                             or release with `--force-reset` once you know the tree is disposable.",
                            workspace.workspace_id, kept.head_change_id, workspace.workspace_id,
                        );
                        preserved = Some(kept);
                    }
                    Err(e) => {
                        eprintln!(
                            "warning: workspace reset on release of {} failed at {}: {}; releasing the \
                             lease anyway and marking the workspace dirty so the next lease \
                             re-resets it before handing it out",
                            workspace.workspace_id,
                            e.reason.step.as_str(),
                            e.source,
                        );
                        reset_error = Some(e);
                    }
                }
            }

            let reset_ms = reset_started.elapsed().as_millis();

            // Take the lock only for the registry state transition.
            let _lock = RepoLock::acquire(&repo_lock_path(&workspace.repo, database_path)?)?;
            // A preserved working copy (or a failed reset) is the reason the
            // workspace is being freed dirty; record it in `last_release_reason`
            // (overriding the caller's annotation only when the caller gave
            // none) so `cube workspace list` explains the dirty row.
            let effective_reason = reason
                .clone()
                .or_else(|| {
                    preserved
                        .as_ref()
                        .map(|_| PRESERVED_UNPUSHED_RELEASE_REASON.to_string())
                })
                .or_else(|| {
                    reset_error
                        .as_ref()
                        .map(|e| format!("reset_failed:{}", e.reason.step.as_str()))
                });
            let released = store
                .release_workspace(&lease, effective_reason.as_deref())?
                .ok_or_else(|| CubeError::LeaseNotFound(lease.clone()))?;
            if reset_error.is_some() || preserved.is_some() {
                // Either the freed workspace is in an unknown post-reset state,
                // or the guard deliberately left the prior holder's work in the
                // tree. Both must be flagged dirty (release_workspace cleared
                // health to NULL) so the lease health-check skips the workspace
                // rather than handing out an un-reset tree — and, for the
                // preserved case, so a fresh worker never lands on top of work
                // that is only in that tree.
                let _ = store.update_workspace_health(&released.repo, &released.workspace_id, WorkspaceHealth::Dirty);
            }
            drop(_lock);

            if !keep_dirty && reset_error.is_none() && preserved.is_none() && !used_cached_upstream {
                crate::app::release_bookmark_gc::trigger(database_path, &released.repo);
            }
            if let Ok(now) = current_epoch_s() {
                let _ = super::idle_catchup::maybe_trigger(&store, database_path, now);
            }

            audit!(
                database_path,
                "lease.released",
                reset_ms = reset_ms,
                duration_ms = release_started.elapsed().as_millis(),
                repo = released.repo,
                workspace_id = released.workspace_id,
                lease_id = lease,
                reason = effective_reason,
                keep_dirty = keep_dirty,
                force_reset = force_reset,
                preserved_unpushed = preserved.is_some(),
                preserved_head_change_id = preserved.as_ref().map(|p| p.head_change_id.as_str()),
                preserved_unpushed_commits = preserved.as_ref().map(|p| p.unpushed_summary.as_str()),
                reset_used_cached_upstream = used_cached_upstream.then_some(true),
                reset_failed = reset_error.is_some(),
                reset_error = reset_error.as_ref().map(|e| e.source.to_string()),
                reset_failure = reset_error.as_ref().map(|e| &e.reason),
            );

            let mut message = if keep_dirty {
                format!("Released {} (kept dirty).", released.workspace_id)
            } else if preserved.is_some() {
                format!(
                    "Released {} (working copy preserved: unpushed work).",
                    released.workspace_id
                )
            } else if let Some(err) = &reset_error {
                format!(
                    "Released {} (reset failed at {}: {}; marked dirty).",
                    released.workspace_id,
                    err.reason.step.as_str(),
                    err.reason.summary(),
                )
            } else {
                format!("Released {}.", released.workspace_id)
            };
            let killed = process_sweep.killed_pids();
            if !killed.is_empty() {
                message.push_str(&format!(" Killed {} leftover process(es) inside it.", killed.len()));
            }
            if !process_sweep.survivors.is_empty() {
                message.push_str(&format!(
                    " WARNING: still running inside it: {}.",
                    process_sweep.survivor_summary()
                ));
            }
            RunResult::new(
                message,
                json!({
                    "workspace": released,
                    "reset_failed": reset_error.is_some(),
                    "reset_failure": reset_error.as_ref().map(|e| &e.reason),
                    "preserved_unpushed_work": preserved.is_some(),
                    "preserved_head_change_id": preserved.as_ref().map(|p| p.head_change_id.clone()),
                    "preserved_unpushed_commits": preserved.as_ref().map(|p| p.unpushed_summary.clone()),
                    "processes": sweep_json(&process_sweep),
                }),
            )
        }
        WorkspaceCommand::Heartbeat { lease, ttl_seconds } => {
            let now = current_epoch_s()?;
            let ttl = ttl_seconds.map(|s| s as i64).unwrap_or(DEFAULT_LEASE_TTL_SECS);
            let new_expires_at = now + ttl;
            let updated = store
                .heartbeat_lease(&lease, Some(new_expires_at))?
                .ok_or_else(|| CubeError::LeaseNotFound(lease.clone()))?;

            // The mechanism that keeps a lease alive was entirely unaudited,
            // which is what made orphaned leases invisible: a workspace held
            // for days by a worker that no longer exists looks, in the audit
            // log, exactly like one being used, because the only trace either
            // leaves is a single `lease.acquired` at the start.
            //
            // `lease_age_secs` is the field that separates them. A lease being
            // renewed after hours or days — long past any plausible task — is
            // an orphan being kept alive by a heartbeat with no liveness gate
            // behind it (a known engine-side defect, tracked separately).
            // Reclamation honours those leases and always will, so this event
            // is how the disk they hold becomes accountable.
            //
            // One line per heartbeat is affordable at the engine's 5-minute
            // cadence: ~12/hour per live lease, an order of magnitude below
            // the per-lease health-check chatter this log used to carry.
            audit!(
                database_path,
                "lease.heartbeat",
                repo = updated.repo,
                workspace_id = updated.workspace_id,
                lease_id = lease,
                holder = updated.holder.as_deref(),
                task = updated.task.as_deref(),
                ttl_secs = ttl,
                leased_at_epoch_s = updated.leased_at_epoch_s,
                lease_expires_at_epoch_s = new_expires_at,
                lease_age_secs = updated.leased_at_epoch_s.map(|at| now.saturating_sub(at)),
            );
            RunResult::new(
                format!(
                    "Heartbeat lease {}; new expiry {} (in {}s).",
                    lease, new_expires_at, ttl
                ),
                json!({
                    "workspace": updated,
                }),
            )
        }
        WorkspaceCommand::ForceRelease {
            workspace,
            lease,
            repo,
            reason,
        } => {
            // Resolve the target row directly (not via `resolve_release_lease`,
            // which requires an active lease): a workspace the dirty-reclaim
            // guard quarantined is already `free` by the time an operator
            // salvages it with this command, so "not currently leased" must
            // not be treated as an error here.
            let target = if let Some(ref lease_id) = lease {
                store
                    .get_workspace_by_lease(lease_id)?
                    .ok_or_else(|| CubeError::LeaseNotFound(lease_id.clone()))?
            } else {
                let workspace_id = workspace.clone().ok_or_else(|| {
                    CubeError::InvalidArgument("release requires a workspace id positional or --lease".to_string())
                })?;
                let matches = store.list_workspaces_filtered(&WorkspaceListFilter {
                    repo: repo.as_deref(),
                    workspace_id: Some(&workspace_id),
                    ..Default::default()
                })?;
                match matches.as_slice() {
                    [] => return Err(CubeError::WorkspaceNotFound(workspace_id)),
                    [single] => single.clone(),
                    many => {
                        let repos = many.iter().map(|r| r.repo.as_str()).collect::<Vec<_>>().join(", ");
                        return Err(CubeError::InvalidArgument(format!(
                            "workspace id `{workspace_id}` matches multiple repos ({repos}); disambiguate with --repo"
                        )));
                    }
                }
            };

            // Repo-scoped lock so a concurrent normal release/lease can't race.
            let _lock = RepoLock::acquire(&repo_lock_path(&target.repo, database_path)?)?;

            if target.state == WorkspaceState::Leased {
                let lease_id = target.lease_id.clone().ok_or_else(|| {
                    CubeError::InvalidArgument(format!(
                        "workspace `{}/{}` is leased but has no lease id recorded",
                        target.repo, target.workspace_id
                    ))
                })?;
                let reason = reason.unwrap_or_else(|| "force-released".to_string());
                // The holder is presumed gone, but what it started may not be.
                let process_sweep = if workspace_path_exists(&target) {
                    sweep_workspace_processes(
                        process_table,
                        &target.workspace_id,
                        &target.workspace_path,
                        SweepPhase::Release,
                    )
                } else {
                    Default::default()
                };
                if sweep_is_noteworthy(&process_sweep, SweepPhase::Release) {
                    audit!(
                        database_path,
                        "workspace.processes_reaped",
                        repo = target.repo,
                        workspace_id = target.workspace_id,
                        lease_id = lease_id,
                        phase = "force-release",
                        processes = sweep_json(&process_sweep),
                    );
                }
                let released = store
                    .force_release_lease(&lease_id, Some(&reason))?
                    .ok_or_else(|| CubeError::LeaseNotFound(lease_id.clone()))?;

                audit!(
                    database_path,
                    "lease.force_released",
                    repo = released.repo,
                    workspace_id = released.workspace_id,
                    lease_id = lease_id,
                    reason = reason,
                );

                let mut message = format!("Force-released {} (workspace not reset).", released.workspace_id);
                let killed = process_sweep.killed_pids();
                if !killed.is_empty() {
                    message.push_str(&format!(" Killed {} leftover process(es) inside it.", killed.len()));
                }
                RunResult::new(
                    message,
                    json!({
                        "workspace": released,
                        "processes": sweep_json(&process_sweep),
                    }),
                )
            } else if target.health_status == Some(WorkspaceHealth::Quarantined) {
                // Salvage path for a `free-quarantined` row: clear the
                // durable marker the dirty-reclaim guard set (see
                // `Store::quarantine_workspace`) so the workspace re-enters
                // normal lease candidate discovery. Does not touch the
                // working copy — an operator should inspect it first.
                if !store.clear_workspace_quarantine(&target.repo, &target.workspace_id)? {
                    if let Some(status) = store.get_workspace_cleanup_status(&target.repo, &target.workspace_id)? {
                        return Err(CubeError::InvalidArgument(force_release_cleanup_message(
                            &target.repo,
                            &target.workspace_id,
                            status,
                        )));
                    }
                    return Err(CubeError::InvalidArgument(format!(
                        "workspace `{}/{}` is no longer quarantined; nothing to clear",
                        target.repo, target.workspace_id
                    )));
                }

                audit!(
                    database_path,
                    "workspace.quarantine_cleared",
                    repo = target.repo,
                    workspace_id = target.workspace_id,
                );

                let cleared = store
                    .list_workspaces_filtered(&WorkspaceListFilter {
                        repo: Some(&target.repo),
                        workspace_id: Some(&target.workspace_id),
                        ..Default::default()
                    })?
                    .into_iter()
                    .next()
                    .ok_or_else(|| CubeError::WorkspaceNotFound(target.workspace_id.clone()))?;

                RunResult::new(
                    format!(
                        "Cleared dirty-reclaim quarantine on {} (workspace not reset; free for leasing again).",
                        cleared.workspace_id
                    ),
                    json!({
                        "workspace": cleared,
                    }),
                )
            } else {
                Err(CubeError::InvalidArgument(format!(
                    "workspace `{}/{}` is not leased and not quarantined ({}); nothing to force-release",
                    target.repo,
                    target.workspace_id,
                    effective_state_display(&target)
                )))
            }
        }
        WorkspaceCommand::Status { workspace } => {
            super::workspace_status::run(&mut store, runner, database_path, Path::new(&workspace))
        }
        WorkspaceCommand::Setup { workspace } => {
            let path = PathBuf::from(&workspace);
            let record = find_workspace_record(runner, &mut store, database_path, &path)?
                .ok_or_else(|| CubeError::WorkspaceNotFound(workspace.clone()))?;
            let report = run_setup_for_workspace(&store, runner, &record)?;
            let payload = json!({
                "workspace": record,
                "setup": report,
            });
            if let Some(failure) = report.first_failure() {
                let StepStatus::Failed { error, .. } = &failure.status else {
                    unreachable!("first_failure returned non-failure step");
                };
                return Err(CubeError::SetupStepFailed {
                    step: failure.id.clone(),
                    error: error.clone(),
                });
            }
            let message = format_setup_message(&record.workspace_id, &report);
            RunResult::new(message, payload)
        }
        WorkspaceCommand::List { repo, state, holder } => {
            let parsed_effective_state = match state.as_deref() {
                Some(raw) => Some(raw.parse::<EffectiveState>().map_err(|()| {
                    CubeError::InvalidArgument(format!(
                        "invalid --state `{raw}`; expected `free`, `free-dirty`, `free-conflicted`, \
                         `free-quarantined`, or `leased`"
                    ))
                })?),
                None => None,
            };
            // Reconcile rows whose on-disk directory has been wiped before
            // we materialize the listing — otherwise `list` would surface
            // a row that the next `lease` is going to fail on. Scope the
            // reconcile to the same repo filter the user asked for.
            let now = current_epoch_s()?;
            let reconciled = reconcile_missing_workspaces(runner, &mut store, database_path, repo.as_deref(), now)?;
            let filter = WorkspaceListFilter {
                repo: repo.as_deref(),
                effective_state: parsed_effective_state,
                holder_pattern: holder.as_deref(),
                ..Default::default()
            };
            let records = store.list_workspaces_filtered(&filter)?;

            // Retention is summarised over the *unfiltered* pool for the repos
            // in scope. "How much of the pool is being withheld" is not a
            // question a `--state leased` filter should be able to answer with
            // zero — the whole point is that it stays visible.
            let retention_source = if parsed_effective_state.is_some() || holder.is_some() {
                store.list_workspaces_filtered(&WorkspaceListFilter {
                    repo: repo.as_deref(),
                    ..Default::default()
                })?
            } else {
                records.clone()
            };
            let cfg = config::load_config().unwrap_or_default();
            let ttl_secs = cfg.unhealthy_gc.max_age_secs();
            let probe_backoff_enabled = cfg.pool.lease_probe_backoff();
            let cleanup_marks = cleanup_marks_by_workspace(&store, repo.as_deref())?;
            let retention = retention_summary(&retention_source, &cleanup_marks, now, ttl_secs, probe_backoff_enabled);

            let in_scope_records: Vec<_> = store
                .list_repos()?
                .into_iter()
                .filter(|r| repo.as_deref().is_none_or(|repo| r.repo == repo))
                .collect();
            // A repo with no store is reported once as missing; its upkeep
            // streak is not reported as a failure on top of that.
            let source_missing = crate::app::repo_source::missing_sources(&in_scope_records);
            let in_scope: Vec<String> = in_scope_records
                .into_iter()
                .map(|r| r.repo)
                .filter(|r| !source_missing.iter().any(|missing| &missing.repo == r))
                .collect();
            let store_gc = crate::app::store_gc::store_gc_attention(&store, &in_scope);

            let mut message = format_workspace_list(&records, &cleanup_marks, now, probe_backoff_enabled);
            if let Some(block) = format_retention_summary(&retention) {
                message.push_str(&block);
            }
            for missing in &source_missing {
                message.push_str(&format!("\n{}", missing.summary()));
            }
            for attention in &store_gc {
                message.push_str(&format!("\n{}", attention.summary()));
            }
            RunResult::new(
                message,
                json!({
                    "workspaces": records,
                    "reconciled": reconciled,
                    "retention": retention,
                    "store_gc_attention": store_gc,
                    "repo_source_missing": source_missing,
                }),
            )
        }
        WorkspaceCommand::Salvage { repo, workspace } => {
            let records = list_salvage_records(database_path, repo.as_deref(), workspace.as_deref())?;
            let now = current_epoch_s()?;
            let message = if records.is_empty() {
                "No salvaged work.".to_string()
            } else {
                let mut lines = Vec::with_capacity(records.len() * 2 + 2);
                for record in &records {
                    lines.push(format!(
                        "{}  ({} ago)",
                        record.manifest.summary_line(),
                        format_age(now.saturating_sub(record.manifest.salvaged_at_epoch_s)),
                    ));
                    lines.push(format!(
                        "    {} commit(s) at {}",
                        record.manifest.commits.len(),
                        record.path.display(),
                    ));
                }
                lines.push(String::new());
                lines.push(
                    "Apply a record's patches/ in order with `git apply` in any checkout of the repo.".to_string(),
                );
                lines.join("\n")
            };
            RunResult::new(
                message,
                json!({
                    "salvage": records
                        .iter()
                        .map(|r| json!({
                            "path": r.path.display().to_string(),
                            "manifest": r.manifest,
                        }))
                        .collect::<Vec<_>>(),
                }),
            )
        }
        WorkspaceCommand::Remove {
            workspace,
            repo,
            force,
            expunge,
        } => {
            let matches = store.list_workspaces_filtered(&WorkspaceListFilter {
                repo: repo.as_deref(),
                workspace_id: Some(&workspace),
                ..Default::default()
            })?;
            let record = match matches.as_slice() {
                [] => return Err(CubeError::WorkspaceNotFound(workspace)),
                [single] => single.clone(),
                many => {
                    let repos = many.iter().map(|r| r.repo.as_str()).collect::<Vec<_>>().join(", ");
                    return Err(CubeError::InvalidArgument(format!(
                        "workspace id `{workspace}` matches multiple repos ({repos}); disambiguate with --repo"
                    )));
                }
            };

            let _lock = RepoLock::acquire(&repo_lock_path(&record.repo, database_path)?)?;

            if !force
                && store
                    .get_workspace_cleanup_status(&record.repo, &record.workspace_id)?
                    .is_some_and(|status| {
                        matches!(
                            status,
                            crate::store::CleanupStatus::Running | crate::store::CleanupStatus::Catchup
                        )
                    })
            {
                return Err(CubeError::InvalidArgument(format!(
                    "workspace `{}/{}` is being cleaned up right now; wait for it to finish or pass --force",
                    record.repo, record.workspace_id
                )));
            }

            if record.state == WorkspaceState::Leased && !force {
                return Err(CubeError::InvalidArgument(format!(
                    "workspace `{}/{}` is currently leased; force-release it first or pass --force",
                    record.repo, record.workspace_id
                )));
            }

            // Never unlink a directory with live processes inside it. Checked
            // before the row is forgotten so a refusal leaves the registry
            // and the directory consistent (see `process_guard`).
            let process_sweep = if expunge && record.workspace_path.is_dir() {
                ensure_no_live_processes_or(process_table, &record.workspace_id, &record.workspace_path, |refused| {
                    // A refused removal still sent signals; audit them.
                    audit_sweep(database_path, &record.repo, &record.workspace_id, "remove", refused);
                })?
            } else {
                Default::default()
            };
            audit_sweep(
                database_path,
                &record.repo,
                &record.workspace_id,
                "remove",
                &process_sweep,
            );

            store.forget_workspace(&record.repo, &record.workspace_id)?;

            if expunge {
                super::fs_util::remove_workspace_tree(&record.workspace_path)?;
            }
            // A directory left on disk is rediscovered as a pool workspace, so
            // it keeps its registration.
            if !workspace_path_exists(&record) {
                retire_registration(runner, &store, database_path, &record);
            }

            if expunge {
                // Probe the repo's canonical source checkout — a stable,
                // always-present bazel workspace cube never tears down —
                // rather than the workspace just removed.
                let probe_candidates = store
                    .get_repo(&record.repo)
                    .ok()
                    .flatten()
                    .and_then(|repo_record| repo_record.source)
                    .into_iter()
                    .collect();
                let bazel_root_cache = BazelUserRootCache::new(runner, probe_candidates);
                match cleanup_output_base_for_workspace(&bazel_root_cache, &record.workspace_path) {
                    CleanupOutcome::Removed(path) => {
                        audit!(
                            database_path,
                            "workspace.bazel_output_base_removed",
                            repo = record.repo,
                            workspace_id = record.workspace_id,
                            path = path.display().to_string(),
                        );
                    }
                    CleanupOutcome::NothingToRemove | CleanupOutcome::RootUnknown => {}
                    CleanupOutcome::Failed(e) => {
                        eprintln!(
                            "warning: failed to remove bazel output base for {}: {e}",
                            record.workspace_id
                        );
                        audit!(
                            database_path,
                            "workspace.bazel_output_base_remove_failed",
                            repo = record.repo,
                            workspace_id = record.workspace_id,
                            error = e.to_string(),
                        );
                    }
                }
            }

            if let Err(e) = cleanup_workspace_logs(&record.workspace_id) {
                eprintln!(
                    "warning: failed to clean up workspace logs for {}: {e}",
                    record.workspace_id
                );
            }

            audit!(
                database_path,
                "workspace.removed",
                repo = record.repo,
                workspace_id = record.workspace_id,
                prior_state = record.state.as_str(),
                lease_id = record.lease_id,
                holder = record.holder,
                forced = force,
                expunged = expunge,
            );

            let message = if expunge {
                format!(
                    "Removed {}/{} from the registry and deleted workspace directory at {}.",
                    record.repo,
                    record.workspace_id,
                    record.workspace_path.display(),
                )
            } else {
                format!(
                    "Removed {}/{} from the registry (workspace directory left intact at {}).",
                    record.repo,
                    record.workspace_id,
                    record.workspace_path.display(),
                )
            };
            RunResult::new(
                message,
                json!({
                    "workspace": record,
                    "forced": force,
                    "expunged": expunge,
                }),
            )
        }
        WorkspaceCommand::ReclaimBazelBases { dry_run } => {
            // Probe every configured repo's canonical source checkout in
            // turn until one answers — any of them will do, since
            // `output_user_root` is a single host+user-wide value, not
            // per-repo.
            let probe_candidates: Vec<PathBuf> = store
                .list_repos()?
                .into_iter()
                .filter_map(|repo_record| repo_record.source)
                .collect();
            let Some(bazel_user_root) = discover_bazel_user_root(runner, &probe_candidates, None) else {
                return Err(CubeError::InvalidArgument(
                    "could not discover the shared bazel root: no configured repo has a canonical source \
                     checkout bazel could be probed from, or every probe failed (see stderr)"
                        .to_string(),
                ));
            };

            let report = reclaim_orphaned_bazel_output_bases(
                process_table,
                &store,
                &OrphanReclaimOptions {
                    database_path,
                    volume_paths: &[],
                    dry_run,
                    deadline: None,
                    scan_roots: Some(std::slice::from_ref(&bazel_user_root)),
                    force: true,
                },
            );

            for failure in &report.failed {
                eprintln!(
                    "warning: failed to remove bazel output base {}: {}",
                    failure.path.display(),
                    failure.error,
                );
            }
            let skip_counts = report.skip_counts();
            let skipped_live = skip_counts.get("workspace_exists").copied().unwrap_or(0)
                + skip_counts.get("workspace_leased").copied().unwrap_or(0);
            let reclaimed = if dry_run {
                report.planned.len()
            } else {
                report.removed.len()
            };
            audit!(
                database_path,
                "workspace.bazel_output_base_sweep",
                bazel_user_root = bazel_user_root.display().to_string(),
                dry_run = dry_run,
                candidates_examined = report.candidates_examined,
                removed = reclaimed,
                failed = report.failed.len(),
                skipped_now_live = skipped_live,
                output_base_skip_counts = skip_counts,
            );

            let message = if dry_run {
                format!(
                    "Dry run: {reclaimed} of {} bazel output base(s) under {} would be reclaimed ({} still live, {} \
                     failed to inspect).",
                    report.candidates_examined,
                    bazel_user_root.display(),
                    skipped_live,
                    report.failed.len(),
                )
            } else {
                format!(
                    "Reclaimed {reclaimed} of {} bazel output base(s) under {} ({} still live, {} failed).",
                    report.candidates_examined,
                    bazel_user_root.display(),
                    skipped_live,
                    report.failed.len(),
                )
            };
            RunResult::new(
                message,
                json!({
                    "bazel_user_root": bazel_user_root,
                    "enabled": report.enabled,
                    "roots_scanned": report.roots_scanned,
                    "candidates_examined": report.candidates_examined,
                    "planned": report.planned,
                    "removed": report.removed,
                    "skipped": report.skips_for_audit(),
                    "skip_counts": skip_counts,
                    "failed": report.failures_for_audit(),
                    "unknown_cwd_ignored": report.unknown_cwd_for_audit(),
                    "skipped_now_live": skipped_live,
                }),
            )
        }
        WorkspaceCommand::Reconcile {
            repo,
            workspace,
            dry_run,
        } => {
            let report = reconcile_free_workspace_health(
                runner,
                &store,
                database_path,
                repo.as_deref(),
                workspace.as_deref(),
                dry_run,
                None,
            );

            let promoted = report.promoted_to_clean.len();
            let still = report.still_unhealthy.len();
            let skipped = report.skipped.len();

            let message = if dry_run {
                format!(
                    "Dry run: {} workspace(s) would be promoted to clean, {} still unhealthy, {} skipped.",
                    promoted, still, skipped,
                )
            } else if promoted > 0 {
                format!(
                    "Promoted {} workspace(s) to clean, {} still unhealthy, {} skipped.",
                    promoted, still, skipped,
                )
            } else {
                format!(
                    "No workspaces promoted. {} still unhealthy, {} skipped.",
                    still, skipped,
                )
            };

            RunResult::new(
                message,
                json!({
                    "dry_run": dry_run,
                    "promoted_to_clean": report.promoted_to_clean,
                    "still_unhealthy": report.still_unhealthy,
                    "skipped": report.skipped,
                }),
            )
        }
        WorkspaceCommand::Gc {
            workspace,
            dry_run,
            clear_failed_cleanup,
        } => {
            let cleanup_marks_cleared = if clear_failed_cleanup && !dry_run {
                store.clear_failed_cleanup_marks(workspace.as_deref())?
            } else {
                0
            };
            let records = store.list_workspaces_filtered(&WorkspaceListFilter {
                workspace_id: workspace.as_deref(),
                ..Default::default()
            })?;

            #[derive(serde::Serialize)]
            struct WorkspaceGcResult {
                workspace_id: String,
                bookmarks_forgotten: Vec<String>,
                skipped: bool,
                skipped_reason: Option<String>,
                error: Option<String>,
            }

            let mut results: Vec<WorkspaceGcResult> = Vec::new();
            let mut swept_stores = std::collections::HashSet::new();
            for record in &records {
                if record.state == WorkspaceState::Leased {
                    results.push(WorkspaceGcResult {
                        workspace_id: record.workspace_id.clone(),
                        bookmarks_forgotten: vec![],
                        skipped: true,
                        skipped_reason: Some("leased".to_string()),
                        error: None,
                    });
                    continue;
                }
                if !workspace_path_exists(record) {
                    results.push(WorkspaceGcResult {
                        workspace_id: record.workspace_id.clone(),
                        bookmarks_forgotten: vec![],
                        skipped: true,
                        skipped_reason: Some("directory_missing".to_string()),
                        error: None,
                    });
                    continue;
                }
                // Bookmarks belong to the shared store: fetch and sweep it
                // once, reporting the result on the first workspace.
                let key = store_key(&record.workspace_path);
                let outcome = if swept_stores.contains(&key) {
                    Ok(Vec::new())
                } else {
                    let path = sweep_path(&store, record, &key);
                    swept_stores.insert(key);
                    gc_workspace_bookmarks(runner, database_path, &path, true, dry_run)
                };
                match outcome {
                    Ok(bookmarks) => {
                        results.push(WorkspaceGcResult {
                            workspace_id: record.workspace_id.clone(),
                            bookmarks_forgotten: bookmarks,
                            skipped: false,
                            skipped_reason: None,
                            error: None,
                        });
                    }
                    Err(e) => {
                        results.push(WorkspaceGcResult {
                            workspace_id: record.workspace_id.clone(),
                            bookmarks_forgotten: vec![],
                            skipped: false,
                            skipped_reason: None,
                            error: Some(e.to_string()),
                        });
                    }
                }
            }

            // Run the aged-unhealthy recycler so that `cube workspace gc` also
            // clears long-lived dirty/conflicted workspaces — the operator's
            // mental model is that gc cleans up dirty workspaces, not just
            // consumed bookmarks. Skipped in dry-run mode.
            let (unhealthy_recycled, stuck_pruned) = if !dry_run {
                let gc_config = config::load_config().unwrap_or_default().unhealthy_gc;
                let max_age_secs = gc_config.max_age_secs();
                match current_epoch_s() {
                    Ok(now) => {
                        let recycled = gc_aged_unhealthy_workspaces(
                            runner,
                            process_table,
                            &store,
                            database_path,
                            now,
                            max_age_secs,
                            None,
                        );
                        // The prune walks every repo, so a gc aimed at one
                        // workspace must not run it.
                        let pruned = if workspace.is_none() {
                            prune_stuck_workspaces(runner, process_table, &store, database_path, now).pruned
                        } else {
                            0
                        };
                        (recycled, pruned)
                    }
                    Err(_) => (0, 0),
                }
            } else {
                (0, 0)
            };

            let registrations_forgotten = if !dry_run && workspace.is_none() {
                reconcile_jj_registrations(
                    runner,
                    &store,
                    database_path,
                    Some(super::jj_registrations::retirement_deadline()),
                )
            } else {
                0
            };

            // Repo-declared workspace cleanup: the same disk-pressure-driven
            // pass the periodic GC runs, unbounded. With `--dry-run` it lists
            // the workspaces it would clean, least recently used first, and
            // changes nothing.
            let cleanup = run_cleanup_pass(
                runner,
                process_table,
                &store,
                database_path,
                &CleanupOptions {
                    repo: None,
                    workspace: workspace.as_deref(),
                    trigger: CleanupTrigger::Manual,
                    dry_run,
                    deadline: None,
                },
            );

            let total_forgotten: usize = results.iter().map(|r| r.bookmarks_forgotten.len()).sum();
            let message = if dry_run {
                format!(
                    "{} workspace(s): {} bookmark(s) would be forgotten (dry-run). {}",
                    results.len(),
                    total_forgotten,
                    cleanup.summary(),
                )
            } else {
                let cleared = if clear_failed_cleanup {
                    format!(" {cleanup_marks_cleared} failed cleanup mark(s) cleared;")
                } else {
                    String::new()
                };
                format!(
                    "{} workspace(s): {} bookmark(s) forgotten, {} unhealthy workspace(s) recycled, \
                     {} stuck workspace(s) pruned;{cleared} \
                     workspace cleanup: {}. {registrations_forgotten} jj registration(s) forgotten.",
                    results.len(),
                    total_forgotten,
                    unhealthy_recycled,
                    stuck_pruned,
                    cleanup.summary(),
                )
            };
            RunResult::new(
                message,
                json!({
                    "results": results,
                    "unhealthy_recycled": unhealthy_recycled,
                    "stuck_pruned": stuck_pruned,
                    "registrations_forgotten": registrations_forgotten,
                    "cleanup_marks_cleared": cleanup_marks_cleared,
                    "workspace_cleanup": cleanup,
                }),
            )
        }
        WorkspaceCommand::Goto {
            workspace,
            bookmark,
            pr,
            revision,
        } => workspace_goto(database_path, runner, workspace, bookmark, pr, revision),
        WorkspaceCommand::LocalRebase { pr, base } => {
            super::workspace_local_rebase::local_rebase(database_path, runner, pr, base.as_deref())
        }
        WorkspaceCommand::Rebase { bookmark, pr, no_push } => {
            workspace_rebase(&mut store, database_path, runner, bookmark, pr, no_push)
        }
        WorkspaceCommand::Push { bookmark, pr } => workspace_push(database_path, runner, bookmark, pr),
    }
}

/// A setup error that is not a failed step (an unreadable declaration, a stale
/// registration) returns before the caller learns the lease id. Hand the claim
/// back so the workspace is not stranded as leased, then surface the error.
pub(super) fn release_if_setup_not_run<T>(
    store: &Store,
    database_path: Option<&Path>,
    workspace: &WorkspaceRecord,
    lease_id: &str,
    result: Result<T>,
) -> Result<T> {
    if result.is_err() {
        match store.force_release_lease(lease_id, Some("setup_failed")) {
            Ok(_) => audit!(
                database_path,
                "lease.released_on_setup_error",
                repo = workspace.repo,
                workspace_id = workspace.workspace_id,
                lease_id = lease_id,
            ),
            Err(release_err) => {
                eprintln!("warning: failed to release lease {lease_id} after setup could not run: {release_err}")
            }
        }
    }
    result
}

/// Gates for [`maybe_record_probe_timeout`]: backoff must be on, the probe
/// must have had the full [`LEASE_HEALTH_PROBE_BUDGET`], and the initial
/// backoff duration comes from pool config.
struct ProbeBackoffGate {
    enabled: bool,
    granted_full_budget: bool,
    initial_secs: i64,
}

/// Record probe-timeout backoff only when the probe was granted the full
/// [`LEASE_HEALTH_PROBE_BUDGET`]. A probe clipped by the scan deadline is a
/// skip, not evidence the workspace is slow. `CommandTimedOut` is the
/// workspace using its own budget; `DeadlineExceeded` is the scan/probe
/// deadline firing without a timed-out subprocess.
fn maybe_record_probe_timeout(
    store: &mut Store,
    database_path: Option<&Path>,
    repo: &str,
    workspace_id: &str,
    now_epoch_s: i64,
    gate: ProbeBackoffGate,
    error: &CubeError,
) -> Result<bool> {
    let budget_exhausted = matches!(error, CubeError::CommandTimedOut { .. });
    if !gate.enabled || !gate.granted_full_budget || !budget_exhausted {
        return Ok(false);
    }
    let Some(backoff) = store.record_workspace_probe_timeout(
        repo,
        workspace_id,
        now_epoch_s,
        gate.initial_secs,
        config::MAX_PROBE_BACKOFF_SECS,
    )?
    else {
        return Ok(false);
    };
    audit!(
        database_path,
        "workspace.probe_backoff_recorded",
        repo = repo,
        workspace_id = workspace_id,
        backoff_until_epoch_s = backoff.backoff_until_epoch_s,
        timeout_count = backoff.timeout_count,
    );
    Ok(true)
}

/// Why force-release cannot clear quarantine while a cleanup mark is set. A
/// running cleanup finishes on its own; a failed one has stopped and holds the
/// mark until it is retried or recovered.
fn force_release_cleanup_message(repo: &str, workspace_id: &str, status: crate::store::CleanupStatus) -> String {
    match status {
        crate::store::CleanupStatus::Running => format!(
            "workspace `{repo}/{workspace_id}` is being cleaned up (retention or repo cleanup is in progress); \
             retry force-release once it finishes"
        ),
        crate::store::CleanupStatus::Catchup => format!(
            "workspace `{repo}/{workspace_id}` is catching up with the shared operation log; \
             retry force-release once it finishes"
        ),
        crate::store::CleanupStatus::Failed => format!(
            "workspace `{repo}/{workspace_id}` has a failed cleanup that is no longer running; \
             retry the cleanup (retention or repo cleanup) or recover the workspace before force-releasing it"
        ),
    }
}

#[cfg(test)]
mod force_release_message_tests {
    use super::force_release_cleanup_message;
    use crate::store::CleanupStatus;

    #[test]
    fn running_cleanup_says_retry_after_it_finishes() {
        let message = force_release_cleanup_message("r", "w", CleanupStatus::Running);
        assert!(
            message.contains("in progress") && message.contains("once it finishes"),
            "{message}"
        );
    }

    #[test]
    fn failed_cleanup_is_not_reported_as_in_progress() {
        let message = force_release_cleanup_message("r", "w", CleanupStatus::Failed);
        assert!(
            message.contains("failed cleanup") && !message.contains("in progress"),
            "{message}"
        );
    }

    #[test]
    fn catchup_reservation_says_retry_after_it_finishes() {
        let message = force_release_cleanup_message("r", "w", CleanupStatus::Catchup);
        assert!(
            message.contains("catching up") && message.contains("once it finishes"),
            "{message}"
        );
    }
}
