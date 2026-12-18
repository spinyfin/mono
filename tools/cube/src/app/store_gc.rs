//! Shared-store upkeep: bound the jj operation log of a repo's shared
//! object store.
//!
//! Every cube workspace of a repo is a secondary jj workspace on one shared
//! store (`repos/<repo>`), so every operation any of them records — a
//! `jj new` on lease, a worker's snapshot, a bookmark set, a fetch — writes
//! one view file listing every bookmark in the store. The log grows without
//! bound unless old operations are abandoned and their files collected.
//!
//! The upkeep is the generic jj recipe, in two steps, run in the store's
//! primary checkout:
//!
//! 1. `jj op abandon ..<cut>`, where `<cut>` is the newest operation that
//!    ended before the keep window. Descendant operations are reparented
//!    onto the root; views are content-addressed and untouched, so the
//!    rewrite costs one small file per kept operation. The rewrite gives
//!    every kept operation a new id, so a jj command that loaded the old
//!    head and commits afterwards would leave a second operation head whose
//!    only common ancestor is the root, and jj would merge the two views
//!    against an empty base (conflicting bookmarks, undoing deletions,
//!    moving a workspace's `@`). The rewrite is therefore published only at
//!    an instant with no `jj` process at work on this store (polling outside
//!    the gate, then a look under exclusivity, retrying within the budget);
//!    when the store stays busy, the pass publishes and collects nothing and
//!    is due again within the hour (see "A store that is always in use"
//!    below). After the
//!    abandon the store must hold exactly one operation head; otherwise the
//!    pass stops before collecting and reports the extra heads. The heads
//!    are counted once more after the post-abandon quiet wait and before
//!    any collection, because a command that started mid-abandon loaded the
//!    old head and only commits its second head later.
//! 2. `jj util gc`, which deletes operation and view files no head reaches.
//!    By default jj only deletes files older than two weeks, and jj 0.26
//!    accepts no other threshold than `--expire now`. A collection that
//!    deleted a file a command in flight still names would leave that
//!    command's own operation with a missing parent, so the pass collects
//!    immediately (`--expire now`) only once it has observed an instant with
//!    no `jj` process *after* the abandon: every command that loaded the
//!    store before the rewrite has then finished, and any command that
//!    starts later loads the rewritten head, whose files the collection
//!    keeps. If the post-abandon polling never finds a quiet instant, the
//!    pass falls back to the two-week default. Either way it collects only
//!    when the head re-check found a single head.
//!    Collection validates against a private, freshly rebuilt index over the
//!    shared store, then runs `util gc` against the live store. Inherited
//!    indexes are not trusted: newer jj versions can omit legacy predecessors
//!    that jj 0.26 still needs when rebuilding. Fresh validation also runs
//!    before abandon (preserving the live cache on failure), and again after
//!    collection. `util gc` uses the live heads so a lease that started after
//!    the collection checkpoint stays reachable. Any validation failure fails
//!    the upkeep and records a failed audit event; a successful cached read is
//!    insufficient.
//!    The collector's Git child leaves refs loose and uses a temporary view
//!    with symlinked object directories. Git still packs and prunes objects,
//!    but cannot remove a directory between a concurrent writer's mkdir
//!    and rename. These overrides are scoped to the collector; repository
//!    configuration and manual Git GC remain unchanged.
//!    Git objects retain at least Git's default two-week grace period, even
//!    when jj operation/view history expires immediately. A writer may have
//!    created an object without publishing its keep ref yet. Longer configured
//!    Git retention is preserved; old unreachable objects are still pruned.
//!
//! Histories with at least 10,000 operations on jj 0.26, and all histories on
//! newer collectors, prepare the slow rewrite against private heads under a
//! shared gate. The exclusive step snapshots the primary working
//! copy, verifies the original head is unchanged, publishes the prepared head
//! and refreshes the primary working copy, verifying the head set before and
//! after (the refresh cannot be pinned to an operation, and jj merges
//! multiple heads on load). If live operations advanced the head, which on a
//! busy store they usually do during the preparation, the prepared rewrite is
//! caught up to the new head and the pass looks again; when its budget runs
//! out first it reports a concurrent skip, which counts toward the attention
//! surfaced by `cube workspace list`, and the next attempt is due within the
//! hour. The
//! quarantine is lifted only after the refresh is verified; a failed or
//! interrupted refresh is recorded durably and completed by the recovery that
//! readers attempt. Small histories on jj 0.26 run the abandon under the exclusive
//! host-wide [`JjGate`] through the head check. Every
//! `jj` command cube starts
//! (lease, goto, push, fetch; see `command_runner`) holds the gate shared for
//! its run, so none of those can load the pre-rewrite head; cube commands
//! wait at most two seconds, then return a retryable maintenance error.
//! The in-place abandon has a two-minute deadline. Index warm-up runs afterward
//! under a shared gate with its own five-minute deadline, pinned to the verified
//! operation so it cannot merge a racing head. Warm-up failure is audited and
//! non-fatal: independent fresh-index verification still gates collection.
//! Interrupted rewrites are
//! checked before releasing exclusivity. A durable, atomically published
//! marker rejects readers until recovery observes no jj processes and one
//! head under the exclusive gate. Readers attempt this recovery immediately,
//! even for unregistered stores; busy or unverifiable stores return exit 75.
//! Multiple heads require repair, and an invalid owner requires explicit
//! operator verification before marker removal. GC refuses foreign markers.
//! Post-abandon polling and collection hold only a shared gate.
//! A `jj` command that does not go through cube (a worker's own shell, the
//! engine) cannot take part, so for
//! those the process-table probes and the head checks detect a race rather
//! than prevent it. Every run records its outcome (maintained,
//! skipped, failed) in pool metadata, and `cube workspace list` reports
//! repos whose runs keep being skipped or failing.
//!
//! # A store that is always in use
//!
//! A store with dozens of workers never has a quiet host, and its log grows
//! faster than a rewrite that starts over can be prepared: mono's passes all
//! reported a concurrent skip for a week while its log passed 60,000
//! operations, and each of them left its unpublished rewrite in the store.
//! The pass therefore asks for as little as it can and wastes none of it:
//!
//! - **Quiet means this store.** The probe ([`StoreQuiet`]) counts the `jj`
//!   processes whose directory or `-R` argument is in one of this store's
//!   workspaces. Another repo's workers do not hold this repo's pass up. A
//!   process the table cannot place counts as busy.
//! - **Only publication needs the quiet instant.** The rewrite is prepared
//!   while the store is in use. When the head has moved by the time the pass
//!   holds the gate, the same preparation is caught up to it
//!   (`PreparedRewrite::catch_up`): `op abandon` is deterministic, so a
//!   second run over the same cut reuses every file the first one wrote and
//!   adds only the new operations. Publication is a compare-and-swap of the
//!   head under the exclusive gate, so a command that slips in costs a
//!   catch-up and never a second head. The window search (`Window::seek`) is
//!   bounded in time, not in attempts: a quiet wait per attempt, which
//!   restarts after each catch-up, inside `store_gc_quiet::CONVERGE_BUDGET` overall.
//! - **The published head adopts the index of the head it replaces.** jj
//!   0.26 builds the index for an operation it has not seen by reading every
//!   ancestor's view, minutes on a long log, and no window lasts that long.
//!   The two heads show the same commits, so the association is copied. The
//!   adopted index also lists commits only abandoned operations showed, so
//!   before collecting the pass installs the index it rebuilt from nothing to
//!   verify the store (`GcIndex::install`); that is what lets `util gc` drop
//!   the `refs/jj/keep/*` of those commits and Git prune their objects. The
//!   install needs the head unchanged across the rebuild. When it is not, the
//!   pass collects on the adopted index, a safe superset: the operation and
//!   view files go now, the keep refs on a later pass.
//! - **A store that stays busy gets a held window.** When the log reaches
//!   `ESCALATE_OPERATIONS` reachable operations, or `ESCALATE_BUSY_PASSES`
//!   passes in a row found the store busy (both in `store_gc_quiet`), a pass
//!   that found no window holds new `cube workspace lease` calls on this repo
//!   for at most `LEASE_HOLD_MAX` ([`LeaseHold`]) and searches once more.
//!   A lease that meets the hold waits for it, at most `LEASE_HOLD_WAIT`,
//!   and then proceeds whether or not it has gone: a hold delays leases and
//!   never refuses one. Nothing is signalled or stopped. The hold stops the
//!   operations leases write, which is about half of a busy store's traffic;
//!   workers' own commands are not cube's to stop, so it makes a window
//!   likely rather than certain, and the compare-and-swap keeps a miss safe.
//! - **Nothing unpublished stays in the store.** A preparation writes its
//!   operation files into the shared store, where nothing reaches them. A
//!   pass that ends without publishing removes them
//!   (`PreparedRewrite::discard`), and a pass that was killed or failed
//!   leaves a record of them beside the store that the next pass sweeps
//!   (`sweep_unpublished`). Files no record names, such as those earlier
//!   versions left, go with the first collection that runs with
//!   `--expire now`.
//! - **Busy is not failure.** A process table that does not answer in time
//!   and a gate another repo's pass holds for longer than this one waits both
//!   count as a busy store: recorded as skipped, due again within the hour.
//!   One pool pass starts the children for the repos that are due
//!   `STAGGER_SECS` apart, so they do not all reach the gate at once.
//!
//! Two environment switches, both on unless set to `0`, `false`, `off` or
//! `no`: `CUBE_STORE_GC_CONVERGE=0` restores the pass that waits for the
//! whole host to be quiet and prepares the rewrite again at most
//! [`MAX_REPREPARES`] times; `CUBE_STORE_GC_LEASE_HOLD=0` keeps the
//! converging pass and never holds leases.
//!
//! Each workspace's working copy records the id of the operation it last
//! updated at, and the abandon rewrites that operation under a new id
//! without remapping the record. Verified on jj 0.26.0: a workspace whose
//! recorded operation was abandoned and collected by `--expire now`, and
//! whose `@` was rewritten from another workspace in the meantime, still
//! runs its next command (`jj status`) normally and lands on the rewritten
//! `@` without `jj workspace update-stale`.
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
use crate::app::store_gc_quiet::{LeaseHold, StoreQuiet, lease_hold_path, should_escalate};

#[path = "store_gc_rewrite.rs"]
mod rewrite;
pub(crate) use rewrite::{recover_refresh, recover_stale_primary};
#[path = "store_gc_window.rs"]
mod window;

/// How many times a staged rewrite is prepared again because live operations
/// advanced while it was being prepared. Each preparation takes minutes on a
/// large log, and ordinary worker activity makes one such advance likely.
pub(super) const MAX_REPREPARES: usize = 3;
/// After a pass that found the store busy, the next upkeep is due again in
/// this long instead of a day, so one busy window does not skip a day.
pub(super) const CONCURRENT_RETRY_SECS: i64 = 60 * 60;

/// Operations newer than this are never abandoned. Three days of history
/// keeps `jj op undo` useful while the log stays bounded.
pub(super) const DEFAULT_KEEP: Duration = Duration::from_secs(3 * 24 * 60 * 60);
/// The periodic pass runs the upkeep for a repo at most this often.
pub(super) const STORE_GC_INTERVAL_SECS: i64 = 24 * 60 * 60;
/// Listing and collecting a large log can touch hundreds of thousands of
/// files. These reader operations do not exclude leases.
const MAINTENANCE_CMD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long maintenance may wait for a quiet store (a quiet host, when the
/// pass does not converge) or the exclusive gate. Polling for quiet happens
/// outside exclusivity.
pub(super) const QUIESCENCE_WAIT: Duration = Duration::from_secs(5 * 60);
/// How often the quiescence wait looks at the process table.
const QUIESCENCE_POLL: Duration = Duration::from_millis(250);
/// Bound the rewrite while readers are excluded, allowing a large kept DAG.
/// Timeout kills and reaps the child; heads are checked even on failure.
/// Large logs use staged preparation outside this exclusive budget.
const EXCLUSIVE_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// A full rebuild of mono's 18 GiB operation store took 148s. Allow roughly
/// twice that measured time without extending host-wide reader exclusion.
const INDEX_WARMUP_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How many times a pass that published a rewrite rebuilds the fresh index
/// for a head that moved during the rebuild, before it collects against the
/// index the head inherited. Each rebuild is minutes on a large store.
const INDEX_REFRESH_ATTEMPTS: usize = 2;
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

/// Pool-metadata key counting `repo`'s consecutive upkeep runs that found the
/// store too busy to rewrite. Unlike [`store_gc_failures_key`] a failed run
/// neither adds to it nor resets it: it says nothing about how busy the
/// store is.
pub(crate) fn store_gc_busy_key(repo: &str) -> String {
    format!("store_gc_consecutive_busy:{repo}")
}

/// How many upkeep runs in a row found `repo`'s store too busy to rewrite.
pub(super) fn store_gc_busy_streak(store: &Store, repo: &str) -> i64 {
    store
        .get_pool_metadata_i(&store_gc_busy_key(repo))
        .ok()
        .flatten()
        .unwrap_or(0)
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
    /// A concurrent jj operation was in flight before anything was
    /// rewritten, or operations kept moving the head for as long as the pass
    /// tried to publish; nothing was abandoned or collected and the next pass
    /// retries. Neither counts as a failure nor resets the failure streak.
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
    // is busy every time (collection retried within the hour, see
    // `CONCURRENT_RETRY_SECS`) must be reported, not quietly left to grow.
    let failures = if outcome == StoreGcOutcome::Maintained {
        0
    } else {
        store
            .get_pool_metadata_i(&store_gc_failures_key(repo))?
            .unwrap_or(0)
            .saturating_add(1)
    };
    store.set_pool_metadata_i(&store_gc_failures_key(repo), failures)?;
    let busy = match outcome {
        StoreGcOutcome::Maintained => Some(0),
        StoreGcOutcome::Skipped | StoreGcOutcome::Concurrent => {
            Some(store_gc_busy_streak(store, repo).saturating_add(1))
        }
        StoreGcOutcome::Failed => None,
    };
    match busy {
        Some(busy) => store.set_pool_metadata_i(&store_gc_busy_key(repo), busy),
        None => Ok(()),
    }
}

/// A repo whose last upkeep runs did not maintain its store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct StoreGcAttention {
    pub repo: String,
    pub last_outcome: StoreGcOutcome,
    pub consecutive_failures: i64,
}

impl StoreGcAttention {
    pub(super) fn summary(&self) -> String {
        format!(
            "Store upkeep: {} has not been maintained for {} consecutive run(s) (last: {}); the op log is growing. \
             Run `cube repo gc {}` and check the audit log (`repo.store_gc`).",
            self.repo,
            self.consecutive_failures,
            self.last_outcome.label(),
            self.repo
        )
    }
}

/// Repos in `repos` whose last upkeep run was skipped or failed.
pub(super) fn store_gc_attention(store: &Store, repos: &[String]) -> Vec<StoreGcAttention> {
    repos
        .iter()
        .filter_map(|repo| {
            let consecutive_failures = store
                .get_pool_metadata_i(&store_gc_failures_key(repo))
                .ok()
                .flatten()
                .filter(|n| *n > 0)?;
            let last_outcome = store
                .get_pool_metadata_i(&store_gc_outcome_key(repo))
                .ok()
                .flatten()
                .and_then(StoreGcOutcome::from_code)?;
            Some(StoreGcAttention {
                repo: repo.clone(),
                last_outcome,
                consecutive_failures,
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

/// The single head at a collection checkpoint: a hard error after an abandon
/// in this pass, `None` (a retryable skip) when nothing was rewritten.
fn head_at_checkpoint(record: &RepoRecord, source: &Path, when: &str, abandoned: bool) -> Result<Option<String>> {
    if abandoned {
        require_single_op_head(record, source, when).map(Some)
    } else {
        single_op_head_before_rewrite(source)
    }
}

fn gate_data_dir(database_path: Option<&Path>) -> Result<PathBuf> {
    Ok(match database_path.and_then(Path::parent) {
        Some(parent) => parent.to_path_buf(),
        None => crate::paths::data_dir()?,
    })
}

/// The shared [`JjGate`] a pass reads the store under, waiting up to `wait`
/// for another repo's pass to finish publishing.
fn reader_gate(database_path: Option<&Path>, wait: Duration) -> Result<JjGate> {
    JjGate::shared(&JjGate::path(&gate_data_dir(database_path)?), wait)
}

/// How many operation files a cleanup of unpublished rewrites removed. A
/// cleanup that fails costs disk until the next collection, not the pass.
fn discarded(repo: &str, removed: Result<usize>) -> usize {
    removed.unwrap_or_else(|error| {
        eprintln!("cube: store gc: {repo}: could not remove the operation files of an unpublished rewrite: {error}");
        0
    })
}

/// The exclusive [`JjGate`] for the store gate file under the data dir the
/// run resolves. `None` when cube-started jj commands never drained within
/// `wait`, which skips the abandon like a host that is never quiet.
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
    /// before anything was rewritten, or the head moved every time the pass
    /// was ready to publish, so nothing was abandoned or collected; the next
    /// pass retries.
    Concurrent,
    /// `jj util gc --expire now`, after an instant with no jj process.
    Immediate,
    /// `jj util gc` with jj's two-week threshold: the store never went
    /// quiet within the wait, so files that a command in flight may still
    /// name are left for a later pass.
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
    /// Wall time excluding readers, including probes and the rewrite.
    pub exclusive_ms: u128,
    /// Wall time in jj's collector, which does not exclude readers.
    pub collection_ms: u128,
    /// How many times the prepared rewrite was brought up to a newer head.
    #[builder(default)]
    pub catch_ups: u32,
    /// How long new leases on the repo were held for this pass, if at all.
    #[builder(default)]
    pub lease_hold_ms: u128,
    /// Whether the head collected against got an index rebuilt from the
    /// operations still in the log, which is what lets the collection drop
    /// the keep refs and objects only abandoned operations named.
    #[builder(default)]
    pub index_refreshed: bool,
    /// Operation files of rewrites that were prepared and never published,
    /// by this pass or one that died, removed by this pass.
    #[builder(default)]
    pub unpublished_removed: usize,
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
            Collection::Skipped if self.lease_hold_ms > 0 => {
                "; skipped (jj never went quiet, even with new leases held; nothing was abandoned or collected)"
            }
            Collection::Skipped => "; skipped (jj never went quiet, nothing was abandoned or collected)",
            Collection::Concurrent => {
                "; skipped (a concurrent jj operation was in flight, nothing was abandoned or collected)"
            }
            Collection::Immediate => "; collected immediately",
            Collection::Deferred => "; collection deferred to jj's two-week threshold (jj never went quiet)",
        };
        format!(
            "{}: {cut}{collected}; op store {} operations / {} views / {} -> {} operations / {} views / {}; {} stale pr/* git ref(s) {}; {} ms",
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
        )
    }
}

/// How a pass gets its window on a store that is in use; see the module doc.
/// A pass without one behaves as it did before this existed: it needs the
/// whole host free of `jj` and gives up after a few preparations.
#[derive(Clone, Copy)]
pub(super) struct Converge<'a> {
    /// Where the pass looks for `jj` processes on the store.
    pub(super) processes: &'a dyn WorkspaceProcessTable,
    /// Whether the pass may hold new leases on the repo when it must.
    pub(super) lease_hold: bool,
    /// How many passes in a row found the store too busy before this one.
    pub(super) consecutive_busy: i64,
    /// The most a pass spends looking for its window before any lease hold.
    pub(super) budget: Duration,
    /// The most a pass holds new leases for.
    pub(super) hold_max: Duration,
}

impl<'a> Converge<'a> {
    /// The production limits; see `store_gc_quiet` for what they were
    /// measured against.
    pub(super) fn new(processes: &'a dyn WorkspaceProcessTable, lease_hold: bool, consecutive_busy: i64) -> Self {
        Self {
            processes,
            lease_hold,
            consecutive_busy,
            budget: super::store_gc_quiet::CONVERGE_BUDGET,
            hold_max: super::store_gc_quiet::LEASE_HOLD_MAX,
        }
    }
}

/// Run the upkeep for one repo's shared store. See the module doc for the
/// steps. `quiescence` bounds each wait for a quiet instant and for the
/// gate; process probes under that gate never wait for one.
pub(super) fn gc_repo_store(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    record: &RepoRecord,
    keep: Duration,
    quiescence: Duration,
    dry_run: bool,
    converge: Option<Converge<'_>>,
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
                    converge,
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

/// How a pass drives `jj`: the bound on each command run under the exclusive
/// gate (production always uses [`EXCLUSIVE_COMMAND_TIMEOUT`]), the version
/// of the `jj` that collects, recorded in the audit rows, and how the pass
/// gets its window.
pub(super) struct Collector<'a> {
    pub(super) exclusive_timeout: Duration,
    pub(super) jj_version: Option<&'a str>,
    pub(super) converge: Option<Converge<'a>>,
}

/// [`gc_repo_store`] with the bound on each command run under the exclusive
/// gate given explicitly; production always uses [`EXCLUSIVE_COMMAND_TIMEOUT`].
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
        converge,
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

    // A converging pass outwaits another repo's pass at the gate; the two
    // seconds every other command waits would fail it for a day.
    let gate_wait = match converge {
        Some(_) => quiescence.max(JJ_GATE_WAIT),
        None => JJ_GATE_WAIT,
    };
    let store_quiet = match converge {
        Some(converge) => Some(StoreQuiet::new(converge.processes, &source)?),
        None => None,
    };
    // One instant with no jj at work: on this store when the pass converges,
    // on the whole host otherwise.
    let quiet_within = |timeout: Duration| -> Result<bool> {
        match &store_quiet {
            Some(quiet) => Ok(quiet.wait(timeout, QUIESCENCE_POLL)),
            None => wait_for_jj_quiescence(runner, &source, timeout, QUIESCENCE_POLL),
        }
    };
    // A pass that died after preparing a rewrite left that rewrite's
    // operation files in the store and a record of them beside it.
    let mut unpublished_removed = 0;
    if !dry_run && converge.is_some() && rewrite::has_leftover_scratch(&source) {
        let _reader = reader_gate(database_path, gate_wait)?;
        unpublished_removed += discarded(&record.repo, rewrite::sweep_unpublished(runner, &source));
    }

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
    let abandoned_through = select_abandon_cut(&op_log, now, keep);
    let mut collection = Collection::None;
    let mut exclusive_started = None;
    let mut exclusive_ms = 0;
    let mut collection_ms = 0;
    let mut abandoned_through = abandoned_through;
    let reachable_operations = op_log.lines().filter(|line| !line.trim().is_empty()).count() as u64;
    let mut catch_ups = 0;
    let mut lease_hold_ms = 0;
    let mut index_refreshed = false;
    if !dry_run {
        // Validate before rewriting operations: a damaged store can still
        // load from its live cached index, which must remain usable on error.
        let index = {
            let _reader = reader_gate(database_path, gate_wait)?;
            let index = GcIndex::new(&source)?;
            // Only the shared gate is held and the host need not be quiet, so
            // a second head is an ordinary concurrent operation that jj
            // merges on its next load, not damage. Verify every head.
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
        // Large histories, and newer jj even on small histories, prepare with
        // private heads while holding only a shared gate; publish only if no
        // live operation has advanced since preparation. Preparation takes
        // minutes, so live operations often advance meanwhile; the pass then
        // brings the prepared rewrite up to the new head (or, without
        // `converge`, prepares again a bounded number of times).
        let staged_cut = abandoned_through.clone().filter(|_| {
            collector_jj
                .and_then(|v| v.strip_prefix("jj "))
                .and_then(super::store_gc_integrity::parse_major_minor)
                .is_some_and(|version| super::store_gc_integrity::uses_staged_rewrite(version, before.operations))
        });
        let prepare = |cut: &str| -> Result<Option<rewrite::PreparedRewrite>> {
            rewrite::prepare_with_recovery(runner, database_path, &source, cut, converge.is_some())
        };
        let mut staged = match staged_cut.as_deref() {
            Some(cut) => Some(prepare(cut)?),
            None => None,
        };
        let staged_is_stale = |staged: &Option<Option<rewrite::PreparedRewrite>>| -> Result<bool> {
            Ok(match staged {
                Some(Some(prepared)) => !prepared.is_current(&source)?,
                Some(None) => true,
                None => false,
            })
        };
        // Held through the rewrite and head check:
        // cube-started jj commands wait on it, so
        // none of them can load the pre-rewrite head in between.
        let mut gate = None;
        if let Some(cut) = abandoned_through.clone() {
            // The abandon rewrites every kept operation under a new id, so
            // it runs only with the gate held and at an instant with no jj
            // process to race it. Quiet-host polling, gate acquisition and
            // the re-probe under the gate are retried within one budget,
            // releasing the gate between attempts, so lease churn or a
            // single racing jj does not skip the pass for a day.
            let mut budget = Instant::now();
            let mut reprepares = 0;
            let mut host_quiet = true;
            let mut head_moved = false;
            // Held, when the pass had to escalate, until the rewrite is
            // published and the primary working copy is on it.
            let mut hold = None;
            if let (Some(converge), Some(quiet)) = (converge, store_quiet.as_ref()) {
                host_quiet = false;
                let mut window = window::Window::builder()
                    .runner(runner)
                    .maybe_database_path(database_path)
                    .record(record)
                    .source(&source)
                    .quiet(quiet)
                    .cut(&cut)
                    .exclusive_timeout(exclusive_timeout)
                    .build();
                gate = window.seek(
                    &mut staged,
                    &window::Bounds {
                        attempt: quiescence,
                        overall: converge.budget,
                        hold: None,
                    },
                )?;
                if gate.is_none()
                    && converge.lease_hold
                    && should_escalate(reachable_operations, converge.consecutive_busy)
                {
                    // The store was in use the whole time, and has been for
                    // long enough to matter: keep new leases off it for a
                    // bounded moment. Nothing running is stopped, and a
                    // lease that outwaits the hold proceeds as usual.
                    hold = LeaseHold::acquire(&lease_hold_path(&record.repo, database_path)?, converge.hold_max)?;
                    if let Some(held) = &hold {
                        gate = window.seek(
                            &mut staged,
                            &window::Bounds {
                                attempt: held.remaining(),
                                overall: held.remaining(),
                                hold: Some(held),
                            },
                        )?;
                    }
                }
                catch_ups = window.catch_ups;
                head_moved = window.head_moved;
                if gate.is_some() {
                    exclusive_started = Some(Instant::now());
                }
            }
            while gate.is_none() && host_quiet && budget.elapsed() < quiescence.max(Duration::from_millis(1)) {
                let remaining = quiescence.saturating_sub(budget.elapsed());
                host_quiet = wait_for_jj_quiescence(runner, &source, remaining, QUIESCENCE_POLL)?;
                if !host_quiet {
                    break;
                }
                let remaining = quiescence.saturating_sub(budget.elapsed());
                let Some(candidate) = jj_maintenance_gate(database_path, remaining)? else {
                    continue;
                };
                reconcile_quarantine(runner, &candidate, record, &source)?;
                if staged.is_some() {
                    // Edits the primary working copy gained since the
                    // preparation become an operation here, which the
                    // staleness check below then sees. This can take seconds
                    // on a large store, so it precedes the quiet-host probe:
                    // no jj process may start unobserved between that probe
                    // and publication.
                    rewrite::snapshot_primary(runner, &source, exclusive_timeout)?;
                }
                if wait_for_jj_quiescence(runner, &source, Duration::ZERO, QUIESCENCE_POLL)? {
                    if staged.is_some() && staged_is_stale(&staged)? && reprepares < MAX_REPREPARES {
                        drop(candidate);
                        reprepares += 1;
                        staged = Some(prepare(&cut)?);
                        budget = Instant::now();
                        continue;
                    }
                    exclusive_started = Some(Instant::now());
                    gate = Some(candidate);
                }
            }
            let mut raced = false;
            if gate.is_some() && (op_heads(&source)?.len() != 1 || staged_is_stale(&staged)?) {
                // A concurrent head that predates the abandon: the abandon
                // would rewrite every head and the after-abandon check
                // would mistake it for a race. Rewrite nothing instead.
                drop(gate.take());
                exclusive_started = None;
                abandoned_through = None;
                collection = Collection::Concurrent;
            } else if let Some(active_gate) = gate.as_ref() {
                active_gate.quarantine(&source)?;
                if let Some(Some(prepared)) = &staged {
                    // The refresh is recorded before publication: a crash
                    // anywhere after it leaves the quarantine, and its
                    // recovery finishes and verifies the refresh, or sees
                    // from the head that nothing was published.
                    active_gate.require_refresh(prepared.original(), prepared.rewritten())?;
                    // A converging pass gives the rewritten head the index
                    // of the head it replaces, so no command has to rebuild
                    // one while the gate excludes every other.
                    let published = prepared.publish(&source, converge.is_some());
                    if published.is_err() && !op_heads(&source)?.iter().any(|head| head == prepared.rewritten()) {
                        // The rewrite is not a head, so nothing was published:
                        // a command outside cube's gate advanced the store
                        // first. The store is as it was.
                        active_gate.clear_refresh()?;
                        active_gate.clear_quarantine(&source)?;
                        raced = true;
                    } else {
                        // On failure both markers stay, and the pass fails.
                        published?;
                        rewrite::complete_refresh(runner, &source, prepared.rewritten(), exclusive_timeout)?;
                        // The prepared head, not whatever a refresh left,
                        // anchors every later ancestry check.
                        rewritten_head = Some(prepared.rewritten().to_owned());
                        active_gate.clear_refresh()?;
                        active_gate.clear_quarantine(&source)?;
                    }
                } else {
                    let range = format!("..{cut}");
                    let abandon = runner.run_with_timeout(
                        &gated_jj_invocation(&source, &["--ignore-working-copy", "op", "abandon", &range]),
                        exclusive_timeout,
                    );
                    rewritten_head = Some(require_single_op_head(record, &source, "after the abandon")?);
                    active_gate.clear_quarantine(&source)?;
                    abandon?;
                }
            } else {
                gate = None;
                abandoned_through = None;
                // A store whose head kept moving was caught up with, and is
                // reported as raced; one that never had a quiet instant is
                // reported as never quiet.
                collection = if head_moved {
                    Collection::Concurrent
                } else {
                    Collection::Skipped
                };
            }
            if raced {
                drop(gate.take());
                exclusive_started = None;
                abandoned_through = None;
                collection = Collection::Concurrent;
            }
            if let Some(held) = hold.take() {
                lease_hold_ms = held.held().as_millis();
            }
            if converge.is_some()
                && rewritten_head.is_none()
                && let Some(Some(prepared)) = staged.take()
            {
                // Nothing was published, so the operation files the
                // preparation wrote are reachable from nothing. Removed
                // under a shared gate (the exclusive one has gone); when
                // that cannot be had, the record the preparation keeps
                // beside the store lets the next pass remove them.
                match reader_gate(database_path, gate_wait) {
                    Ok(_reader) => {
                        unpublished_removed += discarded(&record.repo, prepared.discard(runner, &source));
                    }
                    Err(error) => eprintln!(
                        "cube: store gc: {}: the unpublished rewrite is left for the next pass to remove: {error}",
                        record.repo
                    ),
                }
            }
        }
        'collect: {
            if matches!(collection, Collection::Skipped | Collection::Concurrent) {
                break 'collect;
            }
            // The observation that makes `--expire now` safe has to come
            // after the abandon: it is the commands that loaded the store
            // before the rewrite that must have finished.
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
                if staged_cut.is_some() {
                    // The staged rewrite left every working copy on an
                    // operation the new head does not descend from. Refresh
                    // the free ones now, so a lease does not have to.
                    let refresh_started = Instant::now();
                    let refresh =
                        rewrite::refresh_free_workspaces(runner, database_path, &record.repo, exclusive_timeout);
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
                            "cube: store gc: {}: free workspaces were not refreshed after the rewrite: {error}",
                            record.repo
                        );
                    }
                }
            }
            // The fresh-index rebuild can take minutes, so it runs first and
            // pinned to the checked head: a head published meanwhile cannot
            // be merged into it. The quiet observation and the head check
            // come after it, immediately before `util gc`, so neither goes
            // stale.
            let collection_started = Instant::now();
            let Some(mut head) = head_at_checkpoint(
                record,
                &source,
                "before the collection rebuild",
                rewritten_head.is_some(),
            )?
            else {
                collection = Collection::Concurrent;
                break 'collect;
            };
            if let Some(ref rewritten) = rewritten_head {
                super::store_gc_integrity::require_safe_progress(runner, &source, rewritten, &head)?;
            }
            index.verify(runner, MAINTENANCE_CMD_TIMEOUT, "before collection", &head)?;
            // A converging pass published its rewrite on the index of the
            // head it replaced, which still names every commit the abandoned
            // operations did, and jj keeps whatever the index names. The
            // index just rebuilt for `head` names only what the operations
            // left in the log do; it becomes that head's index if the head
            // has not moved. When it has, the rebuild is repeated at the new
            // head a bounded number of times, and after that the collection
            // runs on the inherited index: it removes every operation and
            // view it would have, and leaves the commits for a later pass.
            let mut refreshes = 1;
            while converge.is_some() {
                let Some(now_head) =
                    head_at_checkpoint(record, &source, "before the index refresh", rewritten_head.is_some())?
                else {
                    break;
                };
                if now_head == head {
                    index_refreshed = index.install(&head)?;
                    break;
                }
                if rewritten_head.is_none() || refreshes >= INDEX_REFRESH_ATTEMPTS {
                    break;
                }
                super::store_gc_integrity::require_safe_progress(runner, &source, &head, &now_head)?;
                index.verify(runner, MAINTENANCE_CMD_TIMEOUT, "before collection", &now_head)?;
                head = now_head;
                refreshes += 1;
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
            // A command that started during the abandon or the rebuild
            // loaded an older head and may have committed on it since; that
            // head only shows up now, on both the immediate and deferred
            // paths.
            let Some(current) = head_at_checkpoint(record, &source, "before the collection", rewritten_head.is_some())?
            else {
                collection = Collection::Concurrent;
                break 'collect;
            };
            super::store_gc_integrity::require_safe_progress(runner, &source, &head, &current)?;
            if quiet && refs_stay_loose.is_ok() {
                gc_args.extend(["--expire", "now"]);
                collection = Collection::Immediate;
            } else {
                collection = Collection::Deferred;
            }
            // Collection is a reader: leases proceed, but another rewrite
            // cannot invalidate the head this collector loaded. `util gc`
            // runs against the live store so those leases stay reachable.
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
            for collected in &collected_heads {
                super::store_gc_integrity::require_safe_progress(runner, &source, &current, collected).map_err(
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
        catch_ups,
        lease_hold_ms,
        index_refreshed,
        unpublished_removed,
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
        converging = converge.is_some(),
        catch_ups = report.catch_ups,
        lease_hold_ms = report.lease_hold_ms as u64,
        index_refreshed = report.index_refreshed,
        unpublished_removed = report.unpublished_removed,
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
    let exe = match runner.cube_executable() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("cube: auto gc: cannot locate the cube binary for store upkeep of {repo}: {err}");
            return None;
        }
    };
    // Stamp first: a spawn that fails is retried next interval, while a
    // slow child must not be joined by a second one from the next lease.
    if let Err(err) = store.set_pool_metadata_i(&store_gc_last_at_key(repo), now_epoch_s) {
        eprintln!("cube: auto gc: cannot stamp store upkeep for {repo}: {err}");
        return None;
    }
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
