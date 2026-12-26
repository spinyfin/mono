//! Shared-store upkeep: bound the jj operation log of a repo's shared
//! object store using jj's own native cleanup commands.
//!
//! Every cube workspace of a repo is a secondary jj workspace on one shared
//! store (`repos/<repo>`), so every operation any of them records — a
//! `jj new` on lease, a worker's snapshot, a bookmark set, a fetch — writes
//! one view file listing every bookmark in the store. The log grows without
//! bound unless old operations are abandoned and their files collected.
//!
//! The upkeep runs jj's own two-step recipe directly in the store's primary
//! checkout (`source`), with no scratch rewrite or manual operation-head swap:
//!
//! 1. **Cheap busy check + `jj --ignore-working-copy op abandon ..<cut>`**,
//!    where `<cut>` is the newest operation that ended at or before
//!    `now - keep` (default [`DEFAULT_KEEP`] = three days, never the current
//!    head). Before starting, the pass checks [`StoreQuiet`] (per-store `jj`
//!    processes via [`WorkspaceProcessTable`], treating uninspectable
//!    processes and `jj` with unreadable arguments as busy) outside any
//!    exclusive lock. If the store stays busy within the wait, the pass skips
//!    without touching the store and schedules an hourly retry
//!    ([`CONCURRENT_RETRY_SECS`]). When quiet, the pass takes the exclusive
//!    [`JjGate`] so cube's own `jj` commands wait briefly or return retryable
//!    exit 75 (`MaintenanceBusy`) rather than racing the abandon, checks that
//!    the store holds a single operation head, installs a durable quarantine
//!    marker, and runs native `jj --ignore-working-copy op abandon ..<cut>`.
//!    After the abandon the store must still hold a single operation head;
//!    otherwise the pass stops with nothing collected and reports the extra
//!    heads. On jj newer than 0.26, the primary working copy is snapshotted
//!    beforehand (recovering a stale primary from an earlier 0.26 collection
//!    if needed) and refreshed with `jj workspace update-stale` right after
//!    the abandon, and free pooled workspaces are refreshed best-effort under
//!    the shared gate so subsequent leases reuse them cleanly.
//!
//! 2. **`jj util gc`**, run under the shared [`JjGate`] so cube leases and
//!    worker commands proceed normally during collection:
//!    - **jj 0.26 and jj 0.46 concurrency & expiry behavior (empirically
//!      verified):** neither jj 0.26 nor jj 0.46 accepts an intermediate
//!      `--expire` duration (`--expire` accepts only `"now"`; omitting it
//!      prunes only unreachable files whose mtime is older than two weeks,
//!      which reclaims nothing from a store whose view files accumulate
//!      within 14 days).
//!      If a concurrent stock `jj` command loaded the store *before*
//!      `op abandon` and publishes *after* `util gc` deletes any ancestor on
//!      its chain (`H0` under `--expire now`, or a >14-day-old `cut` even
//!      under default two-week `util gc`), subsequent jj commands fail to load
//!      the missing operation. By contrast, concurrent stock `jj` commands
//!      that start *after* `op abandon` (having loaded the rewritten head or
//!      a descendant) — including continuous writes landing *during*
//!      `jj util gc --expire now` — succeed cleanly with all commits and
//!      bookmarks preserved because jj spares operation/view files written
//!      after collection starts.
//!    - **Chosen cut/grace settings:** operations newer than the keep window
//!      (default three days) are never abandoned. `util gc --expire now` runs
//!      only after observing an instant with no `jj` process on this store
//!      *after* `op abandon` completed (so pre-abandon commands have exited),
//!      re-verifying that every current operation head descends safely from
//!      the post-abandon head (accepting benign concurrent worker heads while
//!      failing closed on any pre-abandon racing head), and disabling
//!      `maintenance.auto` in the store's Git config so fetches do not pack
//!      loose `refs/jj/keep/*` refs. If no post-abandon quiet instant is
//!      observed, the pass falls back to jj's default two-week `jj util gc`
//!      and schedules an hourly retry. In all cases, Git objects retain at
//!      least Git's two-week prune grace period (and loose refs, through a
//!      symlinked object-directory view) via `GcIndex::collect`, even when jj
//!      expires abandoned operation/view files immediately.
//!    - Fresh-index verification (`GcIndex::verify` against a private scratch
//!      index) runs before abandon (preserving the live cache on failure),
//!      before collection, and on every surviving head after collection so
//!      mixed-version 0.26/0.32+ stores cannot silently prune legacy
//!      predecessors.
//!
//! Stock `jj` commands run with no wrappers or shims. As with running
//! `jj op abandon` and `jj util gc` by hand, the process-table probe and
//! head checks avoid starting while the store is obviously busy and catch
//! races before deleting files, rather than implementing a custom publication
//! protocol against ungated stock `jj` clients.
//!
//! A third, cheap step removes `refs/heads/pr/<n>` git refs that no longer
//! have a `pr/<n>` bookmark; jj's next import drops them from the view.
//!
//! The periodic pool-GC pass starts the upkeep in a detached `cube repo gc`
//! child ([`spawn_detached_store_gc`]) through the injected
//! [`CommandRunner`], never by resolving the running executable itself:
//! under `cube_lib_test` the running executable is the test binary, and a
//! test binary re-run with `repo gc <repo>` runs every test those words
//! match as a name filter, each of which leases and spawns again. The only
//! runner that knows a cube executable is the real one, and test doubles
//! record the request.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use workspace_procs::WorkspaceProcessTable;

use crate::audit;
use crate::command_runner::{
    CommandInvocation, CommandRunner, JJ_GATE_HELD_ENV, JJ_GATE_WAIT, JjGate, RealCommandRunner,
};
use crate::metadata::RepoRecord;
use crate::store::Store;

use crate::app::errors::{CubeError, Result};
use crate::app::jj::run_jj;
use crate::app::store_gc_integrity::{GcIndex, collector_version, oldest_shared_client};
use crate::app::store_gc_quiet::StoreQuiet;

/// After a pass that found the store busy (or had to defer collection), the
/// next upkeep is due again in this long instead of a day, so one busy window
/// does not skip a day.
pub(super) const CONCURRENT_RETRY_SECS: i64 = 60 * 60;

/// Operations newer than this are never abandoned. Three days of history
/// keeps `jj op undo` useful and sits far beyond any jj command's runtime
/// while the log stays bounded.
pub(super) const DEFAULT_KEEP: Duration = Duration::from_secs(3 * 24 * 60 * 60);
/// The periodic pass runs the upkeep for a repo at most this often.
pub(super) const STORE_GC_INTERVAL_SECS: i64 = 24 * 60 * 60;
/// Listing and collecting a large log can touch hundreds of thousands of
/// files. These reader operations do not exclude leases.
const MAINTENANCE_CMD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long maintenance may wait for a quiet store (or quiet host when
/// `CUBE_STORE_GC_PER_STORE_QUIET=0`) and the exclusive gate. Polling for
/// quiet happens outside exclusivity.
pub(super) const QUIESCENCE_WAIT: Duration = Duration::from_secs(5 * 60);
/// How often the quiescence wait looks at the process table.
pub(super) const QUIESCENCE_POLL: Duration = Duration::from_millis(250);
/// Bound the native `jj op abandon` while cube readers are excluded, allowing
/// a large kept DAG (~20k operations in a 3-day window took ~40s uncontended
/// and >180s under heavy parallel load). Timeout kills and reaps the child;
/// heads are checked even on failure.
const EXCLUSIVE_COMMAND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// A full rebuild of mono's 18 GiB operation store took 148s. Allow roughly
/// twice that measured time without extending host-wide reader exclusion.
const INDEX_WARMUP_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Template the cut-point selection reads: one `<operation id> <end epoch>`
/// line per operation, newest first.
pub(super) const OP_LOG_TEMPLATE: &str = r#"id ++ " " ++ time.end().format("%s") ++ "\n""#;
/// Template for the local `pr/<n>` bookmarks the stale-ref step keeps.
pub(super) const PR_BOOKMARK_NAMES_TEMPLATE: &str = r#"name ++ "\n""#;

/// Pool-metadata key stamped when the periodic pass last ran for `repo`.
pub(crate) fn store_gc_last_at_key(repo: &str) -> String {
    format!("last_store_gc_at:{repo}")
}

/// Pool-metadata key for the outcome of the last `cube repo gc` run for
/// `repo`; see [`StoreGcOutcome`].
pub(crate) fn store_gc_outcome_key(repo: &str) -> String {
    format!("store_gc_last_outcome:{repo}")
}

/// Pool-metadata key counting `repo`'s consecutive upkeep runs that did not
/// maintain the store (skipped or failed).
pub(crate) fn store_gc_failures_key(repo: &str) -> String {
    format!("store_gc_consecutive_failures:{repo}")
}

/// How the last upkeep run for a repo ended. The detached daily child has no
/// standard streams, so this is the only place a skipped or failed pass is
/// visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StoreGcOutcome {
    /// The pass ran to completion.
    Maintained,
    /// The store never went quiet, or the gate was never free, so nothing
    /// was abandoned or collected.
    Skipped,
    /// The pass failed, including a racing operation head after an abandon.
    Failed,
    /// A second operation head from a concurrent jj command was present
    /// before anything was abandoned; nothing was abandoned or collected and
    /// the next pass retries within the hour.
    Concurrent,
}

impl StoreGcOutcome {
    fn code(self) -> i64 {
        match self {
            Self::Maintained => 0,
            Self::Skipped => 1,
            Self::Failed => 2,
            Self::Concurrent => 3,
        }
    }

    fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(Self::Maintained),
            1 => Some(Self::Skipped),
            2 => Some(Self::Failed),
            3 => Some(Self::Concurrent),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Maintained => "maintained",
            Self::Skipped => "skipped: jj never went quiet",
            Self::Failed => "failed",
            Self::Concurrent => "skipped: a concurrent jj operation was in flight",
        }
    }
}

/// Record how an upkeep run ended and bump or reset the consecutive-failure
/// count.
pub(super) fn record_store_gc_outcome(store: &Store, repo: &str, outcome: StoreGcOutcome) -> Result<()> {
    store.set_pool_metadata_i(&store_gc_outcome_key(repo), outcome.code())?;
    // A pass that found the store busy is not maintained either: a store that
    // is busy every time (retried within the hour, see `CONCURRENT_RETRY_SECS`)
    // must be reported, not quietly left to grow.
    let failures = if outcome == StoreGcOutcome::Maintained {
        0
    } else {
        store
            .get_pool_metadata_i(&store_gc_failures_key(repo))?
            .unwrap_or(0)
            .saturating_add(1)
    };
    store.set_pool_metadata_i(&store_gc_failures_key(repo), failures)
}

/// A repo with operation-maintenance or index-cleanup trouble.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct StoreGcAttention {
    pub repo: String,
    pub last_outcome: StoreGcOutcome,
    pub consecutive_failures: i64,
    pub index_unreadable: i64,
    pub index_deferred: bool,
}

impl StoreGcAttention {
    pub(super) fn summary(&self) -> String {
        let index = if self.index_unreadable > 0 || self.index_deferred {
            format!(
                " Index cleanup: {} unreadable, deferred={}; check repo.store_gc audit details; next daily run retries the index.",
                self.index_unreadable, self.index_deferred
            )
        } else {
            String::new()
        };
        if self.consecutive_failures == 0 {
            return format!("Store upkeep: {} maintained its operation store.{index}", self.repo);
        }
        format!(
            "Store upkeep: {} has not been maintained for {} consecutive run(s) (last: {}); the op log is growing. \
             Run `cube repo gc {}` and check the audit log (`repo.store_gc`).{index}",
            self.repo,
            self.consecutive_failures,
            self.last_outcome.label(),
            self.repo
        )
    }
}

/// Repos whose last upkeep run needs attention, with index trouble separate
/// from the operation-maintenance outcome and consecutive-failure count.
pub(super) fn store_gc_attention(store: &Store, repos: &[String]) -> Vec<StoreGcAttention> {
    repos
        .iter()
        .filter_map(|repo| {
            let consecutive_failures = store
                .get_pool_metadata_i(&store_gc_failures_key(repo))
                .ok()
                .flatten()
                .unwrap_or(0);
            let index_unreadable = store
                .get_pool_metadata_i(&format!("store_gc_index_unreadable:{repo}"))
                .ok()
                .flatten()
                .unwrap_or(0);
            let index_deferred = store
                .get_pool_metadata_i(&format!("store_gc_index_deferred:{repo}"))
                .ok()
                .flatten()
                == Some(1);
            if consecutive_failures == 0 && index_unreadable == 0 && !index_deferred {
                return None;
            }
            let last_outcome = store
                .get_pool_metadata_i(&store_gc_outcome_key(repo))
                .ok()
                .flatten()
                .and_then(StoreGcOutcome::from_code)?;
            Some(StoreGcAttention {
                repo: repo.clone(),
                last_outcome,
                consecutive_failures,
                index_unreadable,
                index_deferred,
            })
        })
        .collect()
}

/// The lock one upkeep run holds for its whole run, so a second one cannot
/// start alongside it. Separate from the per-repo lease lock for the same
/// reason as the cleanup lock: a collection takes minutes, and leases must
/// never wait on it (jj itself tolerates the workspaces' concurrent
/// commands).
pub(super) fn store_gc_lock_path(repo: &str, database_path: Option<&Path>) -> Result<PathBuf> {
    let data_dir = match database_path.and_then(Path::parent) {
        Some(parent) => parent.to_path_buf(),
        None => crate::paths::data_dir()?,
    };
    Ok(data_dir.join("locks").join(format!("{repo}.store-gc.lock")))
}

/// Operation and view counts and bytes under `.jj/repo/op_store`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(super) struct OpStoreSize {
    pub operations: u64,
    pub views: u64,
    pub bytes: u64,
}

fn count_dir(dir: &Path) -> (u64, u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut files = 0;
    let mut bytes = 0;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            files += 1;
            bytes += meta.len();
        }
    }
    (files, bytes)
}

/// Measure the op store of the jj repo whose primary checkout is `source`.
pub(super) fn measure_op_store(source: &Path) -> OpStoreSize {
    let op_store = source.join(".jj/repo/op_store");
    let (operations, op_bytes) = count_dir(&op_store.join("operations"));
    let (views, view_bytes) = count_dir(&op_store.join("views"));
    OpStoreSize {
        operations,
        views,
        bytes: op_bytes + view_bytes,
    }
}

/// Pick the operation to abandon through: the newest one that ended at or
/// before `now - keep`, never the current head. `op_log` is
/// [`OP_LOG_TEMPLATE`] output, newest first. `None` when every operation is
/// within the keep window or the log has a single entry.
pub(super) fn select_abandon_cut(op_log: &str, now_epoch_s: i64, keep: Duration) -> Option<String> {
    let cutoff = now_epoch_s.saturating_sub(i64::try_from(keep.as_secs()).unwrap_or(i64::MAX));
    op_log
        .lines()
        .enumerate()
        .skip(1)
        .filter_map(|(_, line)| {
            let (id, ended) = line.trim().split_once(' ')?;
            let ended: i64 = ended.trim().parse().ok()?;
            (ended <= cutoff && !id.is_empty()).then(|| id.to_owned())
        })
        .next()
}

/// `refs/heads/pr/<n>` git refs with no `pr/<n>` bookmark left in jj.
/// `git_refs` is `git for-each-ref --format=%(refname) refs/heads/pr/`
/// output; `bookmarks` is [`PR_BOOKMARK_NAMES_TEMPLATE`] output.
pub(super) fn stale_pr_refs(git_refs: &str, bookmarks: &str) -> Vec<String> {
    let kept: std::collections::HashSet<&str> = bookmarks.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
    git_refs
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .filter(|r| r.strip_prefix("refs/heads/").is_some_and(|name| !kept.contains(name)))
        .map(str::to_owned)
        .collect()
}

/// The `jj` processes in `ps -axo comm=` output: one entry per line whose
/// executable's file name is `jj`. macOS prints the full path, Linux the
/// bare name; both match on the file name.
pub(super) fn jj_processes(ps_output: &str) -> Vec<String> {
    ps_output
        .lines()
        .map(str::trim)
        .filter(|line| Path::new(line).file_name().is_some_and(|name| name == "jj"))
        .map(str::to_owned)
        .collect()
}

/// Number of operation heads in the store at `source`. One means every
/// workspace's operations descend from a single head.
pub(crate) fn count_op_heads(source: &Path) -> Result<usize> {
    Ok(op_heads(source)?.len())
}

/// The operation head ids in the store at `source`, one directory entry each.
fn op_heads(source: &Path) -> Result<Vec<String>> {
    let mut heads: Vec<String> = std::fs::read_dir(source.join(".jj/repo/op_heads/heads"))
        .map_err(CubeError::Io)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<_>>()
        .map_err(CubeError::Io)?;
    // jj holds a transient `lock` file here while publishing operation heads.
    // It is coordination metadata, never an operation to traverse or collect.
    heads.retain(|head| head != "lock");
    // Directory order is arbitrary; sorted heads give a stable verification order.
    heads.sort();
    Ok(heads)
}

/// Stop the pass unless the store holds exactly one operation head. Used
/// once this pass has abandoned operations: a second head then means a jj
/// command raced the abandon, and the next jj command merges the heads
/// against an empty base, so nothing may be collected.
fn require_single_op_head(record: &RepoRecord, source: &Path, when: &str) -> Result<String> {
    let mut heads = op_heads(source)?;
    if heads.len() == 1 {
        return Ok(heads.remove(0));
    }
    Err(CubeError::InvalidArgument(format!(
        "repo `{}`: the store holds {} operation heads {when} (expected 1); operations were abandoned in this \
         pass but no files were collected, and a command raced the abandon. Repair the operation heads in {} \
         before allowing commands to merge abandoned ancestry",
        record.repo,
        heads.len(),
        source.display()
    )))
}

/// The single operation head before this pass has rewritten anything, or
/// `None` when a second head persists. Another head here is an ordinary
/// concurrent operation that jj merges on its next load, not damage: the
/// heads are re-read a few times in case that merge is imminent, and if they
/// persist the pass stops with nothing abandoned or collected, which is a
/// retryable skip rather than a failure.
fn single_op_head_before_rewrite(source: &Path) -> Result<Option<String>> {
    for attempt in 0..CONCURRENT_HEAD_READS {
        if attempt > 0 {
            std::thread::sleep(CONCURRENT_HEAD_WAIT);
        }
        let mut heads = op_heads(source)?;
        if heads.len() == 1 {
            return Ok(Some(heads.remove(0)));
        }
    }
    Ok(None)
}

/// How many times the heads are read, and the wait between reads, before a
/// second head is treated as a concurrent operation that stops the pass.
const CONCURRENT_HEAD_READS: usize = 3;
const CONCURRENT_HEAD_WAIT: Duration = Duration::from_millis(250);

fn is_op_id(head: &str) -> bool {
    head.len() == 128 && head.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Operation heads at a collection checkpoint.
///
/// When `anchor` is `Some` (an abandon ran in this pass and exclusivity has
/// been released), concurrent workers on a busy store can briefly leave
/// multiple operation heads before the next jj command reconciles them. Those
/// heads are accepted when every one is a real operation id that descends
/// safely from `anchor`; any head descending from abandoned history fails
/// closed with the racing-head error so nothing is collected. When `anchor` is
/// `None` (no abandon ran in this pass), a persistent second head is a
/// retryable concurrent skip (`Ok(None)`).
fn heads_at_checkpoint(
    runner: &dyn CommandRunner,
    record: &RepoRecord,
    source: &Path,
    when: &str,
    anchor: Option<&str>,
) -> Result<Option<Vec<String>>> {
    let Some(anchor) = anchor else {
        return Ok(single_op_head_before_rewrite(source)?.map(|head| vec![head]));
    };
    let heads = op_heads(source)?;
    if heads.is_empty() {
        return Err(require_single_op_head(record, source, when).unwrap_err());
    }
    if heads.len() == 1 {
        if heads[0] != anchor {
            super::store_gc_integrity::require_safe_progress(runner, source, anchor, &heads[0])?;
        }
        return Ok(Some(heads));
    }
    if !heads.iter().all(|head| is_op_id(head)) {
        return Err(require_single_op_head(record, source, when).unwrap_err());
    }
    for head in &heads {
        if head != anchor && super::store_gc_integrity::require_safe_progress(runner, source, anchor, head).is_err() {
            return Err(require_single_op_head(record, source, when).unwrap_err());
        }
    }
    Ok(Some(heads))
}

fn gate_data_dir(database_path: Option<&Path>) -> Result<PathBuf> {
    Ok(match database_path.and_then(Path::parent) {
        Some(parent) => parent.to_path_buf(),
        None => crate::paths::data_dir()?,
    })
}

/// The shared [`JjGate`] a pass reads the store under, waiting up to `wait`
/// for another repo's pass to finish its abandon.
fn reader_gate(database_path: Option<&Path>, wait: Duration) -> Result<JjGate> {
    JjGate::shared(&JjGate::path(&gate_data_dir(database_path)?), wait)
}

/// The exclusive [`JjGate`] for the store gate file under the data dir the
/// run resolves. `None` when cube-started jj commands never drained within
/// `wait`, which skips the abandon like a busy store.
fn jj_maintenance_gate(database_path: Option<&Path>, wait: Duration) -> Result<Option<JjGate>> {
    match JjGate::exclusive(&JjGate::path(&gate_data_dir(database_path)?), wait) {
        Ok(gate) => Ok(Some(gate)),
        Err(CubeError::InvalidArgument(message)) => {
            eprintln!("cube: store gc: {message}");
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// Settle a leftover host-wide marker while holding the exclusive gate. A
/// marker naming this store is lifted only after no jj process remains and
/// its heads are a single one, including recovery after a killed pass. More
/// heads, or a marker naming another store, stop the pass: that store's own
/// pass owns the repair, and clearing or replacing its marker would let
/// readers merge abandoned ancestry.
fn reconcile_quarantine(runner: &dyn CommandRunner, gate: &JjGate, record: &RepoRecord, source: &Path) -> Result<()> {
    let Some(owner) = gate.quarantine_owner()? else {
        return Ok(());
    };
    if owner.trim().is_empty() || !Path::new(&owner).is_absolute() {
        return gate.recover_quarantine(runner);
    }
    if owner != source.display().to_string() {
        return Err(CubeError::InvalidArgument(format!(
            "repo `{}`: another store ({owner}) has an unverified jj operation-head rewrite; repair it and run `cube repo gc` for that repo before maintaining this one",
            record.repo
        )));
    }
    gate.recover_quarantine(runner)
}

/// A maintenance `jj` command. It is marked as made by the pass that holds
/// the gate, so it does not wait on its own exclusive hold.
fn gated_jj_invocation(source: &Path, args: &[&str]) -> CommandInvocation {
    let mut invocation = RealCommandRunner::invocation(source, "jj", args);
    invocation.env.push((JJ_GATE_HELD_ENV.to_owned(), "1".to_owned()));
    invocation
}

/// Refresh a primary checkout left stale (for example after an earlier jj 0.26
/// collection before upgrading to jj 0.46).
///
/// Callers must not hold the maintenance gate shared: this takes exclusivity
/// so `workspace update-stale` cannot race a maintenance abandon.
pub(crate) fn recover_stale_primary(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    source: &Path,
) -> Result<()> {
    let gate = jj_maintenance_gate(database_path, MAINTENANCE_CMD_TIMEOUT)?.ok_or(CubeError::MaintenanceBusy)?;
    gate.recover_quarantine(runner)?;
    runner.run_with_timeout(
        &gated_jj_invocation(source, &["workspace", "update-stale"]),
        MAINTENANCE_CMD_TIMEOUT,
    )?;
    Ok(())
}

/// Flush any unsnapshotted edits in the primary working copy before an abandon
/// on jj newer than 0.26, repairing a primary left stale by an earlier 0.26
/// collection first. Without snapshotting beforehand, the post-abandon
/// `workspace update-stale` would snapshot dirty edits at the pre-abandon
/// operation and merge abandoned history back in.
fn snapshot_primary_with_recovery(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    source: &Path,
    gate_wait: Duration,
) -> Result<()> {
    let reader = reader_gate(database_path, gate_wait)?;
    let snapshot = runner.run_with_timeout(&gated_jj_invocation(source, &["status"]), MAINTENANCE_CMD_TIMEOUT);
    if let Err(error) = snapshot {
        if crate::app::jj::jj_update_stale_recovery_kind(&error).is_none() {
            return Err(error);
        }
        drop(reader);
        recover_stale_primary(runner, database_path, source)?;
    }
    Ok(())
}

/// Require a single operation head that is `rewritten` or safely descends from
/// it, while the caller holds the maintenance gate exclusively.
fn require_head_on(source: &Path, runner: &dyn CommandRunner, rewritten: &str, when: &str) -> Result<()> {
    let heads = op_heads(source)?;
    let [head] = heads.as_slice() else {
        return Err(CubeError::InvalidArgument(format!(
            "the store at {} holds {} operation heads {when} (expected only {rewritten}); not trusting the \
             working-copy refresh",
            source.display(),
            heads.len()
        )));
    };
    if head != rewritten {
        crate::app::store_gc_integrity::require_safe_progress_gate_held(runner, source, rewritten, head)?;
    }
    Ok(())
}

/// Refresh the primary working copy onto the post-abandon head and verify that
/// no abandoned ancestry was merged into it. Runs under the exclusive gate.
fn refresh_primary_after_abandon(
    runner: &dyn CommandRunner,
    source: &Path,
    rewritten: &str,
    timeout: Duration,
) -> Result<()> {
    require_head_on(source, runner, rewritten, "before the working-copy refresh")?;
    runner.run_with_timeout(&gated_jj_invocation(source, &["workspace", "update-stale"]), timeout)?;
    require_head_on(source, runner, rewritten, "after the working-copy refresh")
}

/// Refresh the working copy of every free, healthy workspace of `repo` after
/// an abandon on jj newer than 0.26, returning `(refreshed, failed)`.
///
/// `jj op abandon` gives every kept operation a new id, so each working copy's
/// recorded operation is no longer an ancestor of the head. jj newer than 0.26
/// refuses commands in such a workspace until `workspace update-stale` runs,
/// after walking both histories (which can exceed a lease probe's budget on a
/// large log). Refreshing free workspaces off the lease path under the shared
/// gate keeps the pool reusable; leased and dirty workspaces are skipped.
fn refresh_free_workspaces(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    repo: &str,
    timeout: Duration,
) -> Result<(usize, usize)> {
    use crate::store::{EffectiveState, WorkspaceListFilter};
    let store = match database_path {
        Some(path) => Store::open_at(path)?,
        None => Store::open_default()?,
    };
    let free = |workspace_id: Option<&str>| {
        store.list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some(repo),
            workspace_id,
            effective_state: Some(EffectiveState::Free),
            exclude_cleanup_marked: true,
            ..Default::default()
        })
    };
    let (mut refreshed, mut failed) = (0, 0);
    for workspace in free(None)? {
        // A lease may have claimed it since the listing.
        if free(Some(&workspace.workspace_id))?.is_empty() || !workspace.workspace_path.join(".jj").is_dir() {
            continue;
        }
        let refresh = gated_jj_invocation(&workspace.workspace_path, &["workspace", "update-stale"]);
        match runner.run_with_timeout(&refresh, timeout) {
            Ok(_) => refreshed += 1,
            Err(error) => {
                failed += 1;
                eprintln!(
                    "cube: store gc: {repo}: could not refresh the working copy of {} after the abandon: {error}",
                    workspace.workspace_id
                );
            }
        }
    }
    Ok((refreshed, failed))
}

/// Wait up to `timeout` for an instant with no `jj` process on the host,
/// polling the process table every `poll`. `Ok(true)` when one was seen.
///
/// A probe that does not answer in time says nothing about the host, so it
/// counts as a busy one and is asked again: a loaded host is exactly when
/// `ps` is slow, and failing the pass there would skip the upkeep on the
/// hosts that need it most.
pub(crate) fn wait_for_jj_quiescence(
    runner: &dyn CommandRunner,
    cwd: &Path,
    timeout: Duration,
    poll: Duration,
) -> Result<bool> {
    let started = Instant::now();
    let mut announced = false;
    loop {
        let ps = match runner.run_with_timeout(
            &RealCommandRunner::invocation(cwd, "ps", &["-axo", "comm="]),
            Duration::from_secs(1),
        ) {
            Ok(ps) => Some(ps),
            Err(CubeError::CommandTimedOut { .. } | CubeError::DeadlineExceeded { .. }) => None,
            Err(error) => return Err(error),
        };
        let busy = ps.as_deref().map(jj_processes);
        if busy.as_ref().is_some_and(Vec::is_empty) {
            return Ok(true);
        }
        if !announced {
            match &busy {
                Some(busy) => eprintln!(
                    "cube: store gc: waiting for {} jj process(es) to finish before maintaining the op log",
                    busy.len()
                ),
                None => {
                    eprintln!("cube: store gc: the process table did not answer in time, treating the host as busy")
                }
            }
            announced = true;
        }
        if started.elapsed() + poll >= timeout {
            return Ok(false);
        }
        std::thread::sleep(poll);
    }
}

/// How the pass collected the files its abandon left unreferenced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Collection {
    /// A dry run collects nothing.
    None,
    /// The store never went quiet before the abandon, so neither the
    /// abandon nor the collection ran.
    Skipped,
    /// A second operation head from a concurrent jj command was present
    /// before anything was rewritten, so nothing was abandoned or collected;
    /// the next pass retries within the hour.
    Concurrent,
    /// `jj util gc --expire now`, after an instant with no jj process.
    Immediate,
    /// `jj util gc` with jj's two-week threshold: the store never went
    /// quiet within the wait, so files that a command in flight may still
    /// name are left for a later pass (retried within the hour).
    Deferred,
}

#[derive(Debug, Clone, Serialize, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct StoreGcReport {
    pub repo: String,
    pub source: PathBuf,
    pub dry_run: bool,
    pub keep_secs: u64,
    pub collection: Collection,
    pub before: OpStoreSize,
    pub after: OpStoreSize,
    /// The operation `jj op abandon ..<id>` was (or would be) run with.
    pub abandoned_through: Option<String>,
    pub stale_pr_refs_removed: Vec<String>,
    pub duration_ms: u128,
    /// Wall time excluding cube readers during `op abandon`.
    pub exclusive_ms: u128,
    /// Wall time in jj's collector, which does not exclude readers.
    pub collection_ms: u128,
    #[builder(default)]
    pub index: cube_index_gc::Report,
}

impl StoreGcReport {
    pub(super) fn summary(&self) -> String {
        let verb = if self.dry_run { "would abandon" } else { "abandoned" };
        let cut = match &self.abandoned_through {
            None if matches!(self.collection, Collection::Skipped | Collection::Concurrent) => {
                "no operations abandoned".to_owned()
            }
            Some(id) => format!("{verb} operations through {}", &id[..12.min(id.len())]),
            None => "nothing older than the keep window to abandon".to_owned(),
        };
        let collected = match self.collection {
            Collection::None => "",
            Collection::Skipped => "; skipped (jj never went quiet, nothing was abandoned or collected)",
            Collection::Concurrent => {
                "; skipped (a concurrent jj operation was in flight, nothing was abandoned or collected)"
            }
            Collection::Immediate => "; collected immediately",
            Collection::Deferred => "; collection deferred to jj's two-week threshold (jj never went quiet)",
        };
        format!(
            "{}: {cut}{collected}; op store {} operations / {} views / {} -> {} operations / {} views / {}; {} stale pr/* git ref(s) {}; {} ms; index: {} entries / {} segments removed, {} freed, {} restored, {} unreadable, deferred={}; {}",
            self.repo,
            self.before.operations,
            self.before.views,
            crate::app::disk::human_bytes(self.before.bytes),
            self.after.operations,
            self.after.views,
            crate::app::disk::human_bytes(self.after.bytes),
            self.stale_pr_refs_removed.len(),
            if self.dry_run { "found" } else { "removed" },
            self.duration_ms,
            self.index.entries_removed,
            self.index.segments_removed,
            crate::app::disk::human_bytes(self.index.bytes_freed),
            self.index.restored,
            self.index.unreadable,
            self.index.deferred,
            self.index.errors.join("; "),
        )
    }
}

/// Run the upkeep for one repo's shared store. See the module doc for the
/// steps. `quiescence` bounds each wait for a quiet instant and for the gate;
/// `processes`, when present, scopes the busy probe to `jj` processes on this
/// store rather than the whole host.
pub(super) fn gc_repo_store(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    record: &RepoRecord,
    keep: Duration,
    quiescence: Duration,
    dry_run: bool,
    processes: Option<&dyn WorkspaceProcessTable>,
) -> Result<StoreGcReport> {
    let started = Instant::now();
    let mut collector_jj = None;
    let probe = match (dry_run, record.source.as_deref()) {
        (false, Some(source)) if source.join(".jj/repo").is_dir() => oldest_shared_client(database_path, &record.repo)
            .and_then(|oldest| collector_version(runner, source, &record.repo, oldest))
            .map(|version| collector_jj = Some(version)),
        _ => Ok(()),
    };
    probe
        .and_then(|()| {
            gc_repo_store_with_deadline(
                runner,
                database_path,
                record,
                keep,
                quiescence,
                Collector {
                    exclusive_timeout: EXCLUSIVE_COMMAND_TIMEOUT,
                    jj_version: collector_jj.as_deref(),
                    processes,
                },
                dry_run,
            )
        })
        .inspect_err(|error| {
            audit!(
                database_path,
                "repo.store_gc",
                repo = record.repo,
                source = record.source,
                dry_run = dry_run,
                // Another repo's pass held the gate for longer than this one
                // waits: the store was busy, which the caller retries.
                outcome = if matches!(error, CubeError::MaintenanceBusy) {
                    "busy"
                } else {
                    "failed"
                },
                collector_jj_version = collector_jj,
                duration_ms = started.elapsed().as_millis() as u64,
                error = error.to_string()
            );
        })
}

/// How a pass drives `jj`: the bound on commands run under the exclusive gate
/// (production always uses [`EXCLUSIVE_COMMAND_TIMEOUT`]), the version of the
/// `jj` that collects (recorded in audit rows), and the optional per-store
/// process table.
pub(super) struct Collector<'a> {
    pub(super) exclusive_timeout: Duration,
    pub(super) jj_version: Option<&'a str>,
    pub(super) processes: Option<&'a dyn WorkspaceProcessTable>,
}

/// [`gc_repo_store`] with the bound on commands run under the exclusive gate
/// given explicitly; production always uses [`EXCLUSIVE_COMMAND_TIMEOUT`].
pub(super) fn gc_repo_store_with_deadline(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    record: &RepoRecord,
    keep: Duration,
    quiescence: Duration,
    collector: Collector<'_>,
    dry_run: bool,
) -> Result<StoreGcReport> {
    let Collector {
        exclusive_timeout,
        jj_version: collector_jj,
        processes,
    } = collector;
    let started = Instant::now();
    let source = record.source.clone().ok_or_else(|| {
        CubeError::InvalidArgument(format!(
            "repo `{}` has no shared source checkout to maintain",
            record.repo
        ))
    })?;
    if !source.join(".jj/repo").is_dir() {
        return Err(CubeError::InvalidArgument(format!(
            "repo `{}`: {} is not a jj repository",
            record.repo,
            source.display()
        )));
    }
    let recovery_report = if !dry_run {
        super::store_gc_index::recovery_report(&source)
    } else {
        cube_index_gc::Report::default()
    };
    let before = measure_op_store(&source);

    // A marker left by a killed pass would reject the listing below, and
    // readers would attempt recovery too. Settle it first under exclusivity.
    if !dry_run
        && JjGate::quarantine_path(&JjGate::path(&gate_data_dir(database_path)?))
            .try_exists()
            .map_err(CubeError::Io)?
    {
        let gate = jj_maintenance_gate(database_path, quiescence)?.ok_or_else(|| {
            CubeError::InvalidArgument(format!(
                "repo `{}`: could not take the jj maintenance gate to settle a leftover marker",
                record.repo
            ))
        })?;
        reconcile_quarantine(runner, &gate, record, &source)?;
    }

    // With per-store probing enabled, outwait another repo's pass at the gate
    // rather than failing after the two-second reader wait.
    let gate_wait = match processes {
        Some(_) => quiescence.max(JJ_GATE_WAIT),
        None => JJ_GATE_WAIT,
    };
    let store_quiet = match processes {
        Some(processes) => Some(StoreQuiet::new(processes, &source)?),
        None => None,
    };
    // One instant with no jj at work: on this store when `processes` is given,
    // on the whole host otherwise.
    let quiet_within = |timeout: Duration| -> Result<bool> {
        match &store_quiet {
            Some(quiet) => Ok(quiet.wait(timeout, QUIESCENCE_POLL)),
            None => wait_for_jj_quiescence(runner, &source, timeout, QUIESCENCE_POLL),
        }
    };
    let quiet_now = || -> Result<bool> {
        match &store_quiet {
            Some(quiet) => Ok(quiet.is_quiet()),
            None => wait_for_jj_quiescence(runner, &source, Duration::ZERO, QUIESCENCE_POLL),
        }
    };

    // Listing a neglected log is itself slow (35s for 137k operations on
    // the dev Mac), so it gets the maintenance bound, not the network one.
    let op_log = runner.run_with_gate_wait(
        &RealCommandRunner::invocation(
            &source,
            "jj",
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "-T",
                OP_LOG_TEMPLATE,
            ],
        ),
        MAINTENANCE_CMD_TIMEOUT,
        gate_wait,
    )?;
    let now = crate::app::util::current_epoch_s()?;
    let mut abandoned_through = select_abandon_cut(&op_log, now, keep);
    let mut collection = Collection::None;
    let mut exclusive_started = None;
    let mut exclusive_ms = 0;
    let mut collection_ms = 0;
    let needs_wc_refresh = collector_jj
        .and_then(|v| v.strip_prefix("jj "))
        .and_then(super::store_gc_integrity::parse_major_minor)
        .is_some_and(|version| version > super::store_gc_integrity::OLDEST_SHARED_CLIENT_JJ);
    if !dry_run {
        // Validate before abandoning operations: a damaged store can still
        // load from its live cached index, which must remain usable on error.
        let index = {
            let _reader = reader_gate(database_path, gate_wait)?;
            let index = GcIndex::new(&source)?;
            // Only the shared gate is held and the store need not be quiet, so
            // a second head is an ordinary concurrent operation that jj merges
            // on its next load, not damage. Verify every head.
            let heads = op_heads(&source)?;
            if heads.is_empty() {
                return Err(CubeError::InvalidArgument(format!(
                    "repo `{}`: the store at {} has no operation heads before the abandon; nothing was abandoned or collected",
                    record.repo,
                    source.display()
                )));
            }
            for head in &heads {
                index.verify(runner, MAINTENANCE_CMD_TIMEOUT, "before abandon", head)?;
            }
            index
        };
        let mut rewritten_head = None;
        let mut gate = None;
        if let Some(cut) = abandoned_through.clone() {
            if needs_wc_refresh {
                // Flush edits in the primary working copy and repair a stale
                // primary left by an earlier 0.26 collection before running
                // `op abandon`.
                snapshot_primary_with_recovery(runner, database_path, &source, gate_wait)?;
            }
            // Cheap "don't start while obviously busy" check outside the gate,
            // then re-check under exclusivity. Retrying within `quiescence`
            // absorbs transient lease churn; if the store stays busy, skip and
            // retry on a later Cube invocation (hourly).
            let budget = Instant::now();
            let mut quiet = true;
            while gate.is_none() && quiet && budget.elapsed() < quiescence.max(Duration::from_millis(1)) {
                let remaining = quiescence.saturating_sub(budget.elapsed());
                quiet = quiet_within(remaining)?;
                if !quiet {
                    break;
                }
                let remaining = quiescence.saturating_sub(budget.elapsed());
                let Some(candidate) = jj_maintenance_gate(database_path, remaining)? else {
                    continue;
                };
                reconcile_quarantine(runner, &candidate, record, &source)?;
                if quiet_now()? {
                    exclusive_started = Some(Instant::now());
                    gate = Some(candidate);
                }
            }
            if gate.is_some() && op_heads(&source)?.len() != 1 {
                // A concurrent head that predates the abandon: the abandon
                // would rewrite every head and the after-abandon check would
                // mistake it for a race. Rewrite nothing instead.
                drop(gate.take());
                exclusive_started = None;
                abandoned_through = None;
                collection = Collection::Concurrent;
            } else if let Some(active_gate) = gate.as_ref() {
                active_gate.quarantine(&source)?;
                let range = format!("..{cut}");
                let abandon = runner.run_with_timeout(
                    &gated_jj_invocation(&source, &["--ignore-working-copy", "op", "abandon", &range]),
                    exclusive_timeout,
                );
                let head = require_single_op_head(record, &source, "after the abandon")?;
                if abandon.is_ok() && needs_wc_refresh {
                    refresh_primary_after_abandon(runner, &source, &head, exclusive_timeout)?;
                }
                rewritten_head = Some(head);
                active_gate.clear_quarantine(&source)?;
                abandon?;
            } else {
                gate = None;
                abandoned_through = None;
                collection = Collection::Skipped;
            }
        }
        'collect: {
            if matches!(collection, Collection::Skipped | Collection::Concurrent) {
                break 'collect;
            }
            // The observation that makes `--expire now` safe has to come
            // after the abandon: it is commands that loaded the store before
            // the abandon that must have finished.
            let mut gc_args = vec!["util", "gc"];
            exclusive_ms = exclusive_started.map_or(0, |start| start.elapsed().as_millis());
            drop(gate);
            let _reader = reader_gate(database_path, gate_wait)?;
            if let Some(ref head) = rewritten_head {
                // Rewritten operation IDs invalidate jj's commit-index lookup.
                // Populate it without excluding readers across every repo for
                // a large rebuild. Pin the checked head: a read at the current
                // operation could silently merge a concurrent second head.
                // Fresh-index verification below remains mandatory even when
                // this best-effort optimization fails.
                let warmup_started = Instant::now();
                let warmup_timeout = INDEX_WARMUP_TIMEOUT;
                let warmup = runner.run_with_timeout(
                    &gated_jj_invocation(
                        &source,
                        &[
                            "--ignore-working-copy",
                            "--at-operation",
                            head,
                            "log",
                            "-r",
                            "root()",
                            "--no-graph",
                            "-T",
                            "commit_id",
                        ],
                    ),
                    warmup_timeout,
                );
                audit!(
                    database_path,
                    "repo.store_gc.index_warmup",
                    repo = record.repo,
                    collector_jj_version = collector_jj,
                    outcome = if warmup.is_ok() { "succeeded" } else { "failed" },
                    duration_ms = warmup_started.elapsed().as_millis() as u64,
                    timeout_ms = warmup_timeout.as_millis() as u64,
                    error = warmup.as_ref().err().map(ToString::to_string),
                );
                if let Err(error) = warmup {
                    eprintln!(
                        "cube: store gc: {}: commit-index warm-up failed after a verified abandon: {error}",
                        record.repo
                    );
                }
                if needs_wc_refresh {
                    // The abandon gave every kept operation a new id. Refresh
                    // free pooled workspaces now, so leases reuse them cleanly.
                    let refresh_started = Instant::now();
                    let refresh = refresh_free_workspaces(runner, database_path, &record.repo, exclusive_timeout);
                    audit!(
                        database_path,
                        "repo.store_gc.workspace_refresh",
                        repo = record.repo,
                        outcome = if refresh.is_ok() { "succeeded" } else { "failed" },
                        refreshed = refresh.as_ref().ok().map(|counts| counts.0),
                        not_refreshed = refresh.as_ref().ok().map(|counts| counts.1),
                        duration_ms = refresh_started.elapsed().as_millis() as u64,
                        error = refresh.as_ref().err().map(ToString::to_string),
                    );
                    if let Err(error) = refresh {
                        eprintln!(
                            "cube: store gc: {}: free workspaces were not refreshed after the abandon: {error}",
                            record.repo
                        );
                    }
                }
            }
            // The fresh-index rebuild can take minutes, so it runs first and
            // pinned to the checked head(s): a head published meanwhile cannot
            // be merged into it. The quiet observation and the head check
            // come after it, immediately before `util gc`, so neither goes
            // stale.
            let collection_started = Instant::now();
            let Some(rebuild_heads) = heads_at_checkpoint(
                runner,
                record,
                &source,
                "before the collection rebuild",
                rewritten_head.as_deref(),
            )?
            else {
                collection = Collection::Concurrent;
                break 'collect;
            };
            for head in &rebuild_heads {
                index.verify(runner, MAINTENANCE_CMD_TIMEOUT, "before collection", head)?;
            }
            // Before the quiet observation, so maintenance that a fetch has
            // already started gets that wait to finish in.
            let refs_stay_loose = super::store_gc_integrity::disable_git_auto_maintenance(runner, &source);
            if let Err(error) = &refs_stay_loose {
                eprintln!(
                    "cube: store gc: {}: could not turn off git's automatic maintenance, so collection keeps \
                     the default expiry: {error}",
                    record.repo
                );
            }
            let quiet = quiet_within(quiescence)?;
            // A command that started during the abandon or the rebuild loaded
            // an older head and may have committed on it since; that head only
            // shows up now, on both the immediate and deferred paths. When
            // multiple benign worker heads exist after the abandon, every head
            // is checked against the post-abandon anchor so concurrent workers
            // do not prevent reclamation while racing pre-abandon heads still
            // fail closed.
            let pre_gc_anchor = match (rewritten_head.as_deref(), rebuild_heads.as_slice()) {
                (Some(rewritten), _) => Some(rewritten),
                (None, [head]) => Some(head.as_str()),
                (None, _) => None,
            };
            let Some(current_heads) = heads_at_checkpoint(
                runner,
                record,
                &source,
                "before the collection",
                rewritten_head.as_deref(),
            )?
            else {
                collection = Collection::Concurrent;
                break 'collect;
            };
            if rewritten_head.is_none()
                && let (Some(anchor), [current]) = (pre_gc_anchor, current_heads.as_slice())
                && current != anchor
            {
                super::store_gc_integrity::require_safe_progress(runner, &source, anchor, current)?;
            }
            if quiet && refs_stay_loose.is_ok() {
                gc_args.extend(["--expire", "now"]);
                collection = Collection::Immediate;
            } else {
                collection = Collection::Deferred;
            }
            // Collection is a reader: leases proceed, and Git objects retain
            // at least Git's two-week grace period via `GcIndex::collect`.
            index.collect(runner, &gc_args, MAINTENANCE_CMD_TIMEOUT)?;
            // Collection has already run, so every head that exists now is
            // checked rather than refused: a concurrent worker operation is
            // benign when it descends from the head collected against, and
            // each head must still rebuild a fresh index.
            let collected_heads = op_heads(&source)?;
            if collected_heads.is_empty() {
                return Err(CubeError::InvalidArgument(format!(
                    "repo `{}`: collection completed but the store at {} has no operation heads afterwards; \
                     fresh-index verification was not performed",
                    record.repo,
                    source.display()
                )));
            }
            let post_gc_anchor = match (current_heads.as_slice(), rewritten_head.as_deref()) {
                ([current], _) => current.as_str(),
                (_, Some(rewritten)) => rewritten,
                _ => unreachable!("non-empty current_heads"),
            };
            for collected in &collected_heads {
                super::store_gc_integrity::require_safe_progress(runner, &source, post_gc_anchor, collected).map_err(
                    |error| {
                        CubeError::InvalidArgument(format!(
                            "repo `{}`: collection completed, but a head published afterwards could not be \
                             verified to descend from the head collected against, so fresh-index verification \
                             was not performed: {error}",
                            record.repo
                        ))
                    },
                )?;
                index.verify(runner, MAINTENANCE_CMD_TIMEOUT, "after collection", collected)?;
            }
            collection_ms = collection_started.elapsed().as_millis();
        }
    }

    // Independent of the exclusive abandon/warmup path. Failure is reported
    // alongside the completed operation collection, never hidden or rolled back.
    // Keep recovery diagnostics even when operation collection was skipped.
    // An unrestorable copy prevents index removals, never operation cleanup.
    let mut index_report = recovery_report;
    if index_report.unreadable == 0 && matches!(collection, Collection::Immediate | Collection::Deferred) {
        let mut collected = super::store_gc_index::collect(runner, &source, processes);
        collected.restored += index_report.restored;
        index_report = collected;
    }
    let mut stale_pr_refs_removed = Vec::new();
    if source.join(".git").is_dir() {
        let git_refs = runner.run(&RealCommandRunner::invocation(
            &source,
            "git",
            &["for-each-ref", "--format=%(refname)", "refs/heads/pr/"],
        ))?;
        let bookmarks = run_jj(
            runner,
            database_path,
            &RealCommandRunner::invocation(
                &source,
                "jj",
                &[
                    "--ignore-working-copy",
                    "bookmark",
                    "list",
                    "-T",
                    PR_BOOKMARK_NAMES_TEMPLATE,
                    "glob:pr/*",
                ],
            ),
        )?;
        for stale in stale_pr_refs(&git_refs, &bookmarks) {
            if !dry_run {
                runner.run(&RealCommandRunner::invocation(
                    &source,
                    "git",
                    &["update-ref", "-d", &stale],
                ))?;
            }
            stale_pr_refs_removed.push(stale);
        }
    }

    let after = if dry_run { before } else { measure_op_store(&source) };
    let report = StoreGcReport {
        repo: record.repo.clone(),
        source,
        dry_run,
        keep_secs: keep.as_secs(),
        collection,
        before,
        after,
        abandoned_through,
        stale_pr_refs_removed,
        duration_ms: started.elapsed().as_millis(),
        exclusive_ms,
        collection_ms,
        index: index_report,
    };
    audit!(
        database_path,
        "repo.store_gc",
        repo = report.repo,
        dry_run = report.dry_run,
        collection = format!("{:?}", report.collection).to_lowercase(),
        abandoned_through = report.abandoned_through,
        operations_before = report.before.operations,
        operations_after = report.after.operations,
        views_before = report.before.views,
        views_after = report.after.views,
        bytes_before = report.before.bytes,
        bytes_after = report.after.bytes,
        stale_pr_refs_removed = report.stale_pr_refs_removed.len(),
        duration_ms = report.duration_ms as u64,
        exclusive_ms = report.exclusive_ms as u64,
        collection_ms = report.collection_ms as u64,
        index = report.index,
        per_store_quiet = processes.is_some(),
        collector_jj_version = collector_jj,
        fresh_index_verified = matches!(report.collection, Collection::Immediate | Collection::Deferred),
    );
    Ok(report)
}

/// Set on a detached upkeep child to the seconds it waits before starting;
/// see [`spawn_detached_store_gc`].
pub(super) const START_DELAY_ENV: &str = "CUBE_STORE_GC_START_DELAY_SECS";
/// The longest start delay a child honours, whatever it is handed.
pub(super) const START_DELAY_MAX_SECS: u64 = 15 * 60;

/// How long this process was asked to wait before starting its upkeep.
pub(super) fn start_delay(value: Option<&str>) -> Duration {
    Duration::from_secs(
        value
            .and_then(|secs| secs.trim().parse::<u64>().ok())
            .unwrap_or(0)
            .min(START_DELAY_MAX_SECS),
    )
}

/// Whether the periodic pass is due for `repo`.
pub(super) fn store_gc_due(store: &Store, repo: &str, now_epoch_s: i64) -> bool {
    match store.get_pool_metadata_i(&store_gc_last_at_key(repo)) {
        Ok(Some(last)) => now_epoch_s - last >= STORE_GC_INTERVAL_SECS,
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Start the upkeep for `repo` in a detached `cube repo gc` process and
/// stamp it as run. The periodic pool-GC pass is synchronous inside a
/// short-lived `cube workspace lease`, whose time budget is twenty seconds;
/// the first collection of a neglected store deletes files for minutes, so
/// it cannot run inline there. The child has closed standard streams,
/// outlives the lease call, takes the repo's store-gc lock so a second one
/// cannot run alongside it, and records its outcome in the audit log
/// (`repo.store_gc`).
///
/// The cube executable and the spawn both come from `runner`
/// ([`CommandRunner::cube_executable`], [`CommandRunner::spawn_detached`]):
/// this function never resolves or starts the running executable itself,
/// so a test double records the request and nothing is ever started under
/// test. Returns the request that was handed to the runner, when one was.
///
/// `start_delay_secs` is how long the child waits before it does anything:
/// one pool pass starts a child for every repo that is due, and children
/// that all start at once queue on the one host-wide gate and probe the
/// process table together.
pub(super) fn spawn_detached_store_gc(
    runner: &dyn CommandRunner,
    store: &Store,
    database_path: Option<&Path>,
    repo: &str,
    now_epoch_s: i64,
    start_delay_secs: u64,
) -> Option<CommandInvocation> {
    // Stamp first: a spawn that cannot start is retried next interval, while a
    // slow child must not be joined by a second one from the next lease.
    // Locating the cube binary must not leave the stamp stale, or every
    // subsequent lease would re-run the full pool pass for a repo this
    // function never advances.
    if let Err(err) = store.set_pool_metadata_i(&store_gc_last_at_key(repo), now_epoch_s) {
        eprintln!("cube: auto gc: cannot stamp store upkeep for {repo}: {err}");
        return None;
    }
    let exe = match runner.cube_executable() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("cube: auto gc: cannot locate the cube binary for store upkeep of {repo}: {err}");
            return None;
        }
    };
    // The child resolves its data dir the way this process did: an explicit
    // database path means a non-default data dir, handed down by env.
    let data_dir = database_path.and_then(Path::parent).map(Path::to_path_buf);
    let cwd = data_dir
        .clone()
        .or_else(|| crate::paths::data_dir().ok())
        .unwrap_or_else(std::env::temp_dir);
    let mut invocation = RealCommandRunner::invocation(&cwd, &exe.to_string_lossy(), &["repo", "gc", repo]);
    if let Some(data_dir) = data_dir {
        invocation
            .env
            .push(("CUBE_DATA_DIR".to_owned(), data_dir.to_string_lossy().into_owned()));
    }
    if start_delay_secs > 0 {
        invocation
            .env
            .push((START_DELAY_ENV.to_owned(), start_delay_secs.to_string()));
    }
    match runner.spawn_detached(&invocation) {
        Ok(pid) => eprintln!("cube: auto gc: started shared-store upkeep for {repo} in the background (pid {pid})"),
        Err(err) => eprintln!("cube: auto gc: cannot start shared-store upkeep for {repo}: {err}"),
    }
    Some(invocation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_heads_ignore_the_jj_lock_during_concurrent_commands() {
        let dir = tempfile::tempdir().unwrap();
        let heads = dir.path().join(".jj/repo/op_heads/heads");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join("aa"), b"").unwrap();
        std::fs::write(heads.join("bb"), b"").unwrap();
        std::fs::write(heads.join("lock"), b"").unwrap();
        assert_eq!(op_heads(dir.path()).unwrap(), ["aa", "bb"]);
        assert_eq!(count_op_heads(dir.path()).unwrap(), 2);
        std::fs::remove_file(heads.join("lock")).unwrap();
        assert_eq!(op_heads(dir.path()).unwrap(), ["aa", "bb"]);
    }
}
