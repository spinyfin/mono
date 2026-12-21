//! Background pruning of workspaces that stay quarantined, dirty, or
//! probe-failing past a threshold.
//!
//! Warm idle workspaces are the pool's purpose and are never candidates.
//! Leased workspaces are never touched. There is no size-based cap: a
//! workspace is removed only because it has been unusable for longer than
//! the configured age, after recovery with a non-lease time budget failed.
//! Work marked `unpushed_work_preserved` is left for the retention path.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use workspace_procs::WorkspaceProcessTable;

use crate::app::errors::CubeError;
use crate::audit;
use crate::command_runner::CommandRunner;
use crate::config;
use crate::lock::RepoLock;
use crate::metadata::{WorkspaceHealth, WorkspaceRecord, WorkspaceState};
use crate::store::{Store, WorkspaceListFilter};

use crate::app::bazel_output_base::BazelUserRootCache;
use crate::app::health::{WorkspaceHealthOutcome, check_workspace_health_within, probe_workspace_reuse};
use crate::app::jj::{self, workspace_path_exists};
use crate::app::process_guard::{audit_sweep, ensure_no_live_processes_or};
use crate::app::reclaim::{StuckExpungeTarget, expunge_stuck_workspace};
use crate::app::reset::{PRESERVED_UNPUSHED_RELEASE_REASON, reset_workspace_after_fetch_within};
use crate::app::util::repo_lock_path;
use crate::app::workspace::DIRTY_RECLAIM_QUARANTINE_REASON;

/// Per-workspace recovery budget on this pass. Lease-path quarantine reclaim
/// is 5s and routinely exhausts before `jj git fetch` starts (303
/// budget-exhausted vs 30 cleared in the week of 2026-12-14). Matching
/// [`jj::network_cmd_total_bound`] is what makes "try recovery first"
/// actually run a fetch, including lock wait and retry backoff.
fn stuck_prune_recovery_budget() -> Duration {
    jj::network_cmd_total_bound()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(super) struct StuckPruneReport {
    pub(super) pruned: usize,
    pub(super) preserved_unpushed: usize,
    pub(super) recovered: usize,
    pub(super) skipped_off: bool,
}

impl StuckPruneReport {
    pub(super) fn is_empty(self) -> bool {
        self.pruned == 0 && self.preserved_unpushed == 0 && self.recovered == 0
    }
}

#[derive(Debug, Clone, Copy)]
struct StuckReason {
    kind: &'static str,
    age_secs: i64,
}

/// Cheap, DB-only check used by pool GC to decide whether to spawn the
/// detached periodic-cleanup process. False when the kill switch is off.
pub(super) fn has_stuck_prune_candidates(store: &Store, now_epoch_s: i64) -> bool {
    let pool = config::load_config().unwrap_or_default().pool;
    if !pool.prune_stuck_workspaces() {
        return false;
    }
    let probe_failed = store.probe_failed_since_by_workspace().unwrap_or_default();
    let Ok(records) = store.list_workspaces_filtered(&WorkspaceListFilter::default()) else {
        return false;
    };
    records.iter().any(|record| {
        matches!(
            eligibility(record, &probe_failed, now_epoch_s, &pool),
            Eligibility::Eligible(_)
        )
    })
}

/// Whether the prune pass would act on a row. Shared by the backlog predicate
/// and the pass itself so a row the pass always skips can never keep pool GC
/// on its short retry interval.
enum Eligibility {
    NotStuck,
    /// Stuck, but holding work the retention path owns.
    Preserved(StuckReason),
    MissingDir,
    Eligible(StuckReason),
}

fn eligibility(
    record: &WorkspaceRecord,
    probe_failed: &HashMap<(String, String), i64>,
    now_epoch_s: i64,
    pool: &config::PoolConfig,
) -> Eligibility {
    let Some(reason) = stuck_reason(record, probe_failed, now_epoch_s, pool) else {
        return Eligibility::NotStuck;
    };
    if record.last_release_reason.as_deref() == Some(PRESERVED_UNPUSHED_RELEASE_REASON) {
        return Eligibility::Preserved(reason);
    }
    if !workspace_path_exists(record) {
        return Eligibility::MissingDir;
    }
    Eligibility::Eligible(reason)
}

/// Walk free workspaces and remove those that have stayed quarantined, dirty,
/// conflicted, or probe-failing past the configured thresholds, after first
/// trying the normal recovery with a non-lease time budget.
pub(super) fn prune_stuck_workspaces(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &Store,
    database_path: Option<&Path>,
    now_epoch_s: i64,
) -> StuckPruneReport {
    let pool = config::load_config().unwrap_or_default().pool;
    if !pool.prune_stuck_workspaces() {
        return StuckPruneReport {
            skipped_off: true,
            ..StuckPruneReport::default()
        };
    }

    let records = match store.list_workspaces_filtered(&WorkspaceListFilter::default()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cube: stuck prune: failed to list workspaces: {e}");
            return StuckPruneReport::default();
        }
    };
    let probe_failed = store.probe_failed_since_by_workspace().unwrap_or_default();
    let mut report = StuckPruneReport::default();

    for record in records {
        match eligibility(&record, &probe_failed, now_epoch_s, &pool) {
            Eligibility::NotStuck | Eligibility::MissingDir => continue,
            Eligibility::Preserved(reason) => {
                report.preserved_unpushed += 1;
                audit_preserved(database_path, &record, reason);
                continue;
            }
            Eligibility::Eligible(_) => {}
        }

        match prune_one(runner, process_table, store, database_path, &record, now_epoch_s, &pool) {
            PruneOutcome::Pruned => report.pruned += 1,
            PruneOutcome::Recovered => report.recovered += 1,
            PruneOutcome::PreservedUnpushed => report.preserved_unpushed += 1,
            PruneOutcome::Skipped => {}
        }
    }
    report
}

fn audit_preserved(database_path: Option<&Path>, record: &WorkspaceRecord, reason: StuckReason) {
    eprintln!(
        "cube: stuck prune: {}: holding unpushed work, leaving in place",
        record.workspace_id,
    );
    audit!(
        database_path,
        "workspace.stuck_prune_skipped",
        repo = record.repo,
        workspace_id = record.workspace_id,
        reason = "unpushed_work_preserved",
        stuck_kind = reason.kind,
        age_secs = reason.age_secs,
    );
}

enum PruneOutcome {
    Pruned,
    Recovered,
    PreservedUnpushed,
    Skipped,
}

fn prune_one(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &Store,
    database_path: Option<&Path>,
    record: &WorkspaceRecord,
    now_epoch_s: i64,
    pool: &config::PoolConfig,
) -> PruneOutcome {
    let Ok(lock_path) = repo_lock_path(&record.repo, database_path) else {
        return PruneOutcome::Skipped;
    };
    let retention_path = lock_path.with_extension(format!("{}.retention.lock", record.workspace_id));
    let Ok(Some(_retention_lock)) = RepoLock::try_acquire(&retention_path) else {
        return PruneOutcome::Skipped;
    };
    {
        let Ok(Some(_lock)) = RepoLock::try_acquire(&lock_path) else {
            return PruneOutcome::Skipped;
        };
        if !store
            .begin_retention_cleanup(&record.repo, &record.workspace_id, now_epoch_s)
            .unwrap_or(false)
        {
            return PruneOutcome::Skipped;
        }
    }
    let _reservation = RetentionReservation {
        store,
        record,
        started: now_epoch_s,
    };

    // The pass listed rows minutes ago. Decide on the row as it is now that it
    // is reserved: a lease and release in between may have cleaned it or
    // marked it as holding unpushed work.
    let fresh = match store.list_workspaces_filtered(&WorkspaceListFilter {
        repo: Some(&record.repo),
        workspace_id: Some(&record.workspace_id),
        ..WorkspaceListFilter::default()
    }) {
        Ok(rows) => rows.into_iter().next(),
        Err(_) => None,
    };
    let Some(fresh) = fresh else {
        return PruneOutcome::Skipped;
    };
    let probe_failed = store.probe_failed_since_by_workspace().unwrap_or_default();
    let reason = match eligibility(&fresh, &probe_failed, now_epoch_s, pool) {
        Eligibility::Eligible(reason) => reason,
        Eligibility::Preserved(reason) => {
            audit_preserved(database_path, &fresh, reason);
            return PruneOutcome::PreservedUnpushed;
        }
        Eligibility::NotStuck | Eligibility::MissingDir => return PruneOutcome::Skipped,
    };
    let record = &fresh;

    let reaped = ensure_no_live_processes_or(process_table, &record.workspace_id, &record.workspace_path, |refused| {
        audit_sweep(
            database_path,
            &record.repo,
            &record.workspace_id,
            "stuck-prune",
            refused,
        );
    });
    match reaped {
        Ok(sweep) => audit_sweep(database_path, &record.repo, &record.workspace_id, "stuck-prune", &sweep),
        Err(error) => {
            eprintln!(
                "cube: stuck prune: {}: leaving in place, processes not cleared: {error}",
                record.workspace_id,
            );
            return PruneOutcome::Skipped;
        }
    }

    let deadline = Instant::now() + stuck_prune_recovery_budget();
    match try_recover(runner, store, database_path, record, deadline) {
        Recovered::Yes => {
            eprintln!(
                "cube: stuck prune: {}: recovered ({}); keeping the workspace",
                record.workspace_id, reason.kind,
            );
            audit!(
                database_path,
                "workspace.stuck_prune_recovered",
                repo = record.repo,
                workspace_id = record.workspace_id,
                stuck_kind = reason.kind,
                age_secs = reason.age_secs,
            );
            return PruneOutcome::Recovered;
        }
        Recovered::HoldsUnpushed => {
            eprintln!(
                "cube: stuck prune: {}: reuse probe found unpushed work, leaving in place",
                record.workspace_id,
            );
            audit!(
                database_path,
                "workspace.stuck_prune_skipped",
                repo = record.repo,
                workspace_id = record.workspace_id,
                reason = "holds_unpushed_work",
                stuck_kind = reason.kind,
                age_secs = reason.age_secs,
            );
            return PruneOutcome::PreservedUnpushed;
        }
        Recovered::Unverified => {
            audit!(
                database_path,
                "workspace.stuck_prune_skipped",
                repo = record.repo,
                workspace_id = record.workspace_id,
                reason = "recovery_unverified",
                stuck_kind = reason.kind,
                age_secs = reason.age_secs,
            );
            return PruneOutcome::Skipped;
        }
        Recovered::Uninspectable if record.last_release_reason.as_deref() == Some(DIRTY_RECLAIM_QUARANTINE_REASON) => {
            // A quarantine from a dirty reclaim marks a tree that held work
            // when its holder left; if jj cannot even read it, the removal
            // path would destroy that work unseen.
            eprintln!(
                "cube: stuck prune: {}: dirty-reclaim quarantine that cannot be inspected, leaving in place",
                record.workspace_id,
            );
            audit!(
                database_path,
                "workspace.stuck_prune_skipped",
                repo = record.repo,
                workspace_id = record.workspace_id,
                reason = "uninspectable_dirty_quarantine",
                stuck_kind = reason.kind,
                age_secs = reason.age_secs,
            );
            return PruneOutcome::Skipped;
        }
        Recovered::Uninspectable | Recovered::ResetFailed => {}
    }

    let Some(repo_record) = store.get_repo(&record.repo).ok().flatten() else {
        eprintln!(
            "cube: stuck prune: {}: repo {} not found, skipping",
            record.workspace_id, record.repo,
        );
        return PruneOutcome::Skipped;
    };
    let cache = BazelUserRootCache::new(runner, repo_record.source.clone().into_iter().collect());
    match expunge_stuck_workspace(
        runner,
        process_table,
        store,
        database_path,
        StuckExpungeTarget {
            repo: &repo_record,
            workspace: record,
            bazel_root_cache: &cache,
            reason: reason.kind,
            age_secs: reason.age_secs,
        },
        None,
    ) {
        Ok(_) => PruneOutcome::Pruned,
        Err(error) => {
            eprintln!("cube: stuck prune: {}: removal failed: {error}", record.workspace_id,);
            PruneOutcome::Skipped
        }
    }
}

enum Recovered {
    /// The workspace is usable again and stays.
    Yes,
    /// The reuse probe found work no remote holds.
    HoldsUnpushed,
    /// Whether the workspace holds unpushed work could not be established
    /// (reuse-probe or repo lookup failure, out of time). Never removed.
    Unverified,
    /// `jj status` cannot read the tree within the whole recovery budget, or
    /// the directory is a husk.
    Uninspectable,
    /// The reuse probe showed nothing to lose, but the reset failed.
    ResetFailed,
}

fn try_recover(
    runner: &dyn CommandRunner,
    store: &Store,
    database_path: Option<&Path>,
    record: &WorkspaceRecord,
    deadline: Instant,
) -> Recovered {
    match check_workspace_health_within(
        runner,
        database_path,
        &record.workspace_path,
        Some(deadline),
        crate::app::jj::network_cmd_timeout(),
    ) {
        Ok(WorkspaceHealthOutcome::Clean) => {
            let _ = store.clear_workspace_probe_failure(&record.repo, &record.workspace_id);
            // A clean `jj status` only says there are no uncommitted changes;
            // committed work no remote holds also reads as clean. Only a row
            // that was merely probe-failing is proven healthy by it.
            if matches!(record.health_status, None | Some(WorkspaceHealth::Clean)) {
                return Recovered::Yes;
            }
        }
        Ok(WorkspaceHealthOutcome::DirtyWorkingCopy) | Ok(WorkspaceHealthOutcome::StaleWorkingCopy(_)) => {
            let _ = store.clear_workspace_probe_failure(&record.repo, &record.workspace_id);
        }
        Ok(WorkspaceHealthOutcome::BrokenEmpty) => return Recovered::Uninspectable,
        Err(error) => {
            // A probe that never spawned (no budget left) says nothing about
            // the workspace, so it does not start the probe-failure clock.
            if !matches!(error, CubeError::DeadlineExceeded { .. }) {
                let now = crate::app::util::current_epoch_s().unwrap_or(0);
                let _ = store.record_workspace_probe_failure(&record.repo, &record.workspace_id, now);
            }
            eprintln!(
                "cube: stuck prune: {}: recovery health probe failed: {error}",
                record.workspace_id,
            );
            return Recovered::Uninspectable;
        }
    }

    let Some(repo) = store.get_repo(&record.repo).ok().flatten() else {
        return Recovered::Unverified;
    };
    let status = match probe_workspace_reuse(
        runner,
        database_path,
        &record.workspace_path,
        &repo.main_branch,
        Some(deadline),
    ) {
        Ok(status) => status,
        Err(error) => {
            eprintln!(
                "cube: stuck prune: {}: recovery reuse probe {}: {error}",
                record.workspace_id,
                if jj::is_time_budget_error(&error) {
                    "ran out of time"
                } else {
                    "failed"
                },
            );
            return Recovered::Unverified;
        }
    };
    if !status.is_reusable() {
        return Recovered::HoldsUnpushed;
    }
    if let Err(error) = reset_workspace_after_fetch_within(
        runner,
        database_path,
        &record.workspace_path,
        &repo.main_branch,
        None,
        Some(deadline),
    ) {
        eprintln!(
            "cube: stuck prune: {}: recovery reset failed: {error}",
            record.workspace_id,
        );
        return Recovered::ResetFailed;
    }
    let _ = store.gc_clear_workspace_unhealthy_state(&record.repo, &record.workspace_id);
    Recovered::Yes
}

fn stuck_reason(
    record: &WorkspaceRecord,
    probe_failed: &HashMap<(String, String), i64>,
    now_epoch_s: i64,
    pool: &config::PoolConfig,
) -> Option<StuckReason> {
    if record.state != WorkspaceState::Free {
        return None;
    }
    let unhealthy_age = pool.stuck_prune_unhealthy_secs();
    let probe_age = pool.stuck_prune_probe_fail_secs();
    let unhealthy_threshold = now_epoch_s.saturating_sub(unhealthy_age);
    let probe_threshold = now_epoch_s.saturating_sub(probe_age);

    let unhealthy = match (record.health_status, record.unhealthy_since_epoch_s) {
        (Some(WorkspaceHealth::Quarantined), Some(since)) if since <= unhealthy_threshold => Some(StuckReason {
            kind: "quarantined",
            age_secs: now_epoch_s.saturating_sub(since),
        }),
        (Some(WorkspaceHealth::Quarantined), None) => Some(StuckReason {
            kind: "quarantined",
            age_secs: now_epoch_s,
        }),
        (Some(WorkspaceHealth::Dirty), Some(since)) if since <= unhealthy_threshold => Some(StuckReason {
            kind: "dirty",
            age_secs: now_epoch_s.saturating_sub(since),
        }),
        (Some(WorkspaceHealth::Conflicted), Some(since)) if since <= unhealthy_threshold => Some(StuckReason {
            kind: "conflicted",
            age_secs: now_epoch_s.saturating_sub(since),
        }),
        _ => None,
    };
    if let Some(reason) = unhealthy {
        return Some(reason);
    }
    probe_failed
        .get(&(record.repo.clone(), record.workspace_id.clone()))
        .copied()
        .filter(|since| *since <= probe_threshold)
        .map(|since| StuckReason {
            kind: "probe_failing",
            age_secs: now_epoch_s.saturating_sub(since),
        })
}

struct RetentionReservation<'a> {
    store: &'a Store,
    record: &'a WorkspaceRecord,
    started: i64,
}

impl Drop for RetentionReservation<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.store.finish_workspace_cleanup(
            &self.record.repo,
            &self.record.workspace_id,
            crate::store::CleanupResult::Skipped,
            self.started,
            self.started,
        ) {
            eprintln!("cube: stuck prune: failed to release reservation: {error}");
        }
    }
}
