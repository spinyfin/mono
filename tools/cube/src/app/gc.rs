//! Garbage collection: consumed bookmarks, aged
//! unhealthy workspaces, stale logs, and the background pool GC trigger.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::command_runner::{CommandRunner, RealCommandRunner};
use crate::metadata::{WorkspaceHealth, WorkspaceRecord, WorkspaceState};
use crate::store::{EffectiveState, Store, WorkspaceListFilter};
use crate::{audit, config, paths};

use crate::app::cleanup::{any_cleanup_awaiting_retry, any_volume_below_low_water};
use crate::app::disk::human_bytes;
use crate::app::errors::Result;
use crate::app::fetch_coalesce::coalesced_fetch;
use crate::app::health::probe_workspace_reuse;
use crate::app::jj::{self, run_jj, run_jj_network, workspace_path_exists};
use crate::app::jj_registrations::reconcile_jj_registrations;
use crate::app::pr_head;
use crate::app::process_guard::{audit_sweep, ensure_no_live_processes_or};
use crate::app::reclaim::{compact_free_workspaces, has_free_workspace_surplus, trim_free_workspaces_to_mark};
use crate::app::reconcile::reconcile_free_workspace_health;
use crate::app::reset::reset_workspace_after_fetch_within;
use crate::app::rewrite_scratch;
use crate::app::salvage::{
    ProbeSalvageError, ProbedAndSalvaged, attributed_holder, attributed_task, discard_salvage_record,
    gc_aged_salvage_records, probe_and_salvage,
};
use crate::app::squash_bookmark_gc;
use crate::app::store_gc::{spawn_detached_store_gc, store_gc_due};
use crate::app::stuck_prune::has_stuck_prune_candidates;
use crate::app::util::current_epoch_s;
use workspace_procs::WorkspaceProcessTable;

/// Pool-wide gc runs at most once per 24 hours (when there is no known
/// backlog), triggered from `cube workspace lease`.
pub(super) const AUTO_GC_INTERVAL_SECS: i64 = 24 * 60 * 60;
/// Stamped on COMPLETION of a pool GC pass; gates the throttle above.
pub(super) const POOL_GC_LAST_AT_KEY: &str = "last_pool_gc_at";
/// Stamped before running the GC pass, to prevent two overlapping `cube
/// workspace lease` invocations from both running a pass at once. The pass
/// itself now runs synchronously (see `maybe_trigger_pool_gc`), bounded by
/// POOL_GC_TIME_BUDGET and wrapped in `catch_unwind`, so it always clears/
/// advances this key before the triggering process exits — a started-but-
/// never-completed pass should no longer be possible. This timeout is kept
/// only as a safety net against a process that dies by external means (e.g.
/// SIGKILL) mid-pass.
pub(super) const POOL_GC_STARTED_AT_KEY: &str = "last_pool_gc_started_at";
pub(super) const POOL_GC_IN_PROGRESS_TIMEOUT_SECS: i64 = 5 * 60; // 5 minutes

/// Wall-clock budget for a pool GC pass triggered automatically from `cube
/// workspace lease`. `lease` is a short-lived CLI process — it used to spawn
/// GC on a detached `std::thread` and exit immediately after, which killed
/// the thread mid-pass on essentially every invocation (the pass never got
/// to stamp completion). Running synchronously fixes that, but a lease call
/// can't be allowed to block on an unbounded pass, so per-workspace GC work
/// checks this deadline before starting each new unit of work and stops
/// early — cleanly, not by being killed — once it's exceeded. The explicit,
/// operator-invoked `cube workspace gc` verb is unbounded by design (`None`
/// deadline) since it isn't on the lease hot path.
const POOL_GC_TIME_BUDGET: Duration = Duration::from_secs(20);

/// How soon a pool GC pass that hit POOL_GC_TIME_BUDGET before clearing all
/// aged-unhealthy candidates is eligible to run again, instead of waiting the
/// full AUTO_GC_INTERVAL_SECS. Keeps a backlog draining across many short,
/// bounded passes rather than stalling for a day once there's more work than
/// one budget allows.
pub(super) const POOL_GC_BACKLOG_RETRY_SECS: i64 = 5 * 60;

/// Whether the last pass's free-pool trim showed it could make progress: `1`
/// if it removed at least one workspace or stopped early at its deadline, `0`
/// if it walked every candidate it had and could remove none.
///
/// This is what makes a free-workspace surplus an actionable backlog signal
/// rather than a raw one. A repo whose surplus is entirely unpushed work sits
/// above its mark permanently, and that is the intended outcome — the mark is
/// a disk target, not a promise that outranks somebody's afternoon. Counting
/// that steady state as backlog would pin the throttle at
/// [`POOL_GC_BACKLOG_RETRY_SECS`] forever, so every five minutes some `cube
/// workspace lease` would pay a synchronous pass whose trim re-fetches each of
/// those same candidates and removes nothing: lease latency and shared-store
/// contention for guaranteed zero progress. A surplus therefore only shortens
/// the interval while the previous pass demonstrated it could act on one; a
/// pass that came up empty falls back to [`AUTO_GC_INTERVAL_SECS`].
pub(super) const POOL_GC_TRIM_PROGRESS_KEY: &str = "last_pool_gc_trim_made_progress";

/// The same signal for repo-declared workspace cleanup: `1` if the last pass
/// cleaned something or stopped early at its deadline, `0` if it walked every
/// eligible workspace and could clean none (all busy, all failing). Free-space
/// pressure and failed-cleanup marks only shorten the GC interval while the
/// previous pass showed it could act on them, so a volume that stays low with
/// nothing cleanable — or a cleanup command that keeps failing — does not pin
/// the throttle at [`POOL_GC_BACKLOG_RETRY_SECS`].
pub(super) const POOL_GC_CLEANUP_PROGRESS_KEY: &str = "last_pool_gc_cleanup_made_progress";

/// The same signal for the stuck-workspace prune: `1` if the last pass removed
/// or recovered something, `0` if it walked its candidates and acted on none
/// (all holding unpushed work, unverifiable, or still occupied). Candidates
/// only shorten the GC interval while the previous pass showed it could act
/// on them, so a persistent unprunable row does not pin the throttle at
/// [`POOL_GC_BACKLOG_RETRY_SECS`].
pub(super) const POOL_GC_STUCK_PRUNE_PROGRESS_KEY: &str = "last_pool_gc_stuck_prune_made_progress";

/// List and optionally forget consumed `boss/exec_*` bookmarks.
///
/// A `boss/exec_*` bookmark is "consumed" when its tip is reachable from `main`
/// (`bookmarks(glob:"boss/exec_*") & ::main`), or, for squash-merge repos, when
/// GitHub reports its PR merged or closed (see [`squash_bookmark_gc`]). A
/// bookmark in use by a working copy is kept. A bookmark that is *conflicted*
/// has one tip per side, and `jj bookmark forget` drops every side at once, so
/// a name is forgotten only when no side holds unpublished non-empty work: a
/// side that is merged, published to a remote, or an empty commit over such
/// history loses nothing, but a side with unpushed work keeps the whole
/// bookmark (the merged side included) in place. Other bookmark namespaces,
/// and conflicts in them, are never touched here.
///
/// If `do_fetch` is true, runs `jj git fetch` first so `::main` reflects the
/// latest merged PRs. If `dry_run` is true, lists what would be forgotten
/// without acting.
///
/// Returns the names of bookmarks forgotten (or that would be forgotten on
/// dry-run). Errors propagate: the sweep is the only thing that bounds these
/// bookmark sets, so a sweep that cannot decide has to say so loudly rather
/// than report an empty result that reads identically to a clean pool. See
/// the caller in `workspace::release` for how that surfaces.
pub(super) fn gc_workspace_bookmarks(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    workspace_path: &Path,
    do_fetch: bool,
    dry_run: bool,
) -> Result<Vec<String>> {
    sweep_bookmarks(runner, database_path, workspace_path, do_fetch, dry_run, None)
}

/// [`gc_workspace_bookmarks`] that stops making GitHub lookups at `deadline`.
fn sweep_bookmarks(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    workspace_path: &Path,
    do_fetch: bool,
    dry_run: bool,
    deadline: Option<Instant>,
) -> Result<Vec<String>> {
    if do_fetch {
        let fetch = RealCommandRunner::invocation(workspace_path, "jj", &["git", "fetch"]);
        coalesced_fetch(database_path, &fetch, None, || {
            run_jj_network(runner, database_path, &fetch)
        })?;
    }
    if !dry_run {
        pr_head::prune_stale_temp_remotes(runner, database_path, workspace_path);
    }

    let exec_bookmarks = collect_consumed_exec_bookmarks(runner, database_path, workspace_path).map_err(|error| {
        crate::app::errors::CubeError::InvalidArgument(format!(
            "cannot sweep consumed bookmarks in {}: {error}",
            workspace_path.display()
        ))
    })?;
    if !dry_run {
        forget_bookmarks(runner, database_path, workspace_path, &exec_bookmarks)?;
        if !exec_bookmarks.is_empty() {
            audit!(
                database_path,
                "workspace.merged_bookmarks_forgotten",
                workspace_path = workspace_path.display().to_string(),
                bookmarks = exec_bookmarks.join(",")
            );
            eprintln!("cube: merged bookmarks forgotten: {}", exec_bookmarks.join(","));
        }
    }

    // After the merged set, so a GitHub failure cannot hold that back.
    let squashed = squash_bookmark_gc::sweep(runner, database_path, workspace_path, dry_run, deadline)?;
    let mut swept = exec_bookmarks;
    for name in squashed {
        if !swept.contains(&name) {
            swept.push(name);
        }
    }
    Ok(swept)
}

pub(super) fn forget_bookmarks(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    workspace_path: &Path,
    names: &[String],
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let mut args: Vec<&str> = vec!["bookmark", "forget"];
    args.extend(names.iter().map(String::as_str));
    run_jj(
        runner,
        database_path,
        &RealCommandRunner::invocation(workspace_path, "jj", &args),
    )?;
    Ok(())
}

/// Tips of `boss/exec_*` bookmark sides that main does not contain.
const UNMERGED_EXEC_TIPS: &str = r#"bookmarks(glob:"boss/exec_*") ~ ::main"#;

/// Exec bookmark tips a forget must not touch: those in use by a working copy,
/// and unmerged ones whose history holds a non-empty commit that neither main,
/// any remote bookmark, nor any of the `published` commits contains.
pub(super) fn holding_exec_tips(published: &[String]) -> String {
    let published: String = published.iter().map(|sha| format!(" ~ ::present({sha})")).collect();
    let unpublished = format!(
        "({UNMERGED_EXEC_TIPS}) & descendants((::({UNMERGED_EXEC_TIPS}) ~ ::main ~ ::remote_bookmarks(){published}) ~ empty())"
    );
    let in_use = r#"bookmarks(glob:"boss/exec_*") & ((::working_copies() ~ ::main) | working_copies())"#;
    format!("({unpublished}) | ({in_use})")
}

pub(super) fn unpublished_exec_tips() -> String {
    holding_exec_tips(&[])
}

fn collect_consumed_exec_bookmarks(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    workspace_path: &Path,
) -> Result<Vec<String>> {
    let names_of = |revset: &str| -> Result<Vec<String>> {
        let output = run_jj(
            runner,
            database_path,
            &RealCommandRunner::invocation(
                workspace_path,
                "jj",
                &["log", "-r", revset, "--no-graph", "-T", BOOKMARK_NAMES_TEMPLATE],
            ),
        )?;
        Ok(dedup_bookmark_names(&output, |s| s.starts_with("boss/exec_")))
    };
    let consumed = names_of(r#"bookmarks(glob:"boss/exec_*") & ::main"#)?;
    if consumed.is_empty() {
        return Ok(consumed);
    }
    let holding_work = names_of(&unpublished_exec_tips())?;
    Ok(consumed
        .into_iter()
        .filter(|name| !holding_work.contains(name))
        .collect())
}

/// Render bookmark names from a `jj log` template without jj's sync-status
/// markers.
///
/// The bare `bookmarks` keyword decorates a name that is not synced with its
/// remote counterpart (`name*`). Mapping over `.name()` yields the undecorated
/// name, which is both what the filters expect and what `jj bookmark forget`
/// will accept.
pub(super) const BOOKMARK_NAMES_TEMPLATE: &str = r#"bookmarks.map(|b| b.name()).join("\n") ++ "\n""#;

/// Parse [`BOOKMARK_NAMES_TEMPLATE`] output into a de-duplicated list of the
/// names matching `keep`, preserving first-seen order.
fn dedup_bookmark_names(output: &str, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    output
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('@'))
        .filter(|s| keep(s))
        .filter(|s| seen.insert(s.to_string()))
        .map(str::to_string)
        .collect()
}

/// Cheap, read-only check for whether any aged-unhealthy candidate currently
/// exists that `gc_aged_unhealthy_workspaces` would pick up — used to decide
/// whether a completed-but-partial pass should be retried after
/// POOL_GC_BACKLOG_RETRY_SECS instead of waiting a full day.
///
/// The candidate predicate here must mirror `gc_aged_unhealthy_workspaces`'s
/// exactly, including `Quarantined` and its "no `unhealthy_since` means treat
/// as old" allowance. It previously matched only `Dirty`/`Conflicted`, on the
/// reasoning that a quarantined workspace holding unpushed work stayed
/// quarantined forever and would therefore pin the retry interval at 5
/// minutes permanently. Retention now expires — age plus a successful salvage
/// reclaims exactly those rows — so that reasoning no longer holds, and the
/// mismatch had a real cost: with a backlog that is mostly quarantined, a
/// partial 20-second pass stamps completion, this returns `false`, and the
/// next auto GC waits AUTO_GC_INTERVAL_SECS (24h) rather than
/// POOL_GC_BACKLOG_RETRY_SECS (5m). The free pool stays withheld far longer
/// than the 24h retention TTL implies — the "effective free collapses while
/// GC sleeps" failure this whole change exists to fix.
///
/// This deliberately does not distinguish "will succeed" from "will be tried
/// and refused". A candidate whose salvage keeps failing genuinely is
/// outstanding work, and retrying it every POOL_GC_BACKLOG_RETRY_SECS is the
/// correct answer for the rest of the backlog it is sharing a pass with;
/// telling the two apart needs the live probe, which is exactly the cost this
/// check exists to avoid.
pub(super) fn pool_gc_has_aged_unhealthy_backlog(store: &Store, now_epoch_s: i64) -> Result<bool> {
    let max_age_secs = config::load_config().unwrap_or_default().unhealthy_gc.max_age_secs();
    let threshold_epoch_s = now_epoch_s.saturating_sub(max_age_secs);
    let records = store.list_workspaces_filtered(&WorkspaceListFilter::default())?;
    Ok(records
        .into_iter()
        .any(|record| aged_unhealthy_since(&record, threshold_epoch_s).is_some()))
}

/// The shared candidate predicate for the aged-unhealthy passes: `Some(since)`
/// when `record` is a free workspace whose unhealthy clock started at or
/// before `threshold_epoch_s`, `None` when it is not a candidate at all.
///
/// Factored out so `pool_gc_has_aged_unhealthy_backlog` (which decides *when*
/// the next pass runs) and `gc_aged_unhealthy_workspaces` (which does the
/// work) cannot drift apart again.
fn aged_unhealthy_since(record: &WorkspaceRecord, threshold_epoch_s: i64) -> Option<i64> {
    if record.state == WorkspaceState::Leased {
        return None;
    }
    if !matches!(
        record.health_status,
        Some(WorkspaceHealth::Dirty) | Some(WorkspaceHealth::Conflicted) | Some(WorkspaceHealth::Quarantined)
    ) {
        return None;
    }
    // A quarantined row written before the timestamp was stamped on that path
    // has no age to compare; treat it as old rather than stranding it forever
    // — the reuse probe is what actually decides whether it is safe to touch.
    // Dirty/conflicted rows keep the strict behaviour.
    let unhealthy_since = match (
        record.unhealthy_since_epoch_s,
        record.health_status == Some(WorkspaceHealth::Quarantined),
    ) {
        (Some(since), _) => since,
        (None, true) => 0,
        (None, false) => return None,
    };
    (unhealthy_since <= threshold_epoch_s).then_some(unhealthy_since)
}

/// Trigger a pool GC pass, throttled so it does not run on every lease.
///
/// Two metadata keys guard the trigger:
/// - `last_pool_gc_at` (POOL_GC_LAST_AT_KEY): stamped on completion; gates
///   the throttle (AUTO_GC_INTERVAL_SECS normally, POOL_GC_BACKLOG_RETRY_SECS
///   when a backlog of aged-unhealthy workspaces is known to remain).
/// - `last_pool_gc_started_at` (POOL_GC_STARTED_AT_KEY): stamped here before
///   the pass runs, to prevent two overlapping `cube workspace lease`
///   invocations from both running a pass at once.
///
/// The pass itself runs synchronously on this call — not on a detached
/// `std::thread::spawn` — because `cube workspace lease` is a short-lived CLI
/// process that used to exit (killing the thread) before the pass could ever
/// finish. It is bounded by POOL_GC_TIME_BUDGET so a large backlog cannot
/// stall lease dispatch, and wrapped in `catch_unwind` so a panic inside it
/// cannot leave `last_pool_gc_started_at` permanently ahead of
/// `last_pool_gc_at`.
pub(super) fn maybe_trigger_pool_gc(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &mut Store,
    database_path: Option<&Path>,
    now_epoch_s: i64,
) -> Result<()> {
    maybe_trigger_pool_gc_with_spawner(
        runner,
        process_table,
        store,
        database_path,
        now_epoch_s,
        &crate::app::periodic_cleanup::spawn,
    )
}

pub(super) fn maybe_trigger_pool_gc_with_spawner(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &mut Store,
    database_path: Option<&Path>,
    now_epoch_s: i64,
    spawn_cleanup: &dyn Fn(Option<&Path>) -> std::io::Result<()>,
) -> Result<()> {
    // Skip if a pass is already in progress (started within the safety-net timeout).
    let last_started = store.get_pool_metadata_i(POOL_GC_STARTED_AT_KEY)?;
    if last_started.is_some_and(|t| (now_epoch_s - t) < POOL_GC_IN_PROGRESS_TIMEOUT_SECS) {
        return Ok(());
    }
    // Skip if a pass completed recently — how recently depends on whether
    // there is known backlog left over from a prior bounded pass.
    if let Some(last_completed) = store.get_pool_metadata_i(POOL_GC_LAST_AT_KEY)? {
        // A free-workspace surplus counts as backlog for the same reason an
        // aged-unhealthy one does: trimming needs a `jj git fetch` per
        // candidate, so a repo well over its mark will not drain inside one
        // 20s pass, and without this the next attempt would be a full day away
        // with the surplus sitting on disk in the meantime. But only a surplus
        // the trim can actually act on counts — see
        // POOL_GC_TRIM_PROGRESS_KEY for the steady state this rules out.
        // Every check here is DB-only.
        let trim_made_progress = store.get_pool_metadata_i(POOL_GC_TRIM_PROGRESS_KEY)?.unwrap_or(1) != 0;
        // Low free space (or a cleanup waiting on retry) is backlog too — the
        // volume cannot wait a day — but, like the surplus, only while the last
        // cleanup pass demonstrated it could act.
        let cleanup_made_progress = store.get_pool_metadata_i(POOL_GC_CLEANUP_PROGRESS_KEY)?.unwrap_or(1) != 0;
        // Stuck-prune candidates are backlog too: the 6h probe-fail window is
        // useless if the next pass is a day away, and the prune itself lives
        // in the detached periodic-cleanup process this pass launches.
        let stuck_prune_made_progress = store
            .get_pool_metadata_i(POOL_GC_STUCK_PRUNE_PROGRESS_KEY)?
            .unwrap_or(1)
            != 0;
        let has_backlog = pool_gc_has_aged_unhealthy_backlog(store, now_epoch_s).unwrap_or(true)
            || (stuck_prune_made_progress && has_stuck_prune_candidates(store, now_epoch_s))
            || (trim_made_progress && has_free_workspace_surplus(store))
            || (cleanup_made_progress && (any_volume_below_low_water(store) || any_cleanup_awaiting_retry(store)));
        let interval = if has_backlog {
            POOL_GC_BACKLOG_RETRY_SECS
        } else {
            AUTO_GC_INTERVAL_SECS
        };
        let store_upkeep_due = crate::app::store_gc_quiet::store_gc_enabled()
            && store.list_repos()?.iter().any(|repo| {
                // Same filter as the spawn loop below: a missing source is
                // never stamped, so counting it here would re-run the full
                // pass on every lease.
                crate::app::repo_source::eligible_for_store_upkeep(repo)
                    && store
                        .get_pool_metadata_i(&crate::app::store_gc::store_gc_last_at_key(&repo.repo))
                        .ok()
                        .flatten()
                        .is_some()
                    && store_gc_due(store, &repo.repo, now_epoch_s)
            });
        if (now_epoch_s - last_completed) < interval && !store_upkeep_due {
            return Ok(());
        }
    }

    store.set_pool_metadata_i(POOL_GC_STARTED_AT_KEY, now_epoch_s)?;
    let db_path_owned = database_path.map(Path::to_path_buf);
    let deadline = Instant::now() + POOL_GC_TIME_BUDGET;
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_pool_gc_background(runner, process_table, db_path_owned, deadline, spawn_cleanup);
    })) {
        eprintln!("cube: auto gc: pass panicked: {panic:?}");
    }
    // Always stamp completion here — whether the pass above finished all its
    // work, stopped early at the deadline, or panicked — so a broken pass can
    // never leave `last_pool_gc_started_at` stuck ahead of `last_pool_gc_at`.
    let _ = store
        .set_pool_metadata_i(POOL_GC_LAST_AT_KEY, now_epoch_s)
        .map_err(|e| eprintln!("cube: auto gc: failed to stamp completion: {e}"));
    Ok(())
}

/// Every subprocess of the pass, including the detached store-upkeep
/// child, goes through `runner`: the pass must never build its own real
/// runner, or a test that leases on a fresh database would start real
/// processes (see `store_gc` for the one that fork-bombed a dev Mac).
fn run_pool_gc_background(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    database_path: Option<std::path::PathBuf>,
    deadline: Instant,
    spawn_cleanup: &dyn Fn(Option<&Path>) -> std::io::Result<()>,
) {
    let store = match database_path.as_deref() {
        Some(p) => Store::open_at(p),
        None => Store::open_default(),
    };
    let Ok(store) = store else {
        eprintln!("cube: auto gc: failed to open store");
        return;
    };

    // Ahead of every budgeted pass so a backlog cannot starve it: it only
    // lists each source `.jj` unless there is something to remove.
    for repo in store.list_repos().unwrap_or_default() {
        if let Some(source) = &repo.source {
            rewrite_scratch::remove_abandoned(&repo.repo, source, database_path.as_deref(), SystemTime::now());
        }
    }

    // Compaction goes first: it is the pass that actually returns the disk
    // (uncleaned build-artifact trees were 82% of the entire workspaces tree
    // when the pool filled a 1.8 TiB volume, against ~600 MB for a checkout)
    // and it is the cheapest one here — one local jj read plus an unlink per
    // workspace, no network at all. Going last would let a large dirty or
    // unreachable-remote backlog starve it indefinitely behind their `jj git
    // fetch` calls. The passes below reclaim no bytes themselves: the
    // aged-unhealthy recycler resets working copies, and the trim is the
    // secondary mechanism.
    //
    // It gets half the budget, not all of it. The deadline is only consulted
    // between workspaces, and unlinking a 20 GiB `target/` is tens of seconds
    // of syscalls that cannot be interrupted partway, so a single large tree
    // handed the whole budget would skip every pass below wholesale — starving
    // the recycler that salvages workspaces holding work, which is what makes
    // them eligible for the trim in the first place.
    let compaction_deadline = deadline.checked_sub(POOL_GC_TIME_BUDGET / 2).unwrap_or(deadline);
    if let Ok(now) = current_epoch_s() {
        let compacted = compact_free_workspaces(
            runner,
            &store,
            database_path.as_deref(),
            None,
            now,
            false,
            Some(compaction_deadline),
        );
        if !compacted.is_empty() {
            eprintln!(
                "cube: auto gc: compacted {} workspace(s), {} build-artifact dir(s), reclaiming {}",
                compacted.workspaces_compacted,
                compacted.dirs_removed,
                human_bytes(compacted.available_delta_bytes),
            );
        }
    }

    // Launch background op-log catch-up for idle free workspaces if due, in an
    // independent low-priority process so this bounded GC pass never waits on
    // multi-thousand-operation walks.
    if let Ok(now) = current_epoch_s()
        && let Err(error) = crate::app::idle_catchup::maybe_trigger(&store, database_path.as_deref(), now)
    {
        eprintln!("cube: auto gc: cannot check idle workspace catch-up trigger: {error}");
    }

    // Repo commands have their own timeout and can take minutes. Launch them
    // independently so lease dispatch never waits for shutdown or removal.
    // Stuck prune shares this process: it must not run on the lease path.
    let now_for_stuck = current_epoch_s().unwrap_or(0);
    let needs_cleanup = any_volume_below_low_water(&store) || any_cleanup_awaiting_retry(&store);
    let needs_stuck_prune = has_stuck_prune_candidates(&store, now_for_stuck);
    if (needs_cleanup || needs_stuck_prune)
        && let Err(error) = spawn_cleanup(database_path.as_deref())
    {
        eprintln!("cube: auto gc: cannot launch workspace cleanup: {error}");
    }
    if !needs_stuck_prune {
        let _ = store
            .set_pool_metadata_i(POOL_GC_STUCK_PRUNE_PROGRESS_KEY, 1)
            .map_err(|e| eprintln!("cube: auto gc: failed to record the stuck-prune outcome: {e}"));
    }
    if !needs_cleanup {
        // A healthy pass resets the signal so future pressure gets a chance.
        let _ = store
            .set_pool_metadata_i(POOL_GC_CLEANUP_PROGRESS_KEY, 1)
            .map_err(|e| eprintln!("cube: auto gc: failed to record the cleanup outcome: {e}"));
    }

    if Instant::now() >= deadline {
        eprintln!("cube: auto gc: time budget exhausted after compaction, deferring the rest to the next pass");
        return;
    }

    // Local jj commands only (no network): salvage and forget stale registrations,
    // stopping with a quarter of the pass budget left for the passes below.
    let forgotten = reconcile_jj_registrations(
        runner,
        &store,
        database_path.as_deref(),
        Some(deadline.checked_sub(POOL_GC_TIME_BUDGET / 4).unwrap_or(deadline)),
    );
    if forgotten > 0 {
        eprintln!("cube: auto gc: forgot {forgotten} stale jj workspace registration(s)");
    }

    // The aged-unhealthy recycler runs next: it salvages and resets workspaces
    // stuck dirty, which is what makes them eligible for the trim below on a
    // later pass. Bounded by `deadline` itself, so a large backlog cannot
    // consume more than its share.
    let gc_config = config::load_config().unwrap_or_default().unhealthy_gc;
    let max_age_secs = gc_config.max_age_secs();
    if let Ok(now) = current_epoch_s() {
        gc_aged_unhealthy_workspaces(
            runner,
            process_table,
            &store,
            database_path.as_deref(),
            now,
            max_age_secs,
            Some(deadline),
        );
    }

    if Instant::now() >= deadline {
        eprintln!(
            "cube: auto gc: time budget exhausted after aged-unhealthy pass, deferring reconcile/log/bookmark gc"
        );
        return;
    }

    // Reconcile stale health cache: re-check dirty/conflicted workspaces
    // against their on-disk state and promote any that have recovered to
    // clean. Runs after the aged-unhealthy pass (which already reset whatever
    // it could) and is itself bounded by the same deadline so it cannot eat
    // into the remaining budget meant for the log/bookmark sweep below.
    let health_report = reconcile_free_workspace_health(
        runner,
        &store,
        database_path.as_deref(),
        None,
        None,
        false,
        Some(deadline),
    );
    if !health_report.promoted_to_clean.is_empty() {
        eprintln!(
            "cube: auto gc: promoted {} workspace(s) from dirty/conflicted to clean",
            health_report.promoted_to_clean.len(),
        );
    }

    if Instant::now() >= deadline {
        eprintln!("cube: auto gc: time budget exhausted after reconcile pass, deferring log/bookmark gc");
        return;
    }

    // Trim surplus free workspaces down to each repo's high-water mark. This
    // is the secondary reclamation mechanism and deliberately runs late: it
    // costs a `jj git fetch` per candidate, and it wants the state the two
    // passes above have just corrected — the aged-unhealthy recycler resets
    // stuck-dirty workspaces (making them provably empty of work, hence
    // eligible here) and reconcile has just relabelled whatever recovered.
    if let Ok(now) = current_epoch_s() {
        let trimmed = trim_free_workspaces_to_mark(
            runner,
            process_table,
            &store,
            database_path.as_deref(),
            now,
            Some(deadline),
        );
        if trimmed.workspaces_removed > 0 {
            eprintln!(
                "cube: auto gc: removed {} surplus free workspace(s), reclaiming {}",
                trimmed.workspaces_removed,
                human_bytes(trimmed.available_delta_bytes),
            );
        }
        // Record whether this trim could act, so the throttle knows whether a
        // surviving surplus is worth retrying for in minutes or is simply the
        // steady state (see POOL_GC_TRIM_PROGRESS_KEY). Running out of budget
        // counts as progress: the pass stopped with candidates unexamined, so
        // it has not shown that it cannot act.
        let made_progress = trimmed.workspaces_removed > 0 || Instant::now() >= deadline;
        let _ = store
            .set_pool_metadata_i(POOL_GC_TRIM_PROGRESS_KEY, i64::from(made_progress))
            .map_err(|e| eprintln!("cube: auto gc: failed to record the trim outcome: {e}"));
    }

    if Instant::now() >= deadline {
        eprintln!("cube: auto gc: time budget exhausted after the pool trim, deferring log/bookmark gc");
        return;
    }

    gc_stale_workspace_logs(&store);

    // Salvage records are themselves retained, not kept forever — the failure
    // mode this whole change is about does not get to reappear one level up.
    if let Ok(now) = current_epoch_s() {
        let removed = gc_aged_salvage_records(database_path.as_deref(), now);
        if removed > 0 {
            eprintln!("cube: auto gc: removed {removed} salvage record(s) past their retention window");
        }
    }

    // Shared-store upkeep, once a day per repo, in a detached `cube repo gc`
    // process: abandoning old operations is quick, but the collection that
    // follows deletes one file per abandoned operation and view and cannot
    // be bounded by this pass's budget (the first run on a neglected store
    // is minutes of unlinks). The stamp is written before the child starts,
    // so a slow child is never doubled by the next lease, and the child
    // itself takes the repo's store-gc lock.
    if let (Ok(now), Ok(repos)) = (current_epoch_s(), store.list_repos()) {
        // Each child starts a little after the one before it, so the passes
        // do not all reach the host-wide gate at the same instant.
        if crate::app::store_gc_quiet::store_gc_enabled() {
            let stagger = crate::app::store_gc_quiet::STAGGER_SECS;
            let mut delay = 0;
            // A repo whose source store is missing has nothing to maintain; it is
            // reported as "repo source missing", not as a failed upkeep run.
            for record in repos
                .iter()
                .filter(|r| crate::app::repo_source::eligible_for_store_upkeep(r))
            {
                if store_gc_due(&store, &record.repo, now) {
                    spawn_detached_store_gc(runner, &store, database_path.as_deref(), &record.repo, now, delay);
                    delay += stagger;
                }
            }
        }
    }

    // Sweep consumed bookmarks once per shared store: bookmarks belong to the
    // store, so one fetch and one sweep cover every workspace on it. A broken
    // or unreachable remote times out after network_cmd_timeout() and is not
    // retried from a sibling. Bounded by the same deadline as the passes above.
    let records = match store.list_workspaces_filtered(&WorkspaceListFilter::default()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cube: auto gc: failed to list workspaces: {e}");
            return;
        }
    };
    let mut swept_stores = HashSet::new();
    let mut budget_exhausted = false;
    for record in &records {
        if record.state == WorkspaceState::Leased {
            continue;
        }
        if !workspace_path_exists(record) {
            continue;
        }
        let key = store_key(&record.workspace_path);
        if swept_stores.contains(&key) {
            continue;
        }
        if Instant::now() >= deadline {
            budget_exhausted = true;
            break;
        }
        let path = sweep_path(&store, record, &key);
        swept_stores.insert(key);
        // As on the release path, a failure here is reported as an error
        // rather than absorbed: this sweep is the only thing that prunes
        // either bookmark namespace, so a silent failure is unbounded growth
        // with no signal.
        if let Err(e) = sweep_bookmarks(runner, database_path.as_deref(), &path, true, false, Some(deadline)) {
            eprintln!("cube: auto gc: error: bookmark gc for {} failed: {e}", path.display());
        }
    }
    if budget_exhausted {
        eprintln!("cube: auto gc: time budget exhausted, deferred remaining bookmark gc to next pass");
    }
}

/// Identifies the jj store behind a workspace, so siblings are swept once.
pub(super) fn store_key(workspace_path: &Path) -> PathBuf {
    crate::lock::workspace_repo_dir(workspace_path).unwrap_or_else(|| workspace_path.to_path_buf())
}

/// Where to run a store's sweep from: the repo's source checkout when it is on
/// the same store as `record`, else `record`'s workspace.
pub(super) fn sweep_path(store: &Store, record: &WorkspaceRecord, key: &Path) -> PathBuf {
    store
        .get_repo(&record.repo)
        .ok()
        .flatten()
        .and_then(|repo| repo.source)
        .filter(|source| store_key(source) == key)
        .unwrap_or_else(|| record.workspace_path.clone())
}

/// How many quarantined workspaces one lease call will probe before giving up
/// and provisioning a fresh one instead.
///
/// Each probe costs a `jj git fetch` plus one or two `jj log`s against a
/// workspace we may not end up using, and the whole scan runs under the
/// per-repo lock, so it is bounded rather than sweeping the entire quarantine
/// set. A truncated scan is recorded in `workspace.quarantine_reclaim_scan`
/// (`scanned` vs `available`), never dropped silently — the next lease that
/// would otherwise mint picks up where this one stopped.
const QUARANTINE_RECLAIM_MAX_PROBES: usize = 4;

/// Try to return a quarantined workspace to the pool instead of minting a new
/// one, and hand back its id if that succeeds.
///
/// Quarantine is set by the dirty-reclaim guard when it refuses a destructive
/// reset. Before this existed, that marker was permanent: no GC pass cleared
/// it and the only escape was an operator running `cube workspace
/// force-release`, so every refusal permanently removed a workspace from the
/// pool. Reclaim is *verified*, never blind — the guard's own probe is re-run
/// and the quarantine is cleared only when `@` holds nothing that would be
/// left behind (it is empty, or a remote already has it). A workspace whose
/// `@` still holds an unpushed working copy stays quarantined, which is the
/// whole point of the marker.
///
/// Never fails a lease: any probe error skips that workspace and the caller
/// falls through to provisioning.
pub(super) fn reclaim_quarantined_workspace(
    runner: &dyn CommandRunner,
    store: &Store,
    database_path: Option<&Path>,
    repo: &str,
    main_branch: &str,
    exclude: &[String],
    deadline: Option<Instant>,
) -> Result<Option<String>> {
    let quarantined = store.list_workspaces_filtered(&WorkspaceListFilter {
        repo: Some(repo),
        effective_state: Some(EffectiveState::FreeQuarantined),
        // Retention reserves a row with the cleanup mark and then drops the
        // repo lock; a reserved row is being reaped or reset right now, so a
        // probe (a fetch plus status read) must not run in its working copy
        // or clear its quarantine.
        exclude_cleanup_marked: true,
        ..Default::default()
    })?;

    let available: Vec<&WorkspaceRecord> = quarantined
        .iter()
        .filter(|record| !exclude.contains(&record.workspace_id) && workspace_path_exists(record))
        .collect();

    let mut scanned = 0usize;
    let mut reclaimed: Option<String> = None;
    let mut timed_out = false;
    for record in available.iter().take(QUARANTINE_RECLAIM_MAX_PROBES) {
        // Probe count alone does not bound cost: each probe includes a
        // `jj git fetch`, so on a slow remote four of them can outlast the
        // caller's whole lease timeout. Stop at the deadline and let the
        // caller provision instead — same trade as the health scan.
        if deadline.is_some_and(|d| Instant::now() >= d) {
            timed_out = true;
            break;
        }
        scanned += 1;
        let status = match probe_workspace_reuse(runner, database_path, &record.workspace_path, main_branch, deadline) {
            Ok(status) => status,
            Err(error) if jj::is_time_budget_error(&error) => {
                // Ran out of time to evaluate this candidate, not a failed
                // evaluation — distinguished from a genuine probe error below
                // so the audit trail doesn't read as a health verdict nobody
                // actually reached.
                eprintln!(
                    "cube: quarantine reclaim: {}: time budget exhausted, leaving quarantined (not evaluated): {error}",
                    record.workspace_id,
                );
                audit!(
                    database_path,
                    "workspace.quarantine_reclaim_budget_exhausted",
                    repo = repo,
                    workspace_id = record.workspace_id,
                    error = error.to_string(),
                );
                continue;
            }
            Err(error) => {
                eprintln!(
                    "cube: quarantine reclaim: {}: probe failed, leaving quarantined: {error}",
                    record.workspace_id,
                );
                audit!(
                    database_path,
                    "workspace.quarantine_reclaim_error",
                    repo = repo,
                    workspace_id = record.workspace_id,
                    error = error.to_string(),
                );
                continue;
            }
        };

        if !status.is_reusable() {
            audit!(
                database_path,
                "workspace.quarantine_reclaim_refused",
                repo = repo,
                workspace_id = record.workspace_id,
                head_change_id = status.head_change_id(),
                head_is_empty = status.head_is_empty(),
                head_parent_bookmarks = status.head_parent_bookmarks(),
                unpushed_commits = status.unpushed_summary(),
            );
            continue;
        }

        if !store.clear_workspace_quarantine(repo, &record.workspace_id)? {
            // Claimed or re-marked between the list and here; leave it be.
            continue;
        }
        audit!(
            database_path,
            "workspace.quarantine_cleared",
            repo = repo,
            workspace_id = record.workspace_id,
            source = "lease_reclaim",
            reuse_reason = status.reuse_reason(),
            head_change_id = status.head_change_id(),
            head_parent_bookmarks = status.head_parent_bookmarks(),
        );
        reclaimed = Some(record.workspace_id.clone());
        break;
    }

    audit!(
        database_path,
        "workspace.quarantine_reclaim_scan",
        repo = repo,
        available = available.len(),
        scanned = scanned,
        truncated = available.len() > scanned,
        timed_out = timed_out,
        reclaimed = reclaimed.as_deref(),
    );

    Ok(reclaimed)
}

/// Operator-facing reason when retention refuses to recycle a workspace
/// because occupancy could not be cleared. `WorkspaceBusy` /
/// `WorkspaceUnverified` Display text talks about removing a directory;
/// retention leaves the workspace in place, so the mapped text must not.
fn retention_refusal_reason(error: &crate::app::errors::CubeError) -> String {
    match error {
        crate::app::errors::CubeError::WorkspaceBusy { processes, .. } => {
            format!("occupants survived SIGKILL: {processes}")
        }
        crate::app::errors::CubeError::WorkspaceUnverified { error, .. } => {
            format!("could not verify: {error}")
        }
        other => other.to_string(),
    }
}

/// During pool GC, reclaim any non-leased free workspace that has been
/// continuously `dirty`, `conflicted` or `quarantined` for longer than
/// `max_age_secs` — the retention TTL. Returns the number of workspaces
/// successfully recycled.
///
/// ## Retention is bounded, and expiry is not destructive
///
/// A workspace released with unpushed work is withheld from the pool so the
/// work stays reachable. That protection had no clock: nothing ever decided
/// the work was no longer wanted, so "preserved" meant "forever", and the pool
/// filled with permanently ineligible entries that every lease still paid to
/// consider. This function is the clock.
///
/// Expiring retention must never mean losing work, so every candidate is
/// probed before it is touched, and one that still holds work no remote has is
/// **salvaged to a durable record first** (see [`crate::app`]'s salvage
/// module: manifest, per-commit git-format patches, outside the workspace and
/// outside the jj store). Only a successful salvage licenses the reset. A
/// salvage that fails leaves the workspace retained and tries again next pass
/// — a stuck workspace is a far smaller problem than a lost afternoon.
///
/// `quarantined` rows reach the same place by the same route. They exist
/// because the dirty-reclaim guard refused a reset, so age alone was never
/// enough to clear them; now age plus a successful salvage is. Age still gates
/// the attempt either way, giving an operator a window to inspect a fresh
/// quarantine before cube touches it.
///
/// `deadline`, when set, is checked before starting work on each candidate;
/// once passed, remaining candidates are left for the next pass rather than
/// starting new (potentially slow, network-bound) reset work. Pass `None`
/// for an unbounded run — used by the explicit, operator-invoked `cube
/// workspace gc` verb, which isn't on the lease dispatch hot path.
pub(super) fn gc_aged_unhealthy_workspaces(
    runner: &dyn CommandRunner,
    process_table: &dyn WorkspaceProcessTable,
    store: &Store,
    database_path: Option<&Path>,
    now_epoch_s: i64,
    max_age_secs: i64,
    deadline: Option<Instant>,
) -> usize {
    let records = match store.list_workspaces_filtered(&WorkspaceListFilter::default()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cube: unhealthy gc: failed to list workspaces: {e}");
            return 0;
        }
    };

    let threshold_epoch_s = now_epoch_s.saturating_sub(max_age_secs);
    let mut recycled: usize = 0;

    for record in records {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            eprintln!("cube: unhealthy gc: time budget exhausted, deferring remaining candidates to next pass");
            break;
        }
        let Some(unhealthy_since) = aged_unhealthy_since(&record, threshold_epoch_s) else {
            continue;
        };
        let is_quarantined = record.health_status == Some(WorkspaceHealth::Quarantined);
        if !workspace_path_exists(&record) {
            continue;
        }

        // Serialize retention attempts separately; lease/release only wait for
        // the short registry reservation, never for fetch, salvage or reset.
        let Ok(lock_path) = crate::app::util::repo_lock_path(&record.repo, database_path) else {
            continue;
        };
        let retention_path = lock_path.with_extension(format!("{}.retention.lock", record.workspace_id));
        let Ok(Some(_retention_lock)) = crate::lock::RepoLock::try_acquire(&retention_path) else {
            continue;
        };
        {
            let lease_lock = if deadline.is_some() {
                crate::lock::RepoLock::try_acquire(&lock_path)
            } else {
                crate::lock::RepoLock::acquire(&lock_path).map(Some)
            };
            let Ok(Some(_lock)) = lease_lock else { continue };
            if deadline.is_some_and(|d| d.saturating_duration_since(Instant::now()) < Duration::from_secs(4)) {
                break;
            }
            if !store
                .begin_retention_cleanup(&record.repo, &record.workspace_id, now_epoch_s)
                .unwrap_or(false)
            {
                continue;
            }
        }
        let _reservation = RetentionReservation {
            store,
            record: &record,
            started: now_epoch_s,
        };

        let main_branch = match store.get_repo(&record.repo).ok().flatten() {
            Some(r) => r.main_branch,
            None => {
                eprintln!(
                    "cube: unhealthy gc: {}: repo {} not found, skipping",
                    record.workspace_id, record.repo,
                );
                continue;
            }
        };

        let prior_health = record.health_status.map(|h| h.as_str()).unwrap_or("unknown");
        let age_secs = now_epoch_s.saturating_sub(unhealthy_since);

        // Resetting rewrites the working copy, so nothing may still be running
        // in it. Whatever the prior holder left behind is reaped first (the
        // lease is long gone); if anything survives or the table cannot be
        // read, the workspace stays retained, quarantine included, and the
        // next pass tries again.
        let reaped =
            ensure_no_live_processes_or(process_table, &record.workspace_id, &record.workspace_path, |refused| {
                audit_sweep(database_path, &record.repo, &record.workspace_id, "retention", refused);
            });
        match reaped {
            Ok(sweep) => audit_sweep(database_path, &record.repo, &record.workspace_id, "retention", &sweep),
            Err(error) => {
                let reason = retention_refusal_reason(&error);
                eprintln!(
                    "cube: retention: {}: leaving retained, processes not cleared: {reason}",
                    record.workspace_id,
                );
                continue;
            }
        }

        // Look before touching anything. The probe fetches first, so the
        // "does any remote already have this?" verdict is current rather than
        // a stale local view — the same reason the release-time guard fetches.
        //
        // `deadline` is threaded all the way into the subprocess timeouts, not
        // merely consulted before the candidate is picked: the fetch inside
        // this probe is 120s per attempt with two retries behind it, so one
        // slow remote could otherwise hold a lease for several minutes and
        // blow both this pass's 20s budget and the engine's 90s lease timeout.
        let (status, salvaged_to) =
            match probe_and_salvage(runner, database_path, &record, &main_branch, now_epoch_s, deadline) {
                Ok(ProbedAndSalvaged { status, salvaged_to }) => (status, salvaged_to),
                Err(ProbeSalvageError::Probe(e)) if jj::is_time_budget_error(&e) => {
                    // Deferral, not a health verdict: this candidate was never
                    // actually evaluated, so it must not be reported the same way
                    // as a genuine probe failure below.
                    eprintln!(
                        "cube: retention: {}: time budget exhausted, leaving retained (not evaluated): {e}",
                        record.workspace_id,
                    );
                    audit!(
                        database_path,
                        "workspace.retention_budget_exhausted",
                        repo = record.repo,
                        workspace_id = record.workspace_id,
                        prior_health = prior_health,
                        age_secs = age_secs,
                        error = e.to_string(),
                    );
                    continue;
                }
                Err(ProbeSalvageError::Probe(e)) => {
                    eprintln!(
                        "cube: retention: {}: reuse probe failed, leaving retained: {e}",
                        record.workspace_id,
                    );
                    audit!(
                        database_path,
                        "workspace.retention_probe_error",
                        repo = record.repo,
                        workspace_id = record.workspace_id,
                        prior_health = prior_health,
                        age_secs = age_secs,
                        error = e.to_string(),
                    );
                    continue;
                }
                // A failed salvage is a hard stop for this workspace: the whole
                // basis for bounding retention is that expiry cannot lose work.
                // "Failed" includes any capture that cannot be proven complete —
                // see `salvage_workspace`.
                Err(ProbeSalvageError::Salvage { status, error: e }) => {
                    eprintln!(
                        "cube: retention: {}: salvage failed, leaving retained rather than \
                     reclaiming: {e}",
                        record.workspace_id,
                    );
                    audit!(
                        database_path,
                        "workspace.retention_salvage_failed",
                        repo = record.repo,
                        workspace_id = record.workspace_id,
                        prior_health = prior_health,
                        age_secs = age_secs,
                        head_change_id = status.head_change_id(),
                        unpushed_commits = status.unpushed_summary(),
                        error = e.to_string(),
                    );
                    continue;
                }
            };
        if let Some(path) = &salvaged_to {
            let path_str = path.display().to_string();
            eprintln!(
                "cube: retention: {} held unpushed work; salvaged to {path_str} before reclaiming",
                record.workspace_id,
            );
            audit!(
                database_path,
                "workspace.retention_salvaged",
                repo = record.repo,
                workspace_id = record.workspace_id,
                prior_health = prior_health,
                prior_holder = attributed_holder(&record),
                prior_task = attributed_task(&record),
                age_secs = age_secs,
                head_change_id = status.head_change_id(),
                unpushed_commits = status.unpushed_summary(),
                salvage_path = path_str,
            );
        }
        if salvaged_to.is_none() && is_quarantined {
            audit!(
                database_path,
                "workspace.quarantine_cleared",
                repo = record.repo,
                workspace_id = record.workspace_id,
                source = "unhealthy_gc",
                reuse_reason = status.reuse_reason(),
                head_change_id = status.head_change_id(),
                head_parent_bookmarks = status.head_parent_bookmarks(),
                age_secs = age_secs,
            );
        }

        // `probe_workspace_reuse` already fetched, so finish the reset from
        // there rather than paying a second network round trip per workspace
        // in a time-budgeted pass. Bounded by the same deadline as everything
        // else in this candidate's turn.
        if let Err(e) = reset_workspace_after_fetch_within(
            runner,
            database_path,
            &record.workspace_path,
            &main_branch,
            None,
            deadline,
        ) {
            eprintln!("cube: retention: {}: reset failed: {e}", record.workspace_id,);
            // The reclaim this salvage was taken for did not happen, so the
            // live workspace is still the source of truth and still retained.
            // Drop the copy: keeping it would have the next pass write a
            // second one, and repeated reset failures would multiply full
            // copies of the same stack until the salvage TTL.
            if let Some(path) = &salvaged_to {
                discard_salvage_record(path);
                audit!(
                    database_path,
                    "workspace.retention_salvage_discarded",
                    repo = record.repo,
                    workspace_id = record.workspace_id,
                    salvage_path = path.display().to_string(),
                    reason = "reset_failed",
                    error = e.to_string(),
                );
            }
            continue;
        }

        match store.gc_clear_workspace_unhealthy_state(&record.repo, &record.workspace_id) {
            Ok(true) => {}
            Ok(false) => {
                eprintln!(
                    "cube: unhealthy gc: {}: claimed between reset and store update",
                    record.workspace_id,
                );
                continue;
            }
            Err(e) => {
                eprintln!(
                    "cube: unhealthy gc: {}: failed to clear store state: {e}",
                    record.workspace_id,
                );
                continue;
            }
        }

        let salvaged_to = salvaged_to.map(|p| p.display().to_string());
        audit!(
            database_path,
            "workspace.unhealthy_gc_reset",
            workspace_id = record.workspace_id,
            repo = record.repo,
            prior_health = prior_health,
            prior_holder = attributed_holder(&record),
            prior_task = attributed_task(&record),
            prior_release_reason = record.last_release_reason.as_deref(),
            unhealthy_since_epoch_s = unhealthy_since,
            age_secs = age_secs,
            max_age_secs = max_age_secs,
            salvage_path = salvaged_to.as_deref(),
        );

        eprintln!(
            "cube: retention: reclaimed {} (retained {} for {}s, TTL {}s{})",
            record.workspace_id,
            prior_health,
            age_secs,
            max_age_secs,
            salvaged_to
                .as_deref()
                .map(|p| format!("; salvaged to {p}"))
                .unwrap_or_default(),
        );
        recycled += 1;
    }
    recycled
}

fn gc_stale_workspace_logs(store: &Store) {
    let data_dir = match paths::data_dir() {
        Ok(d) => d,
        Err(_) => return,
    };
    let logs_dir = paths::workspace_logs_dir_in(&data_dir);
    if !logs_dir.exists() {
        return;
    }
    let entries = match fs::read_dir(&logs_dir) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("cube: workspace logs gc: failed to read {}: {e}", logs_dir.display());
            return;
        }
    };
    let active_workspaces = match store.list_workspaces_filtered(&WorkspaceListFilter::default()) {
        Ok(w) => w
            .iter()
            .map(|r| r.workspace_id.clone())
            .collect::<std::collections::HashSet<_>>(),
        Err(e) => {
            eprintln!("cube: workspace logs gc: failed to list workspaces: {e}");
            return;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let workspace_id = match path.file_name().and_then(|n| n.to_str()) {
            Some(id) => id.to_string(),
            None => continue,
        };
        if !active_workspaces.contains(&workspace_id)
            && let Err(e) = fs::remove_dir_all(&path)
        {
            eprintln!("cube: workspace logs gc: failed to remove {}: {e}", path.display());
        }
    }
}

// Release only this attempt's reservation on every success, refusal and error.
struct RetentionReservation<'a> {
    store: &'a Store,
    record: &'a crate::metadata::WorkspaceRecord,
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
            eprintln!("cube: retention: failed to release reservation: {error}");
        }
    }
}

#[cfg(test)]
mod retention_refusal_reason_tests {
    use super::retention_refusal_reason;
    use crate::app::errors::CubeError;
    use std::path::PathBuf;

    #[test]
    fn busy_lists_pids_and_does_not_say_remove() {
        let reason = retention_refusal_reason(&CubeError::WorkspaceBusy {
            path: PathBuf::from("/tmp/ws"),
            processes: "1234 (sleep)".into(),
        });
        assert!(
            reason.contains("1234 (sleep)") && reason.contains("occupants survived SIGKILL"),
            "{reason}"
        );
        assert!(!reason.contains("remove"), "{reason}");
    }

    #[test]
    fn unverified_lists_the_error_and_does_not_say_remove() {
        let reason = retention_refusal_reason(&CubeError::WorkspaceUnverified {
            path: PathBuf::from("/tmp/ws"),
            error: "lsof failed".into(),
        });
        assert!(
            reason.contains("lsof failed") && reason.contains("could not verify"),
            "{reason}"
        );
        assert!(!reason.contains("remove"), "{reason}");
    }
}
