//! Task runtime projection, board-pass instrumentation, and retry timing.

use std::collections::HashMap;

use super::{
    query_last_non_abandoned_execution_for_work_item, query_latest_execution_for_work_item, query_latest_run,
    query_live_execution_for_work_item,
};
use crate::queued_wait::ReviewNaming;
use crate::*;

/// Where one board assembly's runtime pass spent its statements and time.
/// The phases partition `statements`: the epoch read, the execution point
/// queries each computed card reports (1-4, see [`compute_task_runtime`]),
/// and every statement of the annotation.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct RuntimePassCost {
    pub statements: u64,
    /// The epoch read and the cache probe, including initially empty caches.
    pub cache: Option<RuntimeCacheCost>,
    /// The execution projection of every card the cache could not serve.
    pub computed: RuntimePhaseCost,
    /// Naming the wait of every card with nothing pending, by branch.
    pub annotation: crate::unscheduled_wait::ClassifyCost,
}

impl RuntimePassCost {
    /// Record each phase as a sub-segment of `db.task_runtimes`, so a slow
    /// runtime pass names the phase and the annotation branch that took it.
    pub(crate) fn record(&self, trace: &mut boss_metrics::population_timing::PopulationTrace) {
        use boss_metrics::population_timing::segment;
        if let Some(cache) = &self.cache {
            trace.record_cache_probe(
                segment::DB_TASK_RUNTIMES_CACHE,
                cache.millis,
                cache.statements,
                cache.hits,
                cache.misses,
            );
        }
        trace.record_nplus1(
            segment::DB_TASK_RUNTIMES_COMPUTE,
            self.computed.millis,
            self.computed.cards,
            self.computed.statements,
        );
        let annotation = &self.annotation;
        trace.record_nplus1(
            segment::DB_TASK_RUNTIMES_ANNOTATION,
            annotation.millis(),
            annotation.cards(),
            annotation.statements(),
        );
        for (name, branch) in [
            (segment::DB_TASK_RUNTIMES_ANNOTATION_QUEUED, &annotation.queued),
            (
                segment::DB_TASK_RUNTIMES_ANNOTATION_IDLE_ACTIVE,
                &annotation.idle_active,
            ),
            (segment::DB_TASK_RUNTIMES_ANNOTATION_REVIEW, &annotation.review),
            (segment::DB_TASK_RUNTIMES_ANNOTATION_HOLDS, &annotation.holds),
        ] {
            trace.record_nplus1(name, branch.millis, branch.cards, branch.statements);
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct RuntimeCacheCost {
    pub hits: usize,
    pub misses: usize,
    pub statements: u64,
    pub millis: f64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct RuntimePhaseCost {
    pub cards: usize,
    pub statements: u64,
    pub millis: f64,
}

/// Hydrate every task and chore through the same batched runtime collector
/// used by cached full loads and incremental patches. An empty cache computes
/// all inputs from this snapshot without retaining results across requests.
pub(crate) fn collect_task_runtimes(
    conn: &Connection,
    tasks: &[Task],
    chores: &[Task],
    now: i64,
) -> Result<(Vec<TaskRuntime>, RuntimePassCost)> {
    crate::cached_task_runtimes::collect_task_runtimes_cached(
        conn,
        "",
        tasks,
        chores,
        &crate::board_runtime_cache::BoardRuntimeCache::default(),
        now,
        None,
    )
}

/// Runtime snapshot for a single work item. `queries` is incremented by the
/// number of execution point queries (1-4, depending on
/// whether a live-execution fallback, a non-abandoned-execution fallback for
/// an all-abandoned work item, and a latest-run lookup are needed) so N+1
/// callers can report an aggregate subquery count. Task lookup and wait
/// annotation statements are counted as well.
pub(crate) fn query_task_runtime(conn: &Connection, work_item_id: &str, queries: &mut u64) -> Result<TaskRuntime> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let mut runtime = compute_task_runtime(conn, work_item_id, queries, now, ReviewNaming::Inline)?.runtime;
    // A card queued with no execution is explained from its task row, which
    // the execution-keyed projection above never reads. A plan-correction hold
    // outranks whatever that projection named, as it does on the board.
    let held = crate::project_plans::correction_enabled(conn)?
        && crate::project_plans::hold_reason_for_task(conn, work_item_id)?.is_some();
    if runtime.dispatch_wait_reason.is_none() || held {
        let (annotation, statements) = crate::db_diagnostics::count_statements(conn, || -> Result<()> {
            if let Some(task) = query_task(conn, work_item_id)? {
                crate::queued_wait::annotate_unscheduled(conn, &task, &mut runtime)?;
            }
            Ok(())
        });
        *queries += statements;
        annotation?;
    }
    Ok(runtime)
}

/// A freshly computed runtime plus what the board runtime cache needs to know
/// about how far it may be reused.
pub struct ComputedRuntime {
    pub runtime: TaskRuntime,
    /// False when the projection consulted another work item's state (see
    /// [`queued_wait::DispatchWait::reads_other_items`]); the item's own epoch
    /// does not version that, so the result must be recomputed every time.
    pub cacheable: bool,
    /// Epoch seconds from which the result changes without any write: the
    /// moment a future `dispatch_not_before` elapses. `None` when the result
    /// is not time-dependent.
    pub expires_at: Option<i64>,
}

/// The one implementation of the per-item runtime projection. `now` is read
/// once by the caller and used for every time comparison so the result and its
/// `expires_at` agree. The inputs it reads, and what versions each one for the
/// board runtime cache (`board_runtime_epoch`):
/// - the item's `work_executions` rows: any insert, update or delete;
/// - the chosen execution's latest `work_runs` row: insert, delete, or an
///   update of `status`, `execution_id`, `created_at` or `finished_at`;
/// - `dispatch_not_before` against `now` and relative display times: `expires_at`;
/// - failure history (start events, run errors and attention bodies): not cached;
/// - dependency gating, project order and chain-hold blockers: not
///   versioned, `cacheable` is false.
///
/// The item's own task row is not an input here. A card queued with no
/// execution is explained from that row by
/// `queued_wait::annotate_unscheduled_many`, which callers holding the rows
/// apply after this projection (and after any cache hit). Such a caller
/// passes [`ReviewNaming::Deferred`], because that pass also names a run
/// parked waiting for review.
///
/// A new input must be added to one of those four mechanisms, or the cache
/// will serve it stale; `every_runtime_input_write_invalidates_exactly_its_item`
/// in `work/tests/board_runtime_cache_tests.rs` is the net that catches a
/// missed one, so a new runtime input needs a step added there.
pub(crate) fn compute_task_runtime(
    conn: &Connection,
    work_item_id: &str,
    queries: &mut u64,
    now: i64,
    review: ReviewNaming,
) -> Result<ComputedRuntime> {
    compute_task_runtime_with_walk(
        conn,
        work_item_id,
        queries,
        now,
        review,
        crate::queued_wait::RootWalk::Apply,
        None,
    )
}

/// Walk every `waiting_dependency` card on a board once, then overlay each
/// result in [`compute_task_runtime_with_walk`].
pub(crate) fn wait_roots_for_board(
    conn: &Connection,
    ids: &[&str],
) -> Result<HashMap<String, crate::wait_root::WaitRoot>> {
    let gated = crate::wait_root::waiting_dependency_ids(conn, ids)?;
    let gated_refs: Vec<&str> = gated.iter().map(String::as_str).collect();
    crate::wait_root::resolve_among(conn, &gated_refs)
}

/// [`compute_task_runtime`] with an explicit root-blocker walk. Heartbeat
/// `queued_displays` skips the walk (the VM-step pin forbids even a batched
/// one); board compute applies a caller-batched [`crate::wait_root::WaitRoot`]
/// via `precomputed`.
pub(crate) fn compute_task_runtime_with_walk(
    conn: &Connection,
    work_item_id: &str,
    queries: &mut u64,
    now: i64,
    review: ReviewNaming,
    walk: crate::queued_wait::RootWalk,
    precomputed: Option<&crate::wait_root::WaitRoot>,
) -> Result<ComputedRuntime> {
    let latest = query_latest_execution_for_work_item(conn, work_item_id)?;
    *queries += 1;
    // `current_execution_id` (the operator-facing label for
    // `TaskRuntime.execution_id`) and the kanban card must follow the
    // execution a worker is actually attached to. A re-dispatch storm
    // leaves a newer *terminal* execution (the stalled duplicate)
    // shadowing the live run — keying off the plain latest row then
    // detaches the card from the live worker (R693 showed up idle under
    // "No Project" while La Forge was actively working it). When the
    // latest row is not itself live, prefer a live (running /
    // waiting_human) execution. Steady state — the latest row IS the
    // live run — skips the extra lookup.
    let latest_is_live = latest.as_ref().map(|e| e.status.is_live()).unwrap_or(false);
    let latest_is_abandoned = latest
        .as_ref()
        .map(|e| e.status == ExecutionStatus::Abandoned)
        .unwrap_or(false);
    let execution = if latest_is_live {
        latest
    } else {
        *queries += 1;
        match query_live_execution_for_work_item(conn, work_item_id)? {
            Some(live) => Some(live),
            // No live execution. If the latest row is an `abandoned`
            // redundant/superseded duplicate it never did the work and must
            // not shadow a genuinely-worked sibling — a successfully
            // completed revision would otherwise surface as `abandoned`
            // (broken) in `agents status`. Prefer the most recent
            // non-abandoned execution; keep `latest` only when every
            // execution for the item is abandoned. Steady state (latest is a
            // normal terminal / ready row) skips this extra lookup.
            None if latest_is_abandoned => {
                *queries += 1;
                query_last_non_abandoned_execution_for_work_item(conn, work_item_id)?.or(latest)
            }
            None => latest,
        }
    };
    project_runtime(
        conn,
        queries,
        execution,
        RuntimeProjection {
            work_item_id,
            now,
            review,
            walk,
            precomputed,
        },
        None,
    )
}

struct RuntimeProjection<'a> {
    work_item_id: &'a str,
    now: i64,
    review: ReviewNaming,
    walk: crate::queued_wait::RootWalk,
    precomputed: Option<&'a crate::wait_root::WaitRoot>,
}

pub(crate) fn compute_board_task_runtime(
    conn: &Connection,
    work_item_id: &str,
    queries: &mut u64,
    now: i64,
    mut inputs: crate::board_runtime_inputs::RuntimeInputs,
    precomputed: Option<&crate::wait_root::WaitRoot>,
) -> Result<ComputedRuntime> {
    let execution = inputs.execution.take();
    project_runtime(
        conn,
        queries,
        execution,
        RuntimeProjection {
            work_item_id,
            now,
            review: ReviewNaming::Deferred,
            walk: crate::queued_wait::RootWalk::Skip,
            precomputed,
        },
        Some(inputs),
    )
}

fn project_runtime(
    conn: &Connection,
    queries: &mut u64,
    execution: Option<WorkExecution>,
    projection: RuntimeProjection<'_>,
    mut inputs: Option<crate::board_runtime_inputs::RuntimeInputs>,
) -> Result<ComputedRuntime> {
    let RuntimeProjection {
        work_item_id,
        now,
        review,
        walk,
        precomputed,
    } = projection;
    let mut wait = match inputs.as_mut().and_then(|input| input.gated_wait.take()) {
        Some(wait) => wait,
        None => crate::queued_wait::for_execution_naming(conn, execution.as_ref(), now, review, walk)?,
    };
    if wait.reason.as_deref()
        == Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_WAITING_DEPENDENCY)
        && let Some(root) = precomputed
    {
        wait.apply_root(root);
    }
    let mut display_expires_at = None;
    let queued_display = match inputs.as_mut() {
        Some(input) => crate::queued_display::for_execution_with_outcome(
            execution.as_ref(),
            &wait,
            now,
            &mut display_expires_at,
            input.previous_outcome.take(),
        )?,
        None => {
            let display =
                crate::queued_display::for_execution(conn, execution.as_ref(), &wait, now, &mut display_expires_at)?;
            *queries += u64::from(display.is_some());
            display
        }
    };
    let (execution_status, run_status, execution_id, current_run_id, dispatch_retry_at, dispatch_wait_since) =
        if let Some(execution) = execution {
            let latest_run = match inputs.as_mut() {
                Some(input) => input.latest_run.take(),
                None => {
                    *queries += 1;
                    query_latest_run(conn, &execution.id)?
                }
            };
            let (run_status, run_id) = match latest_run {
                Some((id, status)) => (Some(status), Some(id)),
                None => (None, None),
            };
            // Only a failure backoff is a "retry"; a host-lease park or scheduled
            // delay keeps its own wording even when an earlier start failed.
            let dispatch_retry_at = if wait.reason.as_deref()
                == Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_FAILURE_BACKOFF)
            {
                super::dispatch_retry_at_for_execution(&execution, now)
            } else {
                None
            };
            let dispatch_wait_since = if wait.reason.is_some()
                && wait.reason == execution.dispatch_wait_reason
                && matches!(execution.status, ExecutionStatus::Ready | ExecutionStatus::Claimed)
            {
                execution.dispatch_wait_since.clone()
            } else {
                None
            };
            (
                Some(execution.status),
                run_status,
                Some(execution.id),
                run_id,
                dispatch_retry_at,
                dispatch_wait_since,
            )
        } else {
            (None, None, None, None, None, None)
        };
    // Both time-dependent fields are set only while their deadline is still in
    // the future at `now`, so the earlier of them is when the result changes.
    let expires_at = [&dispatch_retry_at, &wait.not_before]
        .into_iter()
        .filter_map(|deadline| deadline.as_deref()?.parse::<i64>().ok())
        .chain(display_expires_at)
        .min();
    let runtime = TaskRuntime::builder()
        .work_item_id(work_item_id)
        .maybe_execution_status(execution_status)
        .maybe_run_status(run_status)
        .maybe_execution_id(execution_id)
        .maybe_current_run_id(current_run_id)
        .maybe_dispatch_retry_at(dispatch_retry_at)
        .maybe_dispatch_wait_reason(wait.reason.clone())
        .maybe_dispatch_wait_label(wait.label)
        .maybe_dispatch_wait_since(dispatch_wait_since)
        .maybe_dispatch_not_before(wait.not_before)
        .maybe_dispatch_wait_blocker(wait.blocker)
        .maybe_queued_display(queued_display)
        .dispatch_failures(wait.failures)
        .maybe_next_actor(wait.next_actor.or_else(|| {
            wait.reason
                .as_deref()
                .map(|r| boss_engine_storage_values::dispatch_wait::actor_for_wait_reason(r).to_owned())
        }))
        .wait_chain(wait.wait_chain)
        .build();
    Ok(ComputedRuntime {
        runtime,
        cacheable: !wait.reads_other_items,
        expires_at,
    })
}

/// `TaskRuntime.dispatch_retry_at` for one execution: `Some(epoch_secs)`
/// only while the execution is `ready` but withheld by
/// `record_pre_start_failure`'s in-process backoff after a pre-spawn
/// failure — i.e. it has failed at least once and `dispatch_not_before`
/// is still in the future. `None` for a fresh `ready` execution (no
/// failure yet — a genuine capacity wait) and once the backoff window
/// has elapsed (the execution is a normal dispatch candidate again).
///
/// `now_secs` is the instant the backoff window is judged against; the
/// caller passes the live clock so tests can pin it.
pub(crate) fn dispatch_retry_at_for_execution(execution: &WorkExecution, now_secs: i64) -> Option<String> {
    if execution.status != ExecutionStatus::Ready || execution.pre_start_failure_count <= 0 {
        return None;
    }
    let dispatch_not_before: i64 = execution.dispatch_not_before.as_deref()?.parse().ok()?;
    if dispatch_not_before > now_secs {
        Some(dispatch_not_before.to_string())
    } else {
        None
    }
}
