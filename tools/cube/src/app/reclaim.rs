//! Giving disk back: compacting build-artifact trees out of free workspaces,
//! and trimming a repo's free pool down to its high-water mark.
//!
//! ## Why compaction is the primary mechanism and removal the secondary one
//!
//! The pool grew to 520 mono workspaces and ~191 GB, but the ratio is what
//! decides the fix. A pristine workspace is ~600 MB — the shared jj object
//! store means 41 mono workspaces are not 41 clones, and `bazel-out` /
//! `bazel-bin` inside a workspace are symlinks, not real trees — while the
//! uncleaned Cargo `target/` trees inside just 13 of 51 workspaces came to
//! 67.1 GiB, **82% of the entire workspaces tree**. The disk is not in the
//! checkouts. It is in the build output.
//!
//! Those symlinks point *out* of the workspace, at bazel's own output base,
//! and — unlike the `disk_cache`/`repository_cache` — that base is **not**
//! shared across workspaces: bazel keys it by a hash of the workspace's own
//! path, so every workspace gets a private output tree under
//! `<output_user_root>/_bazel_<user>/<hash>`. That tree survives a workspace
//! directory's removal unless something removes it too — see
//! [`crate::app::bazel_output_base`] for the cleanup this module calls into
//! from [`remove_workspace_from_disk`].
//!
//! And the warm checkout is the entire value of the pool: reprovisioning one
//! costs a `jj workspace add` plus setup, which is exactly what leasing is
//! supposed to avoid. So cube reclaims build artifacts first and keeps the
//! workspace immediately reusable, and only removes whole workspaces when a
//! repo holds more free ones than it has any use for.
//!
//! The trade-off compaction makes is explicit: a compacted workspace keeps its
//! checkout but loses its incremental build cache, so the next lease to land
//! there pays a cold build. That is the right way round — the checkout is the
//! expensive half to rebuild and the half cube exists to hand over — and the
//! idle window in [`crate::config::DEFAULT_COMPACT_IDLE_HOURS`] keeps it away
//! from workspaces still in active rotation.
//!
//! ## What this module will not do
//!
//! - **Never a leased workspace.** Every pass filters on
//!   [`WorkspaceState::Free`] and re-checks it immediately before acting, so a
//!   workspace claimed mid-pass is dropped rather than touched. Leases are
//!   honoured even when they are stale — see the note on orphans below.
//! - **Never the shared object stores.** Nothing here touches `repos/`
//!   except to `jj workspace forget` the registration of a workspace it has
//!   just removed, which is the exact inverse of the `jj workspace add` that
//!   created it. Skipping that would leave the shared store accumulating dead
//!   registrations whose working-copy commits keep objects alive — i.e. would
//!   stop the removal from actually reclaiming disk.
//! - **Never work that exists nowhere else.** Removal is gated on the same
//!   `probe_workspace_reuse` verdict the dirty-reclaim guard uses; a workspace
//!   holding anything no remote has is skipped, and left to the retention pass
//!   which salvages before it resets.
//!
//! ## Behaviour when many leases are stale-but-live-looking
//!
//! Orphaned leases (a worker gone but its heartbeat still refreshing the
//! lease) are a known, separately-tracked engine defect, and this module is
//! designed on the assumption they will keep happening. They degrade
//! reclamation gracefully rather than breaking it: an orphan-held workspace is
//! `leased`, so it is invisible to both passes here — its `target/` is not
//! reclaimed and it does not count toward the free high-water mark. Nothing
//! fails, and no lease is ever refused because orphans exist, because there is
//! no cap on the pool to refuse against. The cost is bounded and visible: the
//! disk those orphans hold stays held, and the new `lease.heartbeat` audit
//! event makes exactly that population greppable (a lease whose age is days
//! and whose heartbeat count is in the hundreds is an orphan). If orphans grow
//! until the volume itself approaches exhaustion, the free-space floor still
//! fires on every lease and compacts everything free that is left.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::command_runner::{CommandInvocation, CommandRunner, RealCommandRunner};
use crate::lock::RepoLock;
use crate::metadata::{RepoRecord, WorkspaceRecord, WorkspaceState};
use crate::store::{CleanupStatus, Store, WorkspaceListFilter};
use crate::{audit, config};

use crate::app::bazel_output_base::{BazelUserRootCache, CleanupOutcome, cleanup_output_base_for_workspace};
use crate::app::disk::{DiskSpace, human_bytes};
use crate::app::errors::Result;
use crate::app::gc::POOL_GC_CLEANUP_PROGRESS_KEY;
use crate::app::health::probe_workspace_reuse;
use crate::app::jj::{self, budgeted_timeout, cleanup_workspace_logs, workspace_path_exists};
use crate::app::orphan_bazel_bases::{
    OrphanBazelReclaimReport, OrphanReclaimOptions, cap_skip_details, is_high_volume_workspace_skip,
    reclaim_orphaned_bazel_output_bases,
};
use crate::app::process_guard::{
    audit_sweep, ensure_reused_leftover_removal, ensure_staged_removal, inspect_workspace_processes,
};
use crate::app::util::repo_lock_path;
use workspace_procs::WorkspaceProcessTable;

/// Wall-clock bound for the purely local jj subprocesses this module spawns:
/// the tracked-files probe and the `jj workspace forget` that de-registers a
/// removed workspace. Neither touches the network, so both should return in
/// well under a second — but "should" is not "does": either can block on the
/// shared store's op-log lock behind the rest of the fleet. The probe is the
/// one that must not be unbounded, because `relieve_disk_pressure` runs it on
/// the lease path *while the repo lock is held*, where a wedged subprocess
/// would stall every lease and release for that repo. Killed at the bound, the
/// probe answers `None` — unknown, therefore untouched.
const LOCAL_JJ_CMD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct CompactedWorkspace {
    pub(super) workspace_id: String,
    pub(super) dirs: Vec<String>,
    pub(super) available_delta_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct SkippedWorkspaceCompaction {
    pub(super) workspace_id: String,
    pub(super) reason: &'static str,
}

/// What one reclamation pass achieved. `available_delta_bytes` is measured as
/// the change in the volume's available space across the pass, not by walking
/// the trees removed: walking a 20 GiB `target/` to produce a number for an
/// audit line would cost more than the deletion. It is therefore an
/// observation of the volume, and can be perturbed by anything else writing
/// concurrently — accurate enough to answer "did this help, and roughly how
/// much", which is what it is for.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct ReclaimReport {
    /// Workspaces that had at least one artifact tree removed.
    #[builder(default)]
    pub(super) workspaces_compacted: usize,
    /// Artifact directories removed across all workspaces.
    #[builder(default)]
    pub(super) dirs_removed: usize,
    /// Whole workspaces removed by the free-pool trim.
    #[builder(default)]
    pub(super) workspaces_removed: usize,
    /// Change in the volume's available space across the pass.
    #[builder(default)]
    pub(super) available_delta_bytes: u64,
    /// Per-workspace details for workspaces compacted in this pass.
    #[builder(default)]
    pub(super) compacted: Vec<CompactedWorkspace>,
    /// Per-candidate reasons for every workspace compaction declined to touch.
    #[builder(default)]
    pub(super) skipped_workspaces: Vec<SkippedWorkspaceCompaction>,
}

impl ReclaimReport {
    pub(super) fn is_empty(&self) -> bool {
        self.workspaces_compacted == 0 && self.workspaces_removed == 0
    }

    pub(super) fn workspace_skip_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for skipped in &self.skipped_workspaces {
            *counts.entry(skipped.reason).or_insert(0) += 1;
        }
        counts
    }

    /// Per-workspace skips kept for audit/JSON: high-volume benign reasons
    /// (`leased`, `within_idle_window`, `above_low_water`,
    /// `recovered_after_orphan_reclaim`) are collapsed to counts.
    pub(super) fn skips_for_audit(&self) -> Vec<SkippedWorkspaceCompaction> {
        cap_skip_details(
            self.skipped_workspaces
                .iter()
                .filter(|s| !is_high_volume_workspace_skip(s.reason))
                .cloned(),
            |reason, omitted| SkippedWorkspaceCompaction {
                workspace_id: format!("{omitted} more omitted"),
                reason,
            },
        )
    }

    fn merge(&mut self, other: ReclaimReport) {
        self.workspaces_compacted += other.workspaces_compacted;
        self.dirs_removed += other.dirs_removed;
        self.workspaces_removed += other.workspaces_removed;
        self.available_delta_bytes = self.available_delta_bytes.saturating_add(other.available_delta_bytes);
        self.compacted.extend(other.compacted);
        self.skipped_workspaces.extend(other.skipped_workspaces);
    }
}

/// Reject any configured artifact-dir name that is not a plain child of the
/// workspace root.
///
/// Compaction runs `remove_dir_all` on `workspace_path.join(name)`, so a name
/// carrying a separator or `..` would let a `cube.toml` edit — or a typo —
/// aim that call anywhere on the filesystem. `.jj` and `.git` are refused for
/// the same reason they would be catastrophic: they are the workspace, not its
/// output.
pub(super) fn is_safe_artifact_dir_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name == ".jj" || name == ".git" {
        return false;
    }
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    // A single normal path component and nothing else.
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(std::path::Component::Normal(_))) && components.next().is_none()
}

/// Whether `dir_name` inside `workspace_path` holds files jj is tracking.
///
/// `None` means the question could not be answered (jj failed, the working
/// copy is stale, the workspace has no store) — which callers treat as "do not
/// touch", because an unanswered safety question is not a yes.
///
/// `--ignore-working-copy` is essential rather than an optimisation: every
/// other jj command snapshots the working copy first, and if the repo did NOT
/// ignore this directory that snapshot would pull an entire build tree into
/// `@` — the precise outcome this check exists to detect, caused by running
/// the check. Reading the last snapshot answers the question without creating
/// the problem.
///
/// Deliberately calls the runner directly rather than going through `run_jj`.
/// That wrapper auto-recovers a stale working copy by running `jj workspace
/// update-stale`, which is right for the paths that are about to use the
/// workspace and wrong here: this is a read taken to decide whether deleting
/// is safe, and it must not mutate the thing it is inspecting. A stale
/// workspace simply yields `None` — unknown, therefore untouched.
///
/// Bypassing `run_jj` does not mean bypassing its timeout discipline: the
/// subprocess is bounded by [`LOCAL_JJ_CMD_TIMEOUT`], further clipped to
/// whatever `deadline` has left, and a bound that has already elapsed answers
/// `None` without spawning anything.
fn artifact_dir_is_tracked(
    runner: &dyn CommandRunner,
    workspace_path: &Path,
    dir_name: &str,
    deadline: Option<Instant>,
) -> Option<bool> {
    let timeout = budgeted_timeout(deadline, LOCAL_JJ_CMD_TIMEOUT)?;
    let output = runner
        .run_with_timeout(
            &RealCommandRunner::invocation(
                workspace_path,
                "jj",
                &["--ignore-working-copy", "file", "list", "-r", "@", dir_name],
            ),
            timeout,
        )
        .ok()?;
    Some(!output.trim().is_empty())
}

/// Remove one workspace's build-artifact trees. Returns the directories
/// removed.
///
/// Every candidate must clear four gates before `remove_dir_all` sees it: the
/// configured name is a plain child (`is_safe_artifact_dir_name`), the entry
/// exists and is a real directory, it is **not a symlink**, and jj is not
/// tracking anything inside it.
///
/// The symlink gate is the one that matters most here. Bazel puts `bazel-out`,
/// `bazel-bin` and friends in every workspace as symlinks into that
/// workspace's own private output base (see
/// [`crate::app::bazel_output_base`] — it is per-workspace, not shared).
/// They occupy no meaningful space in the workspace tree, so there is
/// nothing to gain by removing them here — following one with a naive
/// recursive delete would walk through it into the real output base
/// instead. Reclaiming the output base itself happens separately, once the
/// whole workspace (not just its `target/`) is being removed.
fn compact_workspace(
    runner: &dyn CommandRunner,
    workspace_path: &Path,
    artifact_dirs: &[String],
    deadline: Option<Instant>,
) -> (Vec<String>, &'static str) {
    let mut removed = Vec::new();
    let mut skip_reason: Option<&'static str> = None;
    let mut note_skip = |reason: &'static str, rank: u8, best_rank: &mut u8| {
        if rank >= *best_rank {
            *best_rank = rank;
            skip_reason = Some(reason);
        }
    };
    let mut best_rank = 0u8;

    for dir_name in artifact_dirs {
        if !is_safe_artifact_dir_name(dir_name) {
            eprintln!(
                "cube: compaction: refusing to reclaim `{dir_name}`: only a plain child directory of \
                 the workspace root is eligible (and never .jj/.git)"
            );
            note_skip("unsafe_artifact_dir_name", 1, &mut best_rank);
            continue;
        }
        let candidate = workspace_path.join(dir_name);
        // symlink_metadata, not metadata: `metadata` follows the link and
        // would report a bazel output symlink as the directory it points at.
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            note_skip("symlink_artifact_dir", 2, &mut best_rank);
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        match artifact_dir_is_tracked(runner, workspace_path, dir_name, deadline) {
            Some(false) => {}
            Some(true) => {
                eprintln!(
                    "cube: compaction: {} holds files jj is tracking; leaving it alone",
                    candidate.display(),
                );
                note_skip("tracked_by_jj", 4, &mut best_rank);
                continue;
            }
            None => {
                // Could not ask. Skip rather than guess.
                note_skip("tracked_probe_failed", 3, &mut best_rank);
                continue;
            }
        }
        match fs::remove_dir_all(&candidate) {
            Ok(()) => removed.push(dir_name.clone()),
            Err(e) => {
                eprintln!("cube: compaction: failed to remove {}: {e}", candidate.display());
                note_skip("remove_failed", 5, &mut best_rank);
            }
        }
    }
    (removed, skip_reason.unwrap_or("no_artifact_dirs"))
}

/// Reclaim build-artifact trees from every free workspace, optionally scoped
/// to one repo.
///
/// `urgent` skips the idle window: the routine pass leaves a recently-released
/// workspace's build cache alone because it is likely to be re-leased within
/// the hour, but a volume near exhaustion has already settled that trade.
///
/// Never returns an error. A workspace that cannot be compacted is reported to
/// stderr and skipped; reclamation is best-effort maintenance and must never
/// be able to fail the lease that triggered it.
pub(super) fn compact_free_workspaces(
    runner: &dyn CommandRunner,
    store: &Store,
    database_path: Option<&Path>,
    repo: Option<&str>,
    now_epoch_s: i64,
    urgent: bool,
    deadline: Option<Instant>,
) -> ReclaimReport {
    let pool = config::load_config().unwrap_or_default().pool;
    let artifact_dirs = pool.build_artifact_dirs();
    let records = match store.list_workspaces_filtered(&WorkspaceListFilter {
        repo,
        ..Default::default()
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cube: compaction: failed to list workspaces: {e}");
            return ReclaimReport::default();
        }
    };
    if artifact_dirs.is_empty() {
        return ReclaimReport::builder()
            .skipped_workspaces(
                records
                    .into_iter()
                    .map(|r| SkippedWorkspaceCompaction {
                        workspace_id: r.workspace_id,
                        reason: "no_configured_artifact_dirs",
                    })
                    .collect(),
            )
            .build();
    }
    // The threshold is an upper bound on "last used at", so admitting
    // everything means i64::MAX, not i64::MIN — a workspace qualifies when its
    // last activity is at or before it.
    let idle_threshold = if urgent {
        i64::MAX
    } else {
        now_epoch_s.saturating_sub(pool.compact_idle_secs())
    };

    let mut report = ReclaimReport::default();
    let mut logged_deadline = false;
    for record in &records {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            if !logged_deadline {
                eprintln!("cube: compaction: time budget exhausted, deferring the rest to the next pass");
                logged_deadline = true;
            }
            report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                workspace_id: record.workspace_id.clone(),
                reason: "budget_exhausted",
            });
            continue;
        }
        // Leased is a hard stop, not a heuristic: a live worker's build tree
        // is in use, and cube does not get to decide otherwise.
        if record.state != WorkspaceState::Free {
            report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                workspace_id: record.workspace_id.clone(),
                reason: "leased",
            });
            continue;
        }
        if !workspace_path_exists(record) {
            report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                workspace_id: record.workspace_id.clone(),
                reason: "directory_missing",
            });
            continue;
        }
        if !is_idle_enough(record, idle_threshold) {
            report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                workspace_id: record.workspace_id.clone(),
                reason: "within_idle_window",
            });
            continue;
        }
        // Re-read state immediately before acting. The routine pass runs
        // without the repo lock, so a lease could have claimed this row
        // since the list above.
        match store.get_workspace_cleanup_status(&record.repo, &record.workspace_id) {
            Ok(Some(CleanupStatus::Catchup)) => {
                report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                    workspace_id: record.workspace_id.clone(),
                    reason: "catchup_running",
                });
                continue;
            }
            Ok(Some(CleanupStatus::Running)) => {
                report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                    workspace_id: record.workspace_id.clone(),
                    reason: "cleanup_running",
                });
                continue;
            }
            Err(error) => {
                report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                    workspace_id: record.workspace_id.clone(),
                    reason: "cleanup_status_failed",
                });
                eprintln!(
                    "cube: compaction: {}: could not read cleanup status, skipping: {error}",
                    record.workspace_id
                );
                continue;
            }
            Ok(None) | Ok(Some(CleanupStatus::Failed)) => {}
        }
        if !still_free_for_compaction(store, record) {
            report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                workspace_id: record.workspace_id.clone(),
                reason: "claimed_concurrently",
            });
            continue;
        }

        let before = DiskSpace::probe(&record.workspace_path).ok();
        let (removed, skip_reason) = compact_workspace(runner, &record.workspace_path, &artifact_dirs, deadline);
        if removed.is_empty() {
            report.skipped_workspaces.push(SkippedWorkspaceCompaction {
                workspace_id: record.workspace_id.clone(),
                reason: skip_reason,
            });
            continue;
        }
        let freed = before
            .zip(DiskSpace::probe(&record.workspace_path).ok())
            .map(|(before, after)| after.available_bytes.saturating_sub(before.available_bytes))
            .unwrap_or(0);

        report.workspaces_compacted += 1;
        report.dirs_removed += removed.len();
        report.available_delta_bytes = report.available_delta_bytes.saturating_add(freed);
        eprintln!(
            "cube: compaction: reclaimed {} from {} ({})",
            human_bytes(freed),
            record.workspace_id,
            removed.join(", "),
        );
        audit!(
            database_path,
            "workspace.compacted",
            repo = record.repo,
            workspace_id = record.workspace_id,
            dirs = &removed,
            urgent = urgent,
            idle_secs = idle_secs(record, now_epoch_s),
            available_delta_bytes = freed,
        );
        report.compacted.push(CompactedWorkspace {
            workspace_id: record.workspace_id.clone(),
            dirs: removed,
            available_delta_bytes: freed,
        });
    }
    report
}

/// Trim each repo's free workspaces down to its high-water mark.
///
/// This is the secondary mechanism, and deliberately the weaker one. It fires
/// only when a repo holds more *free* workspaces than the mark
/// ([`PoolConfig::max_free_workspaces`]), removes only down to that mark, and
/// removes the most-idle ones first so warm capacity survives. Leased
/// workspaces are neither counted nor candidates.
///
/// Every removal is verified with the same reuse probe the dirty-reclaim guard
/// uses. A workspace holding anything no remote has is skipped and left to the
/// retention pass, which salvages it to a durable record before resetting it;
/// it becomes eligible here on a later pass, once there is provably nothing to
/// lose. That means a repo whose surplus is entirely unpushed work will not
/// reach its mark, which is correct: the mark is a disk target, not a promise
/// that outranks somebody's afternoon.
///
/// The occupancy recheck, row removal and staging rename run under the repo
/// lock; the fetch probe, signalling and unlink run without it. The split is
/// deliberate and explained at the acquisition site in `trim_one_repo`.
pub(super) fn trim_free_workspaces_to_mark(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &Store,
    database_path: Option<&Path>,
    now_epoch_s: i64,
    deadline: Option<Instant>,
) -> ReclaimReport {
    let pool = config::load_config().unwrap_or_default().pool;
    let repos = match store.list_repos() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cube: pool trim: failed to list repos: {e}");
            return ReclaimReport::default();
        }
    };

    let mut report = ReclaimReport::default();
    for repo_record in &repos {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            eprintln!("cube: pool trim: time budget exhausted, deferring remaining repos to the next pass");
            break;
        }
        report.merge(trim_one_repo(
            runner,
            process_table,
            store,
            database_path,
            repo_record,
            TrimPass {
                mark: pool.max_free_workspaces(&repo_record.repo),
                now_epoch_s,
                deadline,
            },
        ));
    }
    report
}

/// Per-repo inputs of one trim pass.
struct TrimPass {
    mark: usize,
    now_epoch_s: i64,
    deadline: Option<Instant>,
}

fn trim_one_repo(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &Store,
    database_path: Option<&Path>,
    repo_record: &RepoRecord,
    pass: TrimPass,
) -> ReclaimReport {
    let TrimPass {
        mark,
        now_epoch_s,
        deadline,
    } = pass;
    let repo = repo_record.repo.as_str();
    // Lazy: discovered on first use (inside `remove_workspace_from_disk`), so
    // a repo pass that ends up removing nothing pays for no `bazel info`
    // probe, and a pass that removes many pays for exactly one, reused for
    // the whole repo. Probes the repo's own canonical source checkout — a
    // stable, always-present bazel workspace that cube itself never tears
    // down — rather than another cube-managed workspace (which could be
    // mid-removal itself in the same pass).
    let bazel_root_cache = BazelUserRootCache::new(runner, repo_record.source.clone().into_iter().collect());
    // Leftovers have no registry row and must be retried even below the pool mark.
    if let Ok(entries) = fs::read_dir(&repo_record.workspace_root) {
        for entry in entries.flatten() {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_prefix(".removing-")) else {
                continue;
            };
            if !id.starts_with(&repo_record.workspace_prefix) {
                continue;
            }
            let original = repo_record.workspace_root.join(id);
            // A reused identity can own the same output base; never sweep it.
            if original.exists() {
                continue;
            }
            if let Err(error) = reap_staged_leftover(
                process_table,
                database_path,
                repo_record,
                id,
                &original,
                &entry.path(),
                &bazel_root_cache,
            ) {
                eprintln!("cube: pool trim: {id}: leftover not cleared: {error}");
            }
        }
    }
    let free = free_workspaces(store, repo);
    let mut report = ReclaimReport::default();

    // Most idle first. A row cube has never leased (`None`) sorts oldest of
    // all — it is the strongest evidence nobody wants the workspace, and the
    // reuse probe below still has the final say.
    let mut candidates: Vec<&WorkspaceRecord> = free.iter().filter(|r| workspace_path_exists(r)).collect();
    candidates.sort_by_key(|r| r.last_activity_at_epoch_s.unwrap_or(i64::MIN));

    // Surplus is counted over the same filtered set the candidates come from,
    // not over every `Free` row. A phantom row — one whose directory was
    // deleted out from under cube and which reconcile has not forgotten yet —
    // occupies no disk, and the mark is a disk target; counting it would have
    // the trim remove that many *real* workspaces and leave the live free pool
    // below the mark.
    if candidates.len() <= mark {
        return report;
    }
    let free_on_disk = candidates.len();
    let surplus = free_on_disk - mark;

    let mut skipped_holding_work = 0usize;
    let mut probe_errors = 0usize;
    let mut budget_exhausted = 0usize;
    for record in candidates {
        if report.workspaces_removed >= surplus {
            break;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            eprintln!("cube: pool trim: time budget exhausted mid-repo, deferring the rest to the next pass");
            break;
        }
        if !still_free(store, record) {
            continue;
        }

        // Look before removing anything. The probe fetches first, so "does any
        // remote already have this?" is a current answer rather than a stale
        // local view, and `deadline` is threaded into the subprocess timeouts
        // so one unreachable remote cannot outlive the whole pass.
        let status = match probe_workspace_reuse(
            runner,
            database_path,
            &record.workspace_path,
            &repo_record.main_branch,
            deadline,
        ) {
            Ok(status) => status,
            Err(e) if jj::is_time_budget_error(&e) => {
                // Budget exhaustion, not a health verdict: this candidate was
                // never actually evaluated, so "keeping it" here is a
                // deferral to the next pass, not a decision that it holds
                // unreclaimable work. Counted and logged separately from
                // `probe_errors` so an operator reading either the log or the
                // audit trail can tell "we ran out of time" apart from "the
                // probe genuinely failed".
                budget_exhausted += 1;
                eprintln!(
                    "cube: pool trim: {}: time budget exhausted mid-probe, deferring (not evaluated): {e}",
                    record.workspace_id,
                );
                continue;
            }
            Err(e) => {
                probe_errors += 1;
                eprintln!(
                    "cube: pool trim: {}: reuse probe failed, keeping it: {e}",
                    record.workspace_id,
                );
                continue;
            }
        };
        if !status.is_reusable() {
            skipped_holding_work += 1;
            audit!(
                database_path,
                "workspace.trim_skipped",
                repo = repo,
                workspace_id = record.workspace_id,
                reason = "holds_unpushed_work",
                head_change_id = status.head_change_id(),
                unpushed_commits = status.unpushed_summary(),
            );
            continue;
        }

        // The network probe runs unlocked. Under the lease lock, recheck the
        // row, verify occupancy without signals, then forget and rename it out
        // of discovery. The kill/verify ladder and unlink run unlocked against
        // that unleaseable staging name. Refusals are retried independently on
        // later trim passes, including passes with no surplus.
        if let Err(error) = reap_removal_leftover(process_table, database_path, repo_record, record, &bazel_root_cache)
        {
            eprintln!(
                "cube: pool trim: {}: leftover not cleared: {error}",
                record.workspace_id
            );
            continue;
        }
        let lock_path = match repo_lock_path(repo, database_path) {
            Ok(path) => path,
            Err(e) => {
                eprintln!("cube: pool trim: {repo}: cannot resolve the repo lock, stopping: {e}");
                break;
            }
        };
        let staged = {
            let _lock = match RepoLock::acquire(&lock_path) {
                Ok(lock) => lock,
                Err(e) => {
                    eprintln!("cube: pool trim: {repo}: cannot take the repo lock, stopping: {e}");
                    break;
                }
            };
            // Re-read under the lock. The probe took a fetch to answer, which
            // is ample time for a lease to have claimed this row since the
            // check at the top of the iteration.
            if !still_free(store, record) {
                continue;
            }
            if !inspect_workspace_processes(process_table, &record.workspace_path).is_clean() {
                continue;
            }
            if let Err(e) = store.forget_workspace(&record.repo, &record.workspace_id) {
                eprintln!(
                    "cube: pool trim: {}: could not drop the registry row, leaving it alone: {e}",
                    record.workspace_id,
                );
                continue;
            }
            stage_prepared_workspace(runner, repo_record, record, deadline)
        };
        let staged_path = match staged {
            Ok(path) => path,
            Err(e) => {
                // The row is already gone but the directory is still where it
                // was, which is the self-healing half of the ordering: the next
                // lease rediscovers it and re-registers it as free. Nothing is
                // lost, this pass just did not reclaim it.
                eprintln!(
                    "cube: pool trim: {}: could not stage it for removal, leaving the directory in \
                     place for rediscovery: {e}",
                    record.workspace_id,
                );
                continue;
            }
        };

        match remove_workspace_from_disk(
            process_table,
            database_path,
            repo_record,
            record,
            &staged_path,
            RemovalAudit::Trim(TrimContext {
                now_epoch_s,
                mark,
                free_on_disk,
            }),
            &bazel_root_cache,
        ) {
            Ok(freed) => {
                report.workspaces_removed += 1;
                report.available_delta_bytes = report.available_delta_bytes.saturating_add(freed);
            }
            Err(e) => eprintln!("cube: pool trim: {}: removal failed: {e}", record.workspace_id),
        }
    }

    audit!(
        database_path,
        "pool.trim",
        repo = repo,
        // `free_before` is the set `surplus` was computed over — free rows
        // whose directory is actually on disk — so `free_before - mark ==
        // surplus` always reads true. `free_rows` is the raw row count; the
        // two differ exactly when phantom rows exist (a directory deleted out
        // from under cube that reconcile has not forgotten yet), and seeing
        // both is how an operator tells that apart from an under-removing
        // trim.
        free_before = free_on_disk,
        free_rows = free.len(),
        mark = mark,
        surplus = surplus,
        removed = report.workspaces_removed,
        skipped_holding_work = skipped_holding_work,
        probe_errors = probe_errors,
        budget_exhausted = budget_exhausted,
        available_delta_bytes = report.available_delta_bytes,
    );
    report
}

/// The trim's view of the repo at the moment one removal is decided, carried
/// alongside the workspace being removed so the audit line can say *why* it
/// happened — "one of 4 free against a mark of 2" — rather than just that it
/// did. `free_on_disk` is the count the surplus was computed over, so the
/// subtraction the line invites a reader to do actually works out.
#[derive(Debug, Clone, Copy)]
struct TrimContext {
    now_epoch_s: i64,
    mark: usize,
    free_on_disk: usize,
}

/// Why a workspace is being unlinked, for the log and audit line.
enum RemovalAudit<'a> {
    Trim(TrimContext),
    StuckPrune { reason: &'a str, age_secs: i64 },
}

/// The staging basename a workspace is moved to once its registry row is gone
/// and before its bytes are unlinked. The leading dot is load-bearing: it is
/// what keeps `discover_workspaces` — which matches on the repo's
/// `workspace_prefix` — from seeing the directory and re-registering it as a
/// free, leasable workspace while the unlink is in flight.
pub(super) fn removal_staging_name(workspace_id: &str) -> String {
    format!(".removing-{workspace_id}")
}

/// Take a workspace out of circulation: move it to a dotted staging name and
/// detach its registration from the shared canonical store.
///
/// Called with the repo lock **held**, and that is the whole point. Dropping
/// the registry row alone does not make a workspace unselectable, because the
/// lease path rebuilds the registry from disk (`discover_workspaces` +
/// `Store::sync_workspaces`) under this same lock, re-registering any directory
/// that still matches the repo's `workspace_prefix` as free. Only once the
/// directory is renamed out of the prefix is the workspace genuinely
/// unreachable, so rename and row-drop have to be one indivisible step. The
/// `jj workspace forget` is in here for the same reason: the id it names is
/// only unambiguously *this* workspace's while the lock excludes a concurrent
/// mint re-minting it.
///
/// Everything expensive — the `rm -rf` of the staged tree — is left to
/// [`remove_workspace_from_disk`], which runs unlocked. A crash between the two
/// leaves a `.removing-` directory that every subsequent trim pass retries.
/// A lease cannot discover that staging name.
///
/// `jj workspace forget` against the *canonical* store is what stops the
/// shared repo accumulating dead registrations — without it the removed
/// workspace's working-copy commit stays reachable and the objects behind it
/// are never collected, so the removal would free the checkout's bytes but not
/// the history's. It is the exact inverse of the `jj workspace add` in
/// `provision.rs` that created the attachment, bounded by
/// [`LOCAL_JJ_CMD_TIMEOUT`] like every other subprocess here, and best-effort:
/// a failure leaves cosmetic cruft in the shared store, not a broken pool.
#[cfg(test)]
pub(super) fn stage_workspace_for_removal(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    database_path: Option<&Path>,
    repo_record: &RepoRecord,
    record: &WorkspaceRecord,
    deadline: Option<Instant>,
) -> Result<PathBuf> {
    let cache = BazelUserRootCache::new(runner, repo_record.source.clone().into_iter().collect());
    reap_removal_leftover(process_table, database_path, repo_record, record, &cache)?;
    stage_prepared_workspace(runner, repo_record, record, deadline)
}

/// Clear only the unleaseable staging name before a new rename.
fn reap_removal_leftover(
    process_table: &dyn WorkspaceProcessTable,
    database_path: Option<&Path>,
    repo_record: &RepoRecord,
    record: &WorkspaceRecord,
    cache: &BazelUserRootCache<'_>,
) -> Result<()> {
    let staged_path = repo_record
        .workspace_root
        .join(removal_staging_name(&record.workspace_id));
    if staged_path.exists() {
        if record.workspace_path.exists() {
            // The id was reused: only the old staging tree belongs to this
            // leftover. Its original Bazel identity now belongs to the new row, so the
            // sweep does not follow the staged tree's bazel-out symlink.
            let sweep = ensure_reused_leftover_removal(process_table, &record.workspace_id, &staged_path, |refused| {
                audit_sweep(
                    database_path,
                    &record.repo,
                    &record.workspace_id,
                    "remove-leftover",
                    refused,
                );
            })?;
            audit_sweep(
                database_path,
                &record.repo,
                &record.workspace_id,
                "remove-leftover",
                &sweep,
            );
            fs::remove_dir_all(&staged_path).map_err(|source| crate::app::errors::CubeError::WorkspaceDirRemove {
                path: staged_path.clone(),
                source,
            })?;
        } else {
            reap_staged_leftover(
                process_table,
                database_path,
                repo_record,
                &record.workspace_id,
                &record.workspace_path,
                &staged_path,
                cache,
            )?;
        }
    }
    Ok(())
}

fn reap_staged_leftover(
    table: &dyn WorkspaceProcessTable,
    database_path: Option<&Path>,
    repo: &RepoRecord,
    id: &str,
    original: &Path,
    staged: &Path,
    cache: &BazelUserRootCache<'_>,
) -> Result<()> {
    let audit_leftover =
        |sweep: &workspace_procs::ReapReport| audit_sweep(database_path, &repo.repo, id, "remove-leftover", sweep);
    let sweep = ensure_staged_removal(table, id, staged, original, audit_leftover)?;
    audit_leftover(&sweep);
    if let CleanupOutcome::Failed(error) = cleanup_output_base_for_workspace(cache, original) {
        return Err(crate::app::errors::CubeError::InvalidArgument(format!(
            "output-base cleanup for {id} failed: {error}"
        )));
    }
    fs::remove_dir_all(staged).map_err(|source| crate::app::errors::CubeError::WorkspaceDirRemove {
        path: staged.to_path_buf(),
        source,
    })?;
    Ok(())
}

/// The lock-held half of staging: one rename and the shared-store forget.
fn stage_prepared_workspace(
    runner: &dyn CommandRunner,
    repo_record: &RepoRecord,
    record: &WorkspaceRecord,
    deadline: Option<Instant>,
) -> Result<PathBuf> {
    let staged_path = repo_record
        .workspace_root
        .join(removal_staging_name(&record.workspace_id));
    fs::rename(&record.workspace_path, &staged_path).map_err(|source| {
        crate::app::errors::CubeError::WorkspaceDirRemove {
            path: record.workspace_path.clone(),
            source,
        }
    })?;

    if let Some(canonical) = &repo_record.source {
        let invocation = CommandInvocation {
            cwd: repo_record.workspace_root.clone(),
            program: "jj".to_string(),
            args: vec![
                "--ignore-working-copy".to_string(),
                "-R".to_string(),
                canonical.display().to_string(),
                "workspace".to_string(),
                "forget".to_string(),
                record.workspace_id.clone(),
            ],
            env: vec![],
        };
        let forget = match budgeted_timeout(deadline, LOCAL_JJ_CMD_TIMEOUT) {
            Some(timeout) => runner.run_with_timeout(&invocation, timeout),
            None => Err(crate::app::errors::CubeError::CommandTimedOut {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                timeout_secs: 0,
            }),
        };
        if let Err(e) = forget {
            eprintln!(
                "warning: cube staged {} for removal but could not forget its registration in the \
                 shared store: {e}",
                record.workspace_id,
            );
        }
    }

    Ok(staged_path)
}

/// The workspace [`expunge_stuck_workspace`] is about to destroy.
pub(super) struct StuckExpungeTarget<'a> {
    pub repo: &'a RepoRecord,
    pub workspace: &'a WorkspaceRecord,
    pub bazel_root_cache: &'a BazelUserRootCache<'a>,
    pub reason: &'a str,
    pub age_secs: i64,
}

/// Forget, stage, and unlink a free workspace that the stuck-prune pass has
/// already decided is safe to destroy. Rechecks that the row is still `free`
/// under the repo lock; a running cleanup mark from this pass is allowed
/// (the row is about to be deleted).
pub(super) fn expunge_stuck_workspace(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &Store,
    database_path: Option<&Path>,
    target: StuckExpungeTarget<'_>,
    deadline: Option<Instant>,
) -> Result<u64> {
    reap_removal_leftover(
        process_table,
        database_path,
        target.repo,
        target.workspace,
        target.bazel_root_cache,
    )?;
    let lock_path = repo_lock_path(&target.workspace.repo, database_path)?;
    let staged = {
        let _lock = RepoLock::acquire(&lock_path)?;
        if !still_free_for_stuck_prune(store, target.workspace) {
            return Err(crate::app::errors::CubeError::InvalidArgument(format!(
                "{} is no longer free; skipping prune",
                target.workspace.workspace_id
            )));
        }
        store.forget_workspace(&target.workspace.repo, &target.workspace.workspace_id)?;
        stage_prepared_workspace(runner, target.repo, target.workspace, deadline)?
    };
    remove_workspace_from_disk(
        process_table,
        database_path,
        target.repo,
        target.workspace,
        &staged,
        RemovalAudit::StuckPrune {
            reason: target.reason,
            age_secs: target.age_secs,
        },
        target.bazel_root_cache,
    )
}

fn still_free_for_stuck_prune(store: &Store, record: &WorkspaceRecord) -> bool {
    store
        .list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some(&record.repo),
            workspace_id: Some(&record.workspace_id),
            ..Default::default()
        })
        .ok()
        .and_then(|mut v| v.pop())
        .is_some_and(|r| r.state == WorkspaceState::Free)
}

/// Unlink a workspace already staged out of circulation by
/// [`stage_prepared_workspace`], and clear up everything else it left
/// behind.
///
/// Called with the repo lock **released**, which is safe precisely because
/// staging already happened under it: the tree at `staged_path` no longer
/// matches the repo's `workspace_prefix`, so no lease can rediscover it, and
/// its registry row and shared-store registration are both already gone. There
/// is nothing left for the unlink to race, so the seconds it takes on a ~600 MB
/// checkout are seconds no lease or release for this repo spends blocked.
fn remove_workspace_from_disk(
    process_table: &dyn WorkspaceProcessTable,
    database_path: Option<&Path>,
    repo_record: &RepoRecord,
    record: &WorkspaceRecord,
    staged_path: &Path,
    audit: RemovalAudit<'_>,
    bazel_root_cache: &BazelUserRootCache<'_>,
) -> Result<u64> {
    // This is the first signalling sweep. Match cwd under the staged name,
    // retaining the original identity only for Bazel output-base discovery.
    let sweep = ensure_staged_removal(
        process_table,
        &record.workspace_id,
        staged_path,
        &record.workspace_path,
        |refused| {
            audit_sweep(
                database_path,
                &record.repo,
                &record.workspace_id,
                "remove-staged",
                refused,
            );
        },
    )?;
    audit_sweep(
        database_path,
        &record.repo,
        &record.workspace_id,
        "remove-staged",
        &sweep,
    );
    let before = DiskSpace::probe(&repo_record.workspace_root).ok();
    fs::remove_dir_all(staged_path).map_err(|source| crate::app::errors::CubeError::WorkspaceDirRemove {
        path: staged_path.to_path_buf(),
        source,
    })?;
    let freed = before
        .zip(DiskSpace::probe(&repo_record.workspace_root).ok())
        .map(|(before, after)| after.available_bytes.saturating_sub(before.available_bytes))
        .unwrap_or(0);

    if let Err(e) = cleanup_workspace_logs(&record.workspace_id) {
        eprintln!(
            "warning: failed to clean up workspace logs for {}: {e}",
            record.workspace_id
        );
    }

    // `record.workspace_path` is the workspace's original (pre-staging-
    // rename) path — the one bazel actually hashed to derive its output
    // base — not `staged_path`.
    match cleanup_output_base_for_workspace(bazel_root_cache, &record.workspace_path) {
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

    match audit {
        RemovalAudit::Trim(context) => {
            eprintln!(
                "cube: pool trim: removed {} (idle {}s; {} free for {}, mark {}), reclaiming {}",
                record.workspace_id,
                idle_secs(record, context.now_epoch_s),
                context.free_on_disk,
                record.repo,
                context.mark,
                human_bytes(freed),
            );
            audit!(
                database_path,
                "workspace.gc_removed",
                repo = record.repo,
                workspace_id = record.workspace_id,
                workspace_path = record.workspace_path.display().to_string(),
                prior_health = record.health_status.map(|h| h.as_str()),
                prior_holder = record.last_holder.as_deref(),
                prior_task = record.last_task.as_deref(),
                idle_secs = idle_secs(record, context.now_epoch_s),
                free_before = context.free_on_disk,
                mark = context.mark,
                available_delta_bytes = freed,
            );
        }
        RemovalAudit::StuckPrune { reason, age_secs } => {
            eprintln!(
                "cube: stuck prune: removed {} ({reason}, age {age_secs}s), reclaiming {}",
                record.workspace_id,
                human_bytes(freed),
            );
            audit!(
                database_path,
                "workspace.stuck_pruned",
                repo = record.repo,
                workspace_id = record.workspace_id,
                workspace_path = record.workspace_path.display().to_string(),
                prior_health = record.health_status.map(|h| h.as_str()),
                prior_holder = record.last_holder.as_deref(),
                prior_task = record.last_task.as_deref(),
                prior_release_reason = record.last_release_reason.as_deref(),
                reason = reason,
                age_secs = age_secs,
                available_delta_bytes = freed,
            );
        }
    }
    Ok(freed)
}

/// A disk-pressure reading taken on the lease path, and what reclamation did
/// about it. Returned only when the volume was actually below its floor —
/// this is the record of an intervention, not a routine measurement.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct DiskPressureRelief {
    pub(super) before: DiskSpace,
    pub(super) after: DiskSpace,
    pub(super) floor_bytes: u64,
    pub(super) report: ReclaimReport,
    pub(super) orphan_bazel_bases: OrphanBazelReclaimReport,
    /// Whether the volume cleared its floor once reclamation was done. `false`
    /// does not fail the lease: reusing an existing workspace costs no disk
    /// and is still allowed. It only means a *mint* in this same call will be
    /// refused by [`assert_mint_headroom`].
    pub(super) recovered: bool,
}

/// Compact lease-JSON view of [`DiskPressureRelief`]. Per-candidate skip
/// arrays are omitted; callers get counts plus the compact/removed work that
/// actually happened.
#[derive(Debug, Clone, serde::Serialize, bon::Builder)]
pub(super) struct DiskPressureLeaseSummary {
    pub(super) before: DiskSpace,
    pub(super) after: DiskSpace,
    pub(super) floor_bytes: u64,
    pub(super) recovered: bool,
    pub(super) workspaces_compacted: usize,
    pub(super) dirs_removed: usize,
    pub(super) workspaces_removed: usize,
    pub(super) workspace_skip_counts: BTreeMap<&'static str, usize>,
    pub(super) orphan_reclaim_enabled: bool,
    pub(super) orphan_candidates_examined: usize,
    pub(super) orphan_output_bases_removed: usize,
    pub(super) output_base_skip_counts: BTreeMap<&'static str, usize>,
    pub(super) output_base_failures:
        crate::app::orphan_bazel_bases::BoundedDetails<crate::app::orphan_bazel_bases::FailedOrphanBase>,
    pub(super) unknown_cwd_ignored: crate::app::orphan_bazel_bases::BoundedDetails<String>,
    pub(super) compacted: Vec<CompactedWorkspace>,
    pub(super) removed_output_bases: Vec<crate::app::orphan_bazel_bases::RemovedOrphanBase>,
}

impl DiskPressureRelief {
    pub(super) fn lease_summary(&self) -> DiskPressureLeaseSummary {
        DiskPressureLeaseSummary {
            before: self.before,
            after: self.after,
            floor_bytes: self.floor_bytes,
            recovered: self.recovered,
            workspaces_compacted: self.report.workspaces_compacted,
            dirs_removed: self.report.dirs_removed,
            workspaces_removed: self.report.workspaces_removed,
            workspace_skip_counts: self.report.workspace_skip_counts(),
            orphan_reclaim_enabled: self.orphan_bazel_bases.enabled,
            orphan_candidates_examined: self.orphan_bazel_bases.candidates_examined,
            orphan_output_bases_removed: self.orphan_bazel_bases.removed.len(),
            output_base_skip_counts: self.orphan_bazel_bases.skip_counts(),
            output_base_failures: self.orphan_bazel_bases.failures_for_audit(),
            unknown_cwd_ignored: self.orphan_bazel_bases.unknown_cwd_for_audit(),
            compacted: self.report.compacted.clone(),
            removed_output_bases: self.orphan_bazel_bases.removed.clone(),
        }
    }
}

/// Shared inputs for a disk-pressure pass so [`relieve_disk_pressure`] does
/// not grow an 8-argument parameter list.
pub(super) struct DiskPressureContext<'a> {
    pub(super) runner: &'a dyn CommandRunner,
    pub(super) process_table: &'a dyn WorkspaceProcessTable,
    pub(super) store: &'a Store,
    pub(super) database_path: Option<&'a Path>,
}

/// If the pool's volume is below its free-space floor, reclaim orphaned Bazel
/// output bases whose workspace directory no longer exists first, then compact
/// free workspaces' in-tree build-artifact directories if the volume is still
/// below the floor, and re-measure.
///
/// Warm output bases of existing workspaces are deliberately untouched here:
/// orphan bases belong to vanished checkouts and cost the warm pool nothing,
/// whereas live workspaces' out-of-tree caches are deferred to the detached
/// repo-cleanup pass if orphan removal and in-tree compaction cannot recover
/// the shortfall.
///
/// Returns `None` when the volume is above its floor, or when the probe itself
/// fails — an unreadable `statvfs` must never be the reason a lease does
/// something drastic.
pub(super) fn relieve_disk_pressure(
    ctx: &DiskPressureContext<'_>,
    repo: &str,
    workspace_root: &Path,
    now_epoch_s: i64,
    deadline: Option<Instant>,
) -> Option<DiskPressureRelief> {
    let pool = config::load_config().unwrap_or_default().pool;
    let before = DiskSpace::probe(workspace_root).ok()?;
    let floor_bytes = pool.free_space_floor_bytes(before.total_bytes);
    if !before.is_below(floor_bytes) {
        return None;
    }

    eprintln!(
        "cube: disk pressure: {} free on the volume holding {} (floor {}); reclaiming orphaned \
         Bazel output bases and compacting free workspaces for `{repo}` before continuing",
        human_bytes(before.available_bytes),
        workspace_root.display(),
        human_bytes(floor_bytes),
    );
    let orphan_bazel_bases = reclaim_orphaned_bazel_output_bases(
        ctx.process_table,
        ctx.store,
        &OrphanReclaimOptions {
            database_path: ctx.database_path,
            volume_paths: &[workspace_root.to_path_buf()],
            dry_run: false,
            deadline,
            scan_roots: None,
            force: false,
        },
    );
    if !orphan_bazel_bases.removed.is_empty() || orphan_bazel_bases.deadline_reached {
        // Ensure periodic cleanup stays eligible to drain remaining orphans or
        // follow up if pressure returns.
        let _ = ctx.store.set_pool_metadata_i(POOL_GC_CLEANUP_PROGRESS_KEY, 1);
    }

    let recovered_by_orphans = !orphan_bazel_bases.removed.is_empty()
        && DiskSpace::probe(workspace_root).is_ok_and(|space| !space.is_below(floor_bytes));

    let report = if recovered_by_orphans {
        let skipped = ctx
            .store
            .list_workspaces_filtered(&WorkspaceListFilter {
                repo: Some(repo),
                ..Default::default()
            })
            .unwrap_or_default()
            .into_iter()
            .map(|r| SkippedWorkspaceCompaction {
                workspace_id: r.workspace_id,
                reason: "recovered_after_orphan_reclaim",
            })
            .collect();
        ReclaimReport::builder().skipped_workspaces(skipped).build()
    } else {
        compact_free_workspaces(
            ctx.runner,
            ctx.store,
            ctx.database_path,
            Some(repo),
            now_epoch_s,
            true,
            deadline,
        )
    };
    let after = DiskSpace::probe(workspace_root).unwrap_or(before);
    let recovered = !after.is_below(floor_bytes);
    let output_base_skips = orphan_bazel_bases.skips_for_audit();
    let workspace_skips = report.skips_for_audit();

    audit!(
        ctx.database_path,
        "pool.disk_pressure",
        repo = repo,
        workspace_root = workspace_root.display().to_string(),
        floor_bytes = floor_bytes,
        total_bytes = before.total_bytes,
        available_before_bytes = before.available_bytes,
        available_after_bytes = after.available_bytes,
        shortfall_before_bytes = before.shortfall_below(floor_bytes),
        shortfall_after_bytes = after.shortfall_below(floor_bytes),
        workspaces_compacted = report.workspaces_compacted,
        dirs_removed = report.dirs_removed,
        compacted_workspaces = &report.compacted,
        workspace_skips = &workspace_skips,
        workspace_skip_counts = report.workspace_skip_counts(),
        orphan_reclaim_enabled = orphan_bazel_bases.enabled,
        bazel_roots_scanned = &orphan_bazel_bases.roots_scanned,
        orphan_candidates_examined = orphan_bazel_bases.candidates_examined,
        orphan_output_bases_removed = orphan_bazel_bases.removed.len(),
        removed_output_bases = &orphan_bazel_bases.removed,
        output_base_skips = &output_base_skips,
        output_base_skip_counts = orphan_bazel_bases.skip_counts(),
        output_base_failures = orphan_bazel_bases.failures_for_audit(),
        unknown_cwd_ignored = orphan_bazel_bases.unknown_cwd_for_audit(),
        recovered = recovered,
    );
    if !recovered {
        eprintln!(
            "cube: disk pressure: still {} free after removing {} orphaned Bazel base(s) and \
             compacting {} workspace(s) (floor {}); leasing an existing workspace remains \
             available, growing the pool does not",
            human_bytes(after.available_bytes),
            orphan_bazel_bases.removed.len(),
            report.workspaces_compacted,
            human_bytes(floor_bytes),
        );
    }
    Some(
        DiskPressureRelief::builder()
            .before(before)
            .after(after)
            .floor_bytes(floor_bytes)
            .report(report)
            .orphan_bazel_bases(orphan_bazel_bases)
            .recovered(recovered)
            .build(),
    )
}

/// Refuse to mint a workspace onto a volume below its free-space floor.
///
/// Called from the one place that grows the pool, so every mint path — the
/// ordinary one and the dirty-reclaim retry — is covered by construction.
///
/// A failed probe is explicitly *not* a refusal. cube ran for its whole life
/// without knowing anything about disk, so a host whose `statvfs` cube cannot
/// read must keep working exactly as it did before rather than losing the
/// ability to lease.
pub(super) fn assert_mint_headroom(repo: &str, workspace_root: &Path) -> Result<()> {
    let pool = config::load_config().unwrap_or_default().pool;
    let Ok(space) = DiskSpace::probe(workspace_root) else {
        eprintln!(
            "warning: cube could not read free space for {}; provisioning without a disk check",
            workspace_root.display(),
        );
        return Ok(());
    };
    let floor_bytes = pool.free_space_floor_bytes(space.total_bytes);
    if !space.is_below(floor_bytes) {
        return Ok(());
    }
    Err(crate::app::errors::CubeError::InsufficientDiskSpace {
        repo: repo.to_string(),
        workspace_root: workspace_root.to_path_buf(),
        available: human_bytes(space.available_bytes),
        floor: human_bytes(floor_bytes),
        shortfall: human_bytes(space.shortfall_below(floor_bytes)),
    })
}

/// Whether any repo currently holds more free workspaces than its mark.
///
/// Read-only and DB-only, so the pool-GC throttle can ask it cheaply: a pass
/// that ran out of budget with a surplus still outstanding should retry in
/// minutes rather than sleep for a day (see `POOL_GC_BACKLOG_RETRY_SECS`).
///
/// A raw surplus is necessary but not sufficient for that: a repo whose
/// surplus is entirely unpushed work stays over its mark permanently and
/// correctly, and retrying every five minutes forever would buy nothing. The
/// caller therefore pairs this with the previous pass's trim outcome
/// (`POOL_GC_TRIM_PROGRESS_KEY`) — see `maybe_trigger_pool_gc`.
pub(super) fn has_free_workspace_surplus(store: &Store) -> bool {
    let pool = config::load_config().unwrap_or_default().pool;
    let Ok(repos) = store.list_repos() else {
        return false;
    };
    repos
        .iter()
        .any(|r| free_workspaces(store, &r.repo).len() > pool.max_free_workspaces(&r.repo))
}

/// Every workspace of `repo` that is not leased.
///
/// All of them count toward the high-water mark, dirty and quarantined
/// included: they all occupy disk, which is the quantity the mark bounds.
/// Whether a given one may actually be *removed* is a separate question, and
/// the reuse probe answers it.
fn free_workspaces(store: &Store, repo: &str) -> Vec<WorkspaceRecord> {
    store
        .list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some(repo),
            ..Default::default()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.state == WorkspaceState::Free)
        .collect()
}

/// Re-read one row and confirm it is still free and not being cleaned,
/// immediately before acting on it. Any read failure answers "no" — losing a
/// reclamation is free, acting on a workspace someone just leased is not.
fn still_free(store: &Store, record: &WorkspaceRecord) -> bool {
    // A workspace a repo-declared cleanup is working on (or has failed on and
    // is withheld for) is not this pass's to remove.
    let cleanup_mark_free = store
        .get_workspace_cleanup_status(&record.repo, &record.workspace_id)
        .is_ok_and(|status| status.is_none());
    cleanup_mark_free && still_free_for_compaction(store, record)
}

/// Re-read one row and confirm it is still `free`. Compaction uses this after
/// it has already decided a `Failed` cleanup mark does not withhold the
/// in-tree artifact dirs; a `Running` cleanup was skipped by the caller.
fn still_free_for_compaction(store: &Store, record: &WorkspaceRecord) -> bool {
    store
        .list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some(&record.repo),
            workspace_id: Some(&record.workspace_id),
            ..Default::default()
        })
        .ok()
        .and_then(|mut v| v.pop())
        .is_some_and(|r| r.state == WorkspaceState::Free)
}

fn is_idle_enough(record: &WorkspaceRecord, idle_threshold_epoch_s: i64) -> bool {
    record.last_activity_at_epoch_s.unwrap_or(i64::MIN) <= idle_threshold_epoch_s
}

fn idle_secs(record: &WorkspaceRecord, now_epoch_s: i64) -> i64 {
    record
        .last_activity_at_epoch_s
        .map(|at| now_epoch_s.saturating_sub(at))
        .unwrap_or(-1)
}
