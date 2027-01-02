//! Read-only dispatch-admission facts for a work item — the DB-layer half
//! of the shared "would this work item dispatch right now, and if not,
//! why not?" evaluator. See
//! `ExecutionCoordinator::evaluate_dispatch_admission`
//! (`coordinator/dispatch_admission.rs`) for the half that adds the pause
//! snapshot and interactive-concurrency-cap check this can't answer
//! without the live worker pool. See
//! `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.

use std::cell::Cell;
use std::collections::HashSet;

use crate::query_ensure::id_array;
use crate::*;

/// Occupancy memo for one reconcile/admission pass. Off outside
/// [`with_main_pool_occupancy_memo`]: each count hits the database. On
/// inside that scope: the first count is stored and later calls reuse it,
/// bumped when this pass mints or demotes a main-pool row.
#[derive(Clone, Copy)]
enum OccupancyMemo {
    Off,
    On(Option<usize>),
}

thread_local! {
    static OCCUPANCY_MEMO: Cell<OccupancyMemo> = const { Cell::new(OccupancyMemo::Off) };
}

/// Run `body` with occupancy counted once for the pass. A sweep that
/// reconciles many overflow items must not re-read occupying rows for each.
pub(crate) fn with_main_pool_occupancy_memo<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    struct ClearOnDrop;
    impl Drop for ClearOnDrop {
        fn drop(&mut self) {
            OCCUPANCY_MEMO.set(OccupancyMemo::Off);
        }
    }
    OCCUPANCY_MEMO.set(OccupancyMemo::On(None));
    let _clear = ClearOnDrop;
    body()
}

pub(crate) fn note_main_pool_occupancy_delta(delta: isize) {
    OCCUPANCY_MEMO.with(|slot| {
        if let OccupancyMemo::On(Some(count)) = slot.get() {
            let next = count.saturating_add_signed(delta);
            slot.set(OccupancyMemo::On(Some(next)));
        }
    });
}

fn occupancy_memo_snapshot() -> OccupancyMemo {
    OCCUPANCY_MEMO.get()
}

fn restore_occupancy_memo(snapshot: OccupancyMemo) {
    OCCUPANCY_MEMO.set(snapshot);
}

/// Default interactive-pool concurrency cap. Shared with
/// `boss_engine_dispatch::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS` so
/// automatic execution minting and the dispatcher agree on the bound: a
/// reconcile pass may only put this many main-pool executions into `ready`;
/// overflow items are left without an execution until the dispatcher's
/// admission pass mints the next one. The live cap is settable via
/// `bossctl dispatch concurrency --set N` and persisted in `metadata`.
pub const DEFAULT_DISPATCH_CONCURRENCY_LIMIT: usize = 8;

/// Metadata key for the interactive-pool concurrency cap. The app writes it
/// on `SetDispatchConcurrency`; `admit_queued_executions` reads it on the
/// automatic paths that do not have the coordinator's live value.
pub const METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT: &str = "dispatch_concurrency_limit";

/// Read the persisted interactive-pool concurrency cap. Missing, zero, or
/// unparseable values fall back to [`DEFAULT_DISPATCH_CONCURRENCY_LIMIT`],
/// matching the coordinator's own seed value.
pub(crate) fn dispatch_concurrency_limit(conn: &Connection) -> Result<usize> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&limit| limit > 0)
        .unwrap_or(DEFAULT_DISPATCH_CONCURRENCY_LIMIT))
}

/// Whether an automatic reconcile may move `work_item_id`'s execution to
/// `ready` now, or must skip minting (or leave an existing row `queued`)
/// for normal dispatch admission.
///
/// This is the mint-side half of the interactive concurrency cap. It applies
/// only to main-pool executions; review, automation, and progression runs
/// have their own pools and admission paths. An execution that is already
/// admitted (`ready`, `claimed`, `running`, `waiting_human`) is never
/// demoted by the budget, and critical work keeps its cap exemption.
pub(crate) fn automatic_ready_admission_available(
    conn: &Connection,
    work_item_id: &str,
    kind: &ExecutionKind,
    limit: Option<usize>,
) -> Result<bool> {
    if matches!(
        kind,
        ExecutionKind::PrReview
            | ExecutionKind::PrReviewGuide
            | ExecutionKind::Progression
            | ExecutionKind::AutomationTriage
    ) {
        return Ok(true);
    }
    let task_row: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT source_automation_id, priority FROM tasks WHERE id = ?1",
            params![work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((source_automation_id, priority)) = task_row else {
        // Non-task work (e.g. an answer agent bound to a comment) has no
        // interactive-pool budget decision to make here.
        return Ok(true);
    };
    if source_automation_id.is_some() {
        return Ok(true);
    }
    if priority == crate::critical_priority::PRIORITY_CRITICAL {
        return Ok(true);
    }
    if let Some(existing) = query_latest_execution_for_work_item(conn, work_item_id)?
        && existing.kind == *kind
        && matches!(
            existing.status,
            ExecutionStatus::Ready
                | ExecutionStatus::Claimed
                | ExecutionStatus::Running
                | ExecutionStatus::WaitingHuman
        )
    {
        return Ok(true);
    }
    let limit = match limit {
        Some(limit) => limit,
        None => dispatch_concurrency_limit(conn)?,
    };
    Ok(admitted_main_pool_count(conn)? < limit)
}

/// Whether the interactive mint budget still has a free slot. One pair of
/// statements (the occupying-row count and the persisted cap), so a set-based
/// wait classifier can name overflow cards without a per-item query.
pub(crate) fn interactive_admission_slots_available(conn: &Connection) -> Result<bool> {
    Ok(admitted_main_pool_count(conn)? < dispatch_concurrency_limit(conn)?)
}

/// Count the main-pool executions that currently occupy a worker slot or
/// can take one on the next drain: claimed/running/waiting_human rows, and
/// `ready` rows the drain would actually pick (in focus, not in backoff).
/// Out-of-focus and backed-off ready rows stay ready for when they become
/// eligible; they must not fill the mint budget and starve work that can
/// start now. Review, automation, and progression executions are excluded
/// because they have their own pools; non-task work is included (answer
/// agents run on the main pool too).
fn admitted_main_pool_count(conn: &Connection) -> Result<usize> {
    if let OccupancyMemo::On(Some(count)) = OCCUPANCY_MEMO.get() {
        return Ok(count);
    }
    let count = admitted_main_pool_count_from_db(conn)?;
    OCCUPANCY_MEMO.with(|slot| {
        if let OccupancyMemo::On(None) = slot.get() {
            slot.set(OccupancyMemo::On(Some(count)));
        }
    });
    Ok(count)
}

/// Seek occupying live statuses through `work_executions_ready_idx` and
/// keep the join off `tasks`. A join here Bloom-filters (or walks) every
/// task row, including overflow descriptions, on every scheduler beat.
fn admitted_main_pool_count_from_db(conn: &Connection) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT we.work_item_id, we.status, we.dispatch_not_before \
         FROM work_executions we INDEXED BY work_executions_ready_idx \
         WHERE we.status IN ('ready', 'claimed', 'running', 'waiting_human') \
           AND we.kind NOT IN ('pr_review', 'pr_review_guide', 'progression', 'automation_triage') \
           AND NOT EXISTS ( \
               SELECT 1 FROM tasks t \
               WHERE t.id = we.work_item_id AND t.source_automation_id IS NOT NULL \
           )",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let focus = crate::dispatch_focus::load_dispatch_focus_on(conn)?;
    let mut count = 0usize;
    for (work_item_id, status, not_before) in rows {
        match status.as_str() {
            "claimed" | "running" | "waiting_human" => count = count.saturating_add(1),
            "ready" => {
                if not_before
                    .as_deref()
                    .and_then(|raw| raw.parse::<i64>().ok())
                    .is_some_and(|epoch| epoch > now)
                {
                    continue;
                }
                if focus.is_active()
                    && !crate::dispatch_focus::work_item_in_dispatch_focus_on(conn, &work_item_id, &focus)?
                {
                    continue;
                }
                count = count.saturating_add(1);
            }
            _ => {}
        }
    }
    Ok(count)
}

/// Stamp the interactive-cap wait on a row that is sitting `queued` because
/// the mint budget is full. Uses the same sentence the drain records so the
/// board treats it as a capacity wait.
pub(crate) fn stamp_interactive_cap_wait(conn: &Connection, execution_id: &str) -> Result<()> {
    let count = admitted_main_pool_count(conn)?;
    let reason = boss_engine_storage_values::dispatch_wait::interactive_cap_wait_reason(count, 0);
    let now = now_string();
    conn.execute(
        "UPDATE work_executions
         SET dispatch_wait_since = CASE
                 WHEN dispatch_wait_reason IS ?2 THEN dispatch_wait_since
                 ELSE ?3
             END,
             dispatch_wait_reason = ?2,
             dispatch_wait_blocker_id = NULL
         WHERE id = ?1",
        params![execution_id, reason, now],
    )?;
    Ok(())
}

/// Clear a recorded dispatch wait. Admission calls this when a queued row
/// becomes `ready` so a stale capacity sentence does not linger.
pub(crate) fn clear_dispatch_wait_on(conn: &Connection, execution_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE work_executions
         SET dispatch_wait_reason = NULL,
             dispatch_wait_since = NULL,
             dispatch_wait_blocker_id = NULL
         WHERE id = ?1",
        params![execution_id],
    )?;
    Ok(())
}

pub(crate) fn apply_admission_wait(conn: &Connection, execution: WorkExecution) -> Result<WorkExecution> {
    match execution.status {
        ExecutionStatus::Queued => {
            stamp_interactive_cap_wait(conn, &execution.id)?;
            query_execution(conn, &execution.id).require("execution", &execution.id)
        }
        ExecutionStatus::Ready => {
            clear_dispatch_wait_on(conn, &execution.id)?;
            query_execution(conn, &execution.id).require("execution", &execution.id)
        }
        _ => Ok(execution),
    }
}

const MAIN_POOL_IMPLEMENTATION_KINDS_SQL: &str = "'chore_implementation', 'investigation_implementation', \
     'project_design', 'task_implementation', 'revision_implementation'";

const ADMISSION_TASK_KINDS_SQL: &str = "'chore', 'task', 'followup', 'investigation', 'design_postmortem', \
     'revision', 'project_task', 'design'";

/// SQL `WHERE` for tasks that automatic admission may mint or promote: not
/// deleted, deferred, human-driven, parked, or automation-sourced, and in an
/// open status the reconciler would consider. Autostart is *not* required
/// here — a gate-clear can queue a blocked item that still has autostart off.
fn admission_task_eligibility_sql(task_alias: &str) -> String {
    debug_assert!(
        task_alias.chars().all(|c| c.is_ascii_alphabetic()),
        "SQL alias must be a plain identifier, got {task_alias:?}"
    );
    format!(
        "{t}.deleted_at IS NULL \
           AND {t}.deferred = 0 \
           AND {t}.human_driven = 0 \
           AND {t}.parked_at IS NULL \
           AND {t}.status IN ('todo', 'blocked', 'active') \
           AND {t}.source_automation_id IS NULL \
           AND {t}.kind IN ({kinds}) \
           AND ({t}.kind NOT IN ('project_task', 'design') OR {t}.project_id IS NOT NULL) \
           AND (EXISTS (SELECT 1 FROM metadata WHERE key = 'project_plan_correction' AND value IN ('false', '0', 'off')) \
                OR NOT EXISTS (SELECT 1 FROM project_plan_holds h WHERE h.task_id = {t}.id))",
        t = task_alias,
        kinds = ADMISSION_TASK_KINDS_SQL,
    )
}

fn latest_main_pool_execution_sql(task_alias: &str) -> String {
    format!(
        "(SELECT latest.id FROM work_executions latest
          WHERE latest.work_item_id = {t}.id
            AND latest.kind IN ({kinds})
          ORDER BY latest.created_at DESC, latest.id DESC
          LIMIT 1)",
        t = task_alias,
        kinds = MAIN_POOL_IMPLEMENTATION_KINDS_SQL,
    )
}

/// Non-terminal execution statuses, including progression and review rows.
/// Unminted overflow must not be filled in beside a live run of another kind:
/// a stuck item already has a `progression` execution, and minting a main-pool
/// row on every drain would start implementation work the progression run is
/// there to avoid. A failed or orphaned progression run is the same: the
/// item is still in the progression system's hands, not overflow.
const LIVE_EXECUTION_STATUSES_SQL: &str = "'queued', 'ready', 'waiting_dependency', 'claimed', \
     'running', 'waiting_human', 'waiting_review', 'waiting_merge'";

/// Work the admission pass should consider: queued rows, eligible tasks
/// that have never been minted a main-pool execution (overflow the
/// reconciler refused to mint), and eligible tasks whose latest main-pool
/// row is a mintable terminal the reconciler treats as absent (a park
/// cancel, a never-started abandon, or an answered `repo_unresolved`
/// continuation). Queued rows are included even when autostart is off so a
/// gate-clear that left a row queued is not stranded. Unminted and
/// mintable-terminal tasks still require autostart or `active`, matching
/// ordinary reconcile, and must not already have a live execution of any
/// kind.
///
/// Failed, orphaned, or otherwise terminal main-pool rows outside those
/// mintable shapes are left to the orphan sweep, which applies
/// recovery-attention, review-recovery, and churn holds. This pass must
/// not remint those on every drain.
fn pending_admission_candidate_sql() -> String {
    let eligibility = admission_task_eligibility_sql("t");
    let latest = latest_main_pool_execution_sql("t");
    let order = crate::dispatch_class::dispatch_task_queue_order_sql("t");
    let mintable_terminal = crate::dispatch_helpers::mintable_overflow_terminal_sql("we", "t");
    format!(
        "SELECT t.id \
         FROM tasks t \
         LEFT JOIN work_executions we ON we.id = {latest} \
         WHERE {eligibility} \
           AND ( \
                 (we.status = 'queued' AND we.kind IN ({kinds})) \
                 OR ( \
                      (we.id IS NULL OR ({mintable_terminal})) \
                      AND (t.autostart = 1 OR t.status = 'active') \
                      AND NOT EXISTS ( \
                          SELECT 1 FROM work_executions live \
                          WHERE live.work_item_id = t.id \
                            AND ( \
                                 live.status IN ({live}) \
                                 OR (live.kind = 'progression' \
                                     AND live.status IN ('failed', 'orphaned')) \
                            ) \
                      ) \
                    ) \
               ) \
         ORDER BY {order}",
        latest = latest,
        eligibility = eligibility,
        kinds = MAIN_POOL_IMPLEMENTATION_KINDS_SQL,
        live = LIVE_EXECUTION_STATUSES_SQL,
        order = order,
        mintable_terminal = mintable_terminal,
    )
}

fn admission_pass_needed(conn: &Connection) -> Result<bool> {
    let sql = format!("SELECT EXISTS ({})", pending_admission_candidate_sql());
    let found: i64 = conn.query_row(&sql, [], |row| row.get(0))?;
    Ok(found != 0)
}

fn task_dispatch_class(conn: &Connection, work_item_id: &str) -> Result<DispatchClass> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT kind, created_via FROM tasks WHERE id = ?1",
            [work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((kind, created_via)) => DispatchClass::classify(Some(&kind), Some(&created_via)),
        None => DispatchClass::OtherWork,
    })
}

/// Demote one unstarted lower-ranked `ready` row so a later higher-ranked
/// item (high tier first, then class) can take its mint slot. Returns the
/// displaced work-item id.
fn displace_lower_class_ready(
    pending: &mut PendingEvents,
    conn: &Connection,
    candidate_id: &str,
) -> Result<Option<String>> {
    let candidate_class = task_dispatch_class(conn, candidate_id)?;
    let tier = crate::dispatch_class::dispatch_execution_high_tier_sql("we", "t");
    let candidate_tier: i64 = conn.query_row(
        &format!(
            "SELECT {tier} FROM tasks t WHERE t.id = ?1",
            tier = crate::dispatch_class::dispatch_high_tier_sql("t"),
        ),
        [candidate_id],
        |row| row.get(0),
    )?;
    let candidate_rank = (candidate_tier, candidate_class.as_ordinal());
    let order = crate::dispatch_class::dispatch_class_order_sql("we", "t");
    let sql = format!(
        "SELECT we.id, we.work_item_id, {tier}, {order} \
         FROM work_executions we \
         JOIN tasks t ON t.id = we.work_item_id \
         WHERE we.status = 'ready' \
           AND we.kind IN ({kinds}) \
           AND t.source_automation_id IS NULL \
           AND t.priority <> '{critical}' \
           AND (we.dispatch_not_before IS NULL \
                OR CAST(we.dispatch_not_before AS INTEGER) <= CAST(strftime('%s', 'now') AS INTEGER)) \
           AND NOT EXISTS (SELECT 1 FROM work_runs r WHERE r.execution_id = we.id) \
         ORDER BY {tier} DESC, {order} DESC, we.created_at DESC, we.id DESC",
        order = order,
        kinds = MAIN_POOL_IMPLEMENTATION_KINDS_SQL,
        critical = crate::critical_priority::PRIORITY_CRITICAL,
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                (row.get::<_, i64>(2)?, row.get::<_, i64>(3)?),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let focus = crate::dispatch_focus::load_dispatch_focus_on(conn)?;
    for (execution_id, work_item_id, rank) in rows {
        if rank <= candidate_rank {
            continue;
        }
        if focus.is_active() && !crate::dispatch_focus::work_item_in_dispatch_focus_on(conn, &work_item_id, &focus)? {
            continue;
        }
        let Some(updated) = update_execution_status(conn, &execution_id, ExecutionStatus::Queued)? else {
            continue;
        };
        note_main_pool_occupancy_delta(-1);
        let updated = apply_admission_wait(conn, updated)?;
        tracing::info!(
            candidate_id,
            displaced_work_item_id = %work_item_id,
            displaced_execution_id = %updated.id,
            "admit: demoting a lower-ranked unstarted ready row so higher-ranked work can take the slot",
        );
        crate::board_notifications::stage_task_board_change(pending, conn, &work_item_id)?;
        return Ok(Some(work_item_id));
    }
    Ok(None)
}

/// Everything [`WorkDb`] alone can answer about whether `work_item_id`
/// would currently dispatch, independent of the dispatch pause and the
/// interactive concurrency cap (both live only on `ExecutionCoordinator`).
/// Purely read-only — no row is created and no attention item is
/// resolved, unlike the mutating `request_execution_in_tx_with_live_check`
/// path this mirrors the eligibility checks of.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct DispatchAdmissionFacts {
    pub resolved_work_item_id: String,
    /// `Some(reason)` when the work item is ineligible for dispatch
    /// outright — unknown, not a dispatchable kind, deleted, terminal,
    /// parked, human-driven, or (once the status axis clears) no resolvable
    /// repo — mirrors the `bail!` conditions
    /// `request_execution_in_tx_with_live_check` enforces before ever
    /// creating a row. Deliberately does NOT include `in_review`: see
    /// `status_ineligibility`'s doc for why that stays eligible on both
    /// the ordinary and the forced path. Parking uses
    /// [`parking::unpark_first_refusal`] so this evaluator and the
    /// mutating request path cannot disagree.
    pub ineligible_reason: Option<String>,
    /// Work items gating this one, per [`WorkDb::gating_prereqs_for`].
    /// Always empty when `ineligible_reason` is `Some` (there is no point
    /// resolving dependencies for a row that can't dispatch anyway).
    #[builder(default)]
    pub unmet_dependencies: Vec<String>,
    /// `true` when the item is churn-guard parked under either
    /// representation: an open `churn_guard_parked` attention item
    /// (`pr_review_recovery`'s path) or `tasks.dispatch_failed_reason =
    /// 'churn_guard'` (`orphan_sweep`'s path) — see the query in
    /// [`dispatch_admission_facts`] for why both are checked. Informational
    /// only: an explicit dispatch request (forced or not) has always
    /// cleared this rather than being blocked by it — see
    /// `request_execution_in_tx_with_live_check`'s unconditional
    /// `resolve_attention_kind_in_tx` call.
    #[builder(default)]
    pub churn_guard_parked: bool,
    /// `true` when the task has `autostart = false` and is still `todo`.
    /// Informational only, for the same reason as `churn_guard_parked`:
    /// explicit dispatch (forced or not) has always bypassed this gate —
    /// see `task_accepts_execution`'s doc comment.
    #[builder(default)]
    pub autostart_disabled: bool,
    /// `true` when this row's latest declaration-capable execution ended in a *deliberate*
    /// park rather than a lost pane: the worker declared
    /// `run_done --outcome blocked`, or an open park attention item
    /// (`run_done_declared_blocked` / `nudge_breaker_tripped`) is still
    /// asking a human to adjudicate. The durable signal is
    /// `work_executions.run_done_outcome`; the attention item is the other
    /// representation (the nudge-breaker park never stamps the column).
    ///
    /// Blocking on every **automatic** mint path (`orphan_sweep`,
    /// `rescan_active_dispatch`, `reconcile_active_dispatch`,
    /// `reconcile_work_item_execution`, `reconcile_revision_execution`,
    /// `dispatch_failure_recovery_sweep`).
    /// Informational on this evaluator
    /// for the same reason as `churn_guard_parked`: an explicit
    /// `bossctl work start` / kanban drag-to-Doing is the un-park
    /// gesture and must not be refused.
    #[builder(default)]
    pub deliberate_parked: bool,
    /// `true` when a fresh execution for this work item would route to
    /// the interactive main pool (i.e. neither `pr_review` nor
    /// automation-sourced) — the only pool the concurrency cap governs.
    #[builder(default)]
    pub targets_main_pool: bool,
    /// Whether the task currently has critical priority.
    #[builder(default)]
    pub is_critical: bool,
    /// `true` when a fresh execution for this work item would route to
    /// the dedicated review pool (i.e. `pr_review`). Used by
    /// `ExecutionCoordinator::evaluate_dispatch_admission` to report no
    /// pause in effect for such rows, rather than a bypassable one.
    #[builder(default)]
    pub exempt_from_operator_pause: bool,
}

/// Attention kinds that mean "a human was asked to adjudicate this run,
/// do not auto-remint." Execution-scoped (`execution_id` set,
/// `work_item_id` NULL), matched against a specific execution id.
const DELIBERATE_PARK_ATTENTION_KINDS: &[&str] = &[
    boss_engine_storage_values::attention_kinds::RUN_DONE_BLOCKED_ATTENTION_KIND,
    boss_engine_storage_values::attention_kinds::NUDGE_BREAKER_ATTENTION_KIND,
];

/// Execution-scoped attention half of [`work_item_is_deliberately_parked`].
/// Always called with the latest execution id so superseded executions cannot latch the park.
fn has_open_execution_attention_of_kind_on(conn: &Connection, execution_id: &str, kinds: &[&str]) -> Result<bool> {
    if kinds.is_empty() {
        return Ok(false);
    }
    let placeholders = (2..2 + kinds.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT EXISTS(
             SELECT 1 FROM work_attention_items a
             WHERE a.execution_id = ?1
               AND a.status = 'open'
               AND a.kind IN ({placeholders})
         )"
    );
    let mut bound: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(kinds.len() + 1);
    bound.push(&execution_id);
    for kind in kinds {
        bound.push(kind);
    }
    conn.query_row(&sql, bound.as_slice(), |row| row.get::<_, i64>(0))
        .map(|found| found != 0)
        .map_err(Into::into)
}

/// Compatibility guard for executions parked by older engines. New worker
/// failures use task status and blocked_reason, never this attention latch.
/// `true` when automatic mint must not create a replacement execution for
/// `work_item_id`. Keys on the *latest* execution's
/// `run_done_outcome = 'blocked'` (the durable signal — the column is
/// not cleared by `ClearedBy::WorkResumed`) and, additionally, on an open
/// park attention item filed against that same latest execution (the
/// nudge-breaker park never stamps the column). Both halves are scoped to
/// the latest execution so that a fresh replacement execution — minted by
/// an explicit `bossctl work start` — is never kept parked by a park item
/// belonging to the row it replaced. Explicit dispatch also resolves park
/// attention synchronously. "Latest" counts only executions that can carry a
/// run-done declaration: automatic review, triage and answer runs may be minted
/// while the row is parked (the stalled-reviewer sweep only needs `active`) and
/// must not erase the implementation run's signal. Automatic implementation
/// mint paths honor the park before inserting a replacement. A run settled by
/// the end of a dated park ([`crate::park_wake`]) no longer counts.
/// Takes `&Connection` so transactional callers need not re-lock the DB.
pub fn work_item_is_deliberately_parked(conn: &Connection, work_item_id: &str) -> Result<bool> {
    // Compatibility only: new terminal failures move the task out of active
    // atomically. Do not give their declarations or attention items park semantics.
    let latest: Option<(String, Option<String>, String)> = conn
        .query_row(
            &format!(
                "SELECT id, run_done_outcome, status FROM work_executions
                 WHERE id = {} AND id NOT IN (SELECT execution_id FROM park_wake_superseded_executions)",
                latest_execution_id_sql("?1")
            ),
            params![work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((latest_execution_id, latest_outcome, status)) = latest else {
        return Ok(false);
    };
    deliberate_park(&status, latest_outcome.as_deref(), || {
        has_open_execution_attention_of_kind_on(conn, &latest_execution_id, DELIBERATE_PARK_ATTENTION_KINDS)
    })
}

impl WorkDb {
    /// Read the deliberate park without evaluating the other admission gates.
    pub fn is_deliberately_parked(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        work_item_is_deliberately_parked(&conn, work_item_id)
    }
}

/// SQL scalar: the id of `item`'s latest implementation/chore execution, the row
/// [`work_item_is_deliberately_parked`] keys on. Progression runs end
/// `completed` with `run_done_outcome = 'blocked'` when they ask a question and
/// are never worker deliberate parks, and automatic review/triage/answer runs
/// may run while the row is parked without erasing the implementation run's signal.
fn latest_execution_id_sql(item: &str) -> String {
    format!(
        "(SELECT latest.id FROM work_executions latest
          WHERE latest.work_item_id = {item}
            AND latest.kind NOT IN ('pr_review', 'automation_triage', 'answer_agent', 'progression')
          ORDER BY latest.created_at DESC, latest.id DESC
          LIMIT 1)"
    )
}

/// The park decision over an item's latest execution. `park_attention` is
/// only consulted when the row's own columns do not settle it.
fn deliberate_park(
    status: &str,
    run_done_outcome: Option<&str>,
    park_attention: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    if status == "failed" {
        return Ok(false);
    }
    if run_done_outcome == Some(boss_protocol::RunDoneOutcome::Blocked.as_str()) {
        return Ok(true);
    }
    park_attention()
}

/// The members of `ids` for which [`work_item_is_deliberately_parked`] is
/// true, read with one statement.
pub(crate) fn deliberately_parked_among<S: AsRef<str>>(conn: &Connection, ids: &[S]) -> Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let kinds = DELIBERATE_PARK_ATTENTION_KINDS
        .iter()
        .map(|kind| format!("'{kind}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT item.value, e.status, e.run_done_outcome,
                EXISTS(SELECT 1 FROM work_attention_items a
                       WHERE a.execution_id = e.id AND a.status = 'open' AND a.kind IN ({kinds}))
         FROM json_each(?1) item
         JOIN work_executions e ON e.id = {latest}
             AND e.id NOT IN (SELECT execution_id FROM park_wake_superseded_executions)",
        latest = latest_execution_id_sql("item.value"),
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([id_array(ids)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, bool>(3)?,
        ))
    })?;
    let mut parked = HashSet::new();
    for row in rows {
        let (id, status, outcome, park_attention) = row?;
        if deliberate_park(&status, outcome.as_deref(), || Ok(park_attention))? {
            parked.insert(id);
        }
    }
    Ok(parked)
}

/// Explicit dispatch acknowledges parks on prior executions in the same transaction.
pub(crate) fn resolve_deliberate_park_attention(conn: &Connection, work_item_id: &str) -> Result<()> {
    for kind in DELIBERATE_PARK_ATTENTION_KINDS {
        conn.execute(
            "UPDATE work_attention_items SET status = 'resolved', resolved_at = ?1
             WHERE status = 'open' AND kind = ?2 AND execution_id IN
                 (SELECT id FROM work_executions WHERE work_item_id = ?3)",
            params![crate::now_string(), kind, work_item_id],
        )?;
    }
    Ok(())
}

/// A delivered primary PR belongs to review/merge handling, even while
/// deferred review admission leaves its owner in `active`.
/// Revisions intentionally resume their parent's PR and are not owners.
pub(crate) fn primary_pr_awaits_review(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(query_task(conn, work_item_id)?.is_some_and(|task| owns_delivered_pr(&task.kind, task.pr_url.as_deref())))
}

/// The row-level rule behind [`primary_pr_awaits_review`].
fn owns_delivered_pr(kind: &TaskKind, pr_url: Option<&str>) -> bool {
    *kind != TaskKind::Revision && pr_url.is_some_and(|url| !url.trim().is_empty())
}

/// SQL scalar: the status of `item`'s latest `revision_implementation`
/// execution when `item` is a revision, else NULL.
fn latest_revision_implementation_status_sql(item: &str) -> String {
    format!(
        "(SELECT e.status FROM work_executions e JOIN tasks t ON t.id = e.work_item_id
          WHERE e.work_item_id = {item} AND t.kind = 'revision' AND e.kind = 'revision_implementation'
          ORDER BY e.created_at DESC, e.id DESC LIMIT 1)"
    )
}

/// Completed revision work belongs to completion/review handling. A review
/// execution (including one on the chain root) must not hide that completion.
/// Explicit starts create a newer implementation and remain allowed.
pub(crate) fn revision_implementation_completed(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let status: Option<String> = conn.query_row(
        &format!("SELECT {}", latest_revision_implementation_status_sql("?1")),
        [work_item_id],
        |row| row.get(0),
    )?;
    Ok(status.as_deref() == Some("completed"))
}

/// True when this item already belongs in review: it owns a delivered
/// primary PR, or it is a revision whose implementation has completed.
/// Unblock restores `in_review` rather than `todo` for these rows.
pub(crate) fn delivered_or_completed(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(primary_pr_awaits_review(conn, work_item_id)? || revision_implementation_completed(conn, work_item_id)?)
}

/// The members of `ids` for which [`primary_pr_awaits_review`] or
/// [`revision_implementation_completed`] is true, read with one statement.
pub(crate) fn delivered_or_completed_among<S: AsRef<str>>(conn: &Connection, ids: &[S]) -> Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let sql = format!(
        "SELECT item.id, item.kind, item.pr_url, {}
         FROM tasks item WHERE item.id IN (SELECT value FROM json_each(?1))",
        latest_revision_implementation_status_sql("item.id")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([id_array(ids)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut held = HashSet::new();
    for row in rows {
        let (id, kind, pr_url, revision_status) = row?;
        let kind: TaskKind = kind
            .parse()
            .map_err(|_| anyhow::anyhow!("unknown task kind in DB row {id}: {kind}"))?;
        if owns_delivered_pr(&kind, pr_url.as_deref()) || revision_status.as_deref() == Some("completed") {
            held.insert(id);
        }
    }
    Ok(held)
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn dispatch_admission_facts(&self, work_item_id: &str) -> Result<DispatchAdmissionFacts> {
        let conn = self.connect()?;
        dispatch_admission_facts_on(&conn, work_item_id)
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read the persisted interactive-pool concurrency cap (see
    /// [`dispatch_concurrency_limit`]). The app uses this to seed the
    /// coordinator at startup; automatic reconcile uses the same read.
    pub fn dispatch_concurrency_limit(&self) -> Result<usize> {
        let conn = self.connect()?;
        dispatch_concurrency_limit(&conn)
    }

    /// Promote queued automatic executions — and mint executions for eligible
    /// overflow tasks that have none — into the `ready` queue up to `limit`
    /// admitted main-pool executions, in normal dispatch order, and return
    /// how many rows became ready.
    ///
    /// Automatic reconcile does not insert a row when minting it would exceed
    /// the interactive concurrency cap. This is the release half: the
    /// coordinator calls it on every drain pass with its live cap, so a slot
    /// freed by a completed run admits the next item, and a raised cap
    /// admits the backlog immediately. A later higher-class item can displace
    /// an unstarted lower-class `ready` row so dispatch order is preserved.
    /// Each candidate goes back through the ordinary per-item reconcile,
    /// which re-checks dependencies, parks, deferrals, and the cap.
    pub fn admit_queued_executions(&self, limit: usize) -> Result<usize> {
        {
            let conn = self.connect()?;
            if !admission_pass_needed(&conn)? {
                return Ok(0);
            }
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        with_main_pool_occupancy_memo(|| {
            let candidates: Vec<String> = {
                let sql = pending_admission_candidate_sql();
                let mut stmt = tx.prepare(&sql)?;
                stmt.query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut pending = PendingEvents::new();
            let mut result = ExecutionReconcileResult::default();
            for work_item_id in candidates {
                let Some(task) = query_task(&tx, &work_item_id)? else {
                    continue;
                };
                // A queued row (including one left by gate-clear with autostart
                // off) must still be admitted. Unminted overflow still honours
                // the ordinary automatic-start gate.
                let latest = query_latest_execution_for_work_item(&tx, &work_item_id)?;
                let queued = latest
                    .as_ref()
                    .is_some_and(|execution| execution.status == ExecutionStatus::Queued);
                if !queued && !task_accepts_execution(&task) {
                    continue;
                }
                // Displacement must not stick when this candidate does not
                // actually mint a ready row (no parent PR, parked, and so on).
                // A savepoint rolls the demotion back so the victim keeps its
                // slot instead of oscillating with an unused one. Candidate
                // events stay off the outer pending set until the mint lands.
                let occupancy_before = occupancy_memo_snapshot();
                let created_len = result.created.len();
                let updated_len = result.updated.len();
                let mut candidate_pending = PendingEvents::new();
                tx.execute_batch("SAVEPOINT admit_one")?;
                // Dispatch order puts every critical row first, and critical work
                // is exempt from the cap. Once the cap is full, try to displace a
                // lower-class unstarted ready row; if none exists, stop.
                let displaced = if task.priority != crate::critical_priority::PRIORITY_CRITICAL
                    && admitted_main_pool_count(&tx)? >= limit
                {
                    if displace_lower_class_ready(&mut candidate_pending, &tx, &work_item_id)?.is_none() {
                        tx.execute_batch("ROLLBACK TO SAVEPOINT admit_one; RELEASE SAVEPOINT admit_one")?;
                        restore_occupancy_memo(occupancy_before);
                        break;
                    }
                    true
                } else {
                    false
                };
                let kind = execution_kind_for_work_item(&tx, &work_item_id)?;
                if kind == ExecutionKind::RevisionImplementation {
                    crate::dispatch_helpers::reconcile_revision_execution_with_limit(
                        &mut candidate_pending,
                        &tx,
                        &mut result,
                        &task,
                        Some(limit),
                    )?;
                } else {
                    // Project ordinal order is not in the `blocks` graph: the
                    // ordinary reconcile holds every project task but the first
                    // incomplete one at `waiting_dependency`. Reproduce that
                    // verdict here so admission can never jump the queue.
                    let desired_status = if matches!(task.kind, TaskKind::ProjectTask | TaskKind::Design)
                        && task.status != TaskStatus::Active
                        && crate::queued_wait::project_order_head(&tx, &task)?.is_some()
                    {
                        ExecutionStatus::WaitingDependency
                    } else {
                        ExecutionStatus::Ready
                    };
                    crate::dispatch_helpers::reconcile_work_item_execution_with_limit(
                        &tx,
                        &mut result,
                        &work_item_id,
                        kind,
                        desired_status,
                        Some(limit),
                    )?;
                }
                let minted_ready = result.created[created_len..]
                    .iter()
                    .chain(result.updated[updated_len..].iter())
                    .any(|execution| {
                        execution.work_item_id == work_item_id && execution.status == ExecutionStatus::Ready
                    });
                if displaced && !minted_ready {
                    tx.execute_batch("ROLLBACK TO SAVEPOINT admit_one; RELEASE SAVEPOINT admit_one")?;
                    restore_occupancy_memo(occupancy_before);
                    result.created.truncate(created_len);
                    result.updated.truncate(updated_len);
                    continue;
                }
                tx.execute_batch("RELEASE SAVEPOINT admit_one")?;
                pending.append(candidate_pending);
            }
            for execution in result.created.iter_mut().chain(result.updated.iter_mut()) {
                *execution = apply_admission_wait(&tx, execution.clone())?;
            }
            let promoted = result
                .created
                .iter()
                .chain(result.updated.iter())
                .filter(|execution| execution.status == ExecutionStatus::Ready)
                .count();
            commit_and_publish(tx, pending, self.event_bus())?;
            Ok(promoted)
        })
    }
}

/// Admission facts read using an existing connection.
pub(crate) fn dispatch_admission_facts_on(conn: &Connection, work_item_id: &str) -> Result<DispatchAdmissionFacts> {
    struct RawFacts {
        resolved_work_item_id: String,
        ineligible_reason: Option<String>,
        churn_guard_parked: bool,
        autostart_disabled: bool,
        deliberate_parked: bool,
        kind: Option<ExecutionKind>,
        is_critical: bool,
    }
    let raw = {
        let resolved_work_item_id =
            resolve_friendly_work_item_id(conn, work_item_id)?.unwrap_or_else(|| work_item_id.to_owned());

        if !resolved_work_item_id.starts_with("task_") {
            // Projects/products never carry an execution lifecycle.
            RawFacts {
                resolved_work_item_id: resolved_work_item_id.clone(),
                ineligible_reason: Some(format!("{resolved_work_item_id} is not a dispatchable work item")),
                churn_guard_parked: false,
                autostart_disabled: false,
                deliberate_parked: false,
                kind: None,
                is_critical: false,
            }
        } else {
            struct TaskAdmissionRow {
                status: String,
                archived_reason: Option<String>,
                autostart: i64,
                deleted: i64,
                priority: String,
                dispatch_failed_reason: Option<String>,
            }
            let row = conn
                    .query_row(
                        "SELECT status, archived_reason, autostart, deleted_at IS NOT NULL, priority, dispatch_failed_reason FROM tasks WHERE id = ?1",
                        params![resolved_work_item_id],
                        |row| {
                            Ok(TaskAdmissionRow {
                                status: row.get(0)?,
                                archived_reason: row.get(1)?,
                                autostart: row.get(2)?,
                                deleted: row.get(3)?,
                                priority: row.get(4)?,
                                dispatch_failed_reason: row.get(5)?,
                            })
                        },
                    )
                    .optional()?;
            let Some(TaskAdmissionRow {
                status: status_str,
                archived_reason,
                autostart,
                deleted,
                priority,
                dispatch_failed_reason,
            }) = row
            else {
                return Ok(DispatchAdmissionFacts::builder()
                    .resolved_work_item_id(resolved_work_item_id.clone())
                    .ineligible_reason(format!("unknown work item: {resolved_work_item_id}"))
                    .build());
            };
            let status: TaskStatus = status_str.parse().map_err(|e: String| anyhow::anyhow!(e))?;
            let bounced_todo_with_pr = status == TaskStatus::Todo && dispatch_failed_reason.is_some();
            // Shares `status_ineligibility` with
            // `request_execution_in_tx_with_live_check` (see its doc)
            // so this read-only evaluator can never diverge from what
            // the mutating request path actually enforces on the
            // status axis.
            let ineligible_reason =
                if let Some(ineligibility) = status_ineligibility(&status, archived_reason.as_deref(), deleted != 0) {
                    Some(match ineligibility {
                        StatusIneligibility::Deleted => format!("{resolved_work_item_id} is deleted"),
                        StatusIneligibility::Terminal {
                            status,
                            archived_reason,
                        } => {
                            let reason_suffix = archived_reason.map(|r| format!(" — {r}")).unwrap_or_default();
                            format!(
                                "{resolved_work_item_id} is `{status}`{reason_suffix} — terminal work items \
                                 cannot be dispatched"
                            )
                        }
                    })
                } else if let Some(refusal) = parking::unpark_first_refusal(conn, &resolved_work_item_id)? {
                    Some(refusal.to_string())
                } else if !bounced_todo_with_pr
                    && primary_pr_awaits_review(conn, &resolved_work_item_id)?
                    && !crate::project_plans::bound_pr_owes_a_run(conn, &resolved_work_item_id)?
                    && query_live_execution_for_work_item(conn, &resolved_work_item_id)?.is_none()
                    && query_latest_execution_for_work_item(conn, &resolved_work_item_id)?
                        .is_none_or(|execution| execution.status.is_terminal())
                {
                    Some("Work already has a bound PR; use a revision to change it".into())
                } else if work_item_is_human_driven(conn, &resolved_work_item_id)? {
                    Some(format!(
                        "{resolved_work_item_id} is human-driven — no agent worker will run"
                    ))
                } else {
                    // Mirrors the request path's unresolved-repo bail
                    // (`dispatch_helpers::request_execution_in_tx_with_live_check`)
                    // so this evaluator can't report `would_dispatch: true`
                    // for an item the mutating request would then reject —
                    // read-only, so unlike that path this never records the
                    // sticky repo-unresolved attention item itself.
                    match resolve_repo_for_work_item(conn, &resolved_work_item_id)? {
                        Some(_) => None,
                        None => {
                            let label = repo_unresolved_kind_label(conn, &resolved_work_item_id)?;
                            Some(repo_unresolved_attention_body(&resolved_work_item_id, label))
                        }
                    }
                };
            // Two representations, one per caller: `orphan_sweep` bounces
            // an `active` task straight to `dispatch_failed_reason =
            // 'churn_guard'` (see `WorkDb::bounce_churn_guard_parked_to_backlog`),
            // while `pr_review_recovery` still files the
            // `churn_guard_parked` attention item for an `in_review` task
            // (Backlog is not a meaningful bounce target for a task with
            // an open PR under review). Checking both keeps this
            // informational-only fact accurate for either source — see
            // `docs/designs/dispatch-halt-state-vs-attention-items.md`.
            let churn_guard_parked: i64 = conn.query_row(
                "SELECT
                        (SELECT COUNT(*) FROM tasks
                          WHERE id = ?1 AND dispatch_failed_reason = ?3)
                        + (SELECT COUNT(*) FROM work_attention_items
                            WHERE work_item_id = ?1 AND kind = ?2 AND status = 'open')",
                params![
                    resolved_work_item_id,
                    CHURN_GUARD_PARKED_ATTENTION_KIND,
                    CHURN_GUARD_DISPATCH_FAILED_REASON
                ],
                |row| row.get(0),
            )?;
            let autostart_disabled = autostart == 0 && status == TaskStatus::Todo;
            let deliberate_parked = work_item_is_deliberately_parked(conn, &resolved_work_item_id)?;
            // Mirrors the request path's own idempotency/re-dispatch
            // guard (`request_execution_in_tx_with_live_check`'s
            // "governing" execution): a non-terminal execution already
            // present for this work item — notably a `ready`
            // `pr_review` execution — is REUSED rather than a fresh one
            // being created, so its own kind (not the task's kind-
            // derived hypothetical fresh-execution kind) is what
            // actually governs pool routing and the operator-pause
            // review exemption. Falls back to the fresh-execution kind
            // when no non-terminal execution exists yet.
            let live = query_live_execution_for_work_item(conn, &resolved_work_item_id)?;
            let latest = query_latest_execution_for_work_item(conn, &resolved_work_item_id)?;
            let governing = live.or(latest).filter(|e| !e.status.is_terminal());
            let kind = match governing {
                Some(execution) => execution.kind,
                None => execution_kind_for_work_item(conn, &resolved_work_item_id)?,
            };
            RawFacts {
                resolved_work_item_id,
                ineligible_reason,
                churn_guard_parked: churn_guard_parked > 0,
                autostart_disabled,
                deliberate_parked,
                kind: Some(kind),
                is_critical: critical_priority::is_critical(&priority),
            }
        }
    };

    let unmet_dependencies = if raw.ineligible_reason.is_none() {
        deps::gating_prereqs_for(conn, &raw.resolved_work_item_id)?
    } else {
        Vec::new()
    };
    let (exempt_from_operator_pause, targets_main_pool) = pause_exemption_facts(raw.kind, || {
        matches!(
            crate::automations::source_automation_id_on(conn, &raw.resolved_work_item_id),
            Ok(Some(_))
        )
    });
    Ok(DispatchAdmissionFacts::builder()
        .resolved_work_item_id(raw.resolved_work_item_id)
        .maybe_ineligible_reason(raw.ineligible_reason)
        .unmet_dependencies(unmet_dependencies)
        .churn_guard_parked(raw.churn_guard_parked)
        .autostart_disabled(raw.autostart_disabled)
        .deliberate_parked(raw.deliberate_parked)
        .targets_main_pool(targets_main_pool)
        .is_critical(raw.is_critical)
        .exempt_from_operator_pause(exempt_from_operator_pause)
        .build())
}

/// `(exempt_from_operator_pause, targets_main_pool)` for an item whose
/// governing execution kind is `kind`. The single decision both the per-item
/// admission facts and the set-based [`PersistedPause::held_among`] use, so
/// the two cannot drift. `from_automation` is only asked when it matters.
fn pause_exemption_facts(kind: Option<ExecutionKind>, from_automation: impl FnOnce() -> bool) -> (bool, bool) {
    let exempt = kind == Some(ExecutionKind::PrReview);
    let targets_main_pool = match kind {
        Some(kind) => kind != ExecutionKind::PrReview && kind != ExecutionKind::AutomationTriage && !from_automation(),
        None => false,
    };
    (exempt, targets_main_pool)
}

/// The persisted dispatch pause, read once for any number of items.
pub(crate) struct PersistedPause {
    /// An operator pause whose scope leaves reviews running: the only pause
    /// coordinator admission exempts any work from.
    overridable: bool,
}

impl PersistedPause {
    /// The pause in force, or `None` when dispatch is running.
    pub(crate) fn load(conn: &Connection) -> Result<Option<Self>> {
        use boss_engine_storage_values::dispatch_pause::*;
        let metadata = |key: &str| -> Result<Option<String>> {
            Ok(conn
                .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |r| r.get(0))
                .optional()?)
        };
        if metadata(METADATA_KEY_DISPATCH_PAUSED)?.as_deref() != Some("1") {
            return Ok(None);
        }
        let origin = metadata(METADATA_KEY_DISPATCH_PAUSE_ORIGIN)?;
        let scope = metadata(METADATA_KEY_DISPATCH_PAUSE_SCOPE)?;
        Ok(Some(Self {
            overridable: persisted_origin_is_operator(origin.as_deref())
                && !resolve_persisted_pause_scope(scope.as_deref(), origin.as_deref()).holds_reviews(),
        }))
    }

    /// Whether this pause holds `id`, with the same exemptions as coordinator
    /// admission. The per-item reference [`Self::held_among`] is tested against
    /// on the seeded board, so it is built only with the scale tests.
    #[cfg(test)]
    pub(crate) fn holds(&self, conn: &Connection, id: &str) -> Result<bool> {
        use boss_engine_storage_values::dispatch_pause::exempts_work;
        if !self.overridable {
            return Ok(true);
        }
        let facts = dispatch_admission_facts_on(conn, id)?;
        Ok(!exempts_work(
            self.overridable,
            facts.exempt_from_operator_pause,
            facts.targets_main_pool && facts.is_critical,
        ))
    }

    /// The ids of `tasks` this pause holds: [`Self::holds`] for each, from a
    /// fixed number of statements however many there are. Only an overridable
    /// pause exempts anything, so only then are the governing execution kinds
    /// and automation sources read, once for the whole set.
    pub(crate) fn held_among(&self, conn: &Connection, tasks: &[&Task]) -> Result<HashSet<String>> {
        use boss_engine_storage_values::dispatch_pause::exempts_work;
        if !self.overridable || tasks.is_empty() {
            return Ok(tasks.iter().map(|task| task.id.clone()).collect());
        }
        let ids: Vec<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
        let ids_json = crate::query_ensure::id_array(&ids);

        // The governing execution of `dispatch_admission_facts_on`: the
        // newest live run, else the newest run if it is not terminal.
        let mut stmt = conn.prepare(
            "SELECT e.work_item_id, e.kind, e.status
             FROM json_each(?1) item
             JOIN work_executions e ON e.work_item_id = item.value
             WHERE e.kind <> 'progression'
             ORDER BY e.work_item_id, e.created_at DESC, e.id DESC",
        )?;
        let mut live: HashMap<String, ExecutionKind> = HashMap::new();
        let mut latest: HashMap<String, (ExecutionKind, ExecutionStatus)> = HashMap::new();
        let mut rows = stmt.query([&ids_json])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let kind_raw: String = row.get(1)?;
            let kind = kind_raw.parse::<ExecutionKind>().map_err(|e| anyhow::anyhow!("{e}"))?;
            let status_raw: String = row.get(2)?;
            let status = status_raw
                .parse::<ExecutionStatus>()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if status.is_live() {
                live.entry(id.clone()).or_insert(kind.clone());
            }
            latest.entry(id).or_insert((kind, status));
        }
        let mut stmt = conn.prepare(
            "SELECT t.id FROM json_each(?1) item
             JOIN tasks t ON t.id = item.value
             WHERE t.deleted_at IS NULL AND t.source_automation_id IS NOT NULL",
        )?;
        let from_automation: HashSet<String> = stmt
            .query_map([&ids_json], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;

        Ok(tasks
            .iter()
            .filter(|task| {
                let governing = live.get(&task.id).or_else(|| {
                    latest
                        .get(&task.id)
                        .filter(|(_, status)| !status.is_terminal())
                        .map(|(k, _)| k)
                });
                let kind = match governing {
                    Some(kind) => kind.clone(),
                    None => crate::exec_status_helpers::execution_kind_for_task_kind(&task.kind),
                };
                let (review, targets_main) = pause_exemption_facts(Some(kind), || from_automation.contains(&task.id));
                !exempts_work(
                    self.overridable,
                    review,
                    targets_main && critical_priority::is_critical(&task.priority),
                )
            })
            .map(|task| task.id.clone())
            .collect())
    }
}

#[cfg(test)]
mod churn_guard_parked_fact_tests {
    use crate::test_support::*;

    /// `orphan_sweep`'s representation: `dispatch_failed_reason =
    /// 'churn_guard'` on the task row, no attention item.
    #[test]
    fn true_via_dispatch_failed_reason() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        db.bounce_churn_guard_parked_to_backlog(
            &work_item_id,
            "orphan_sweep",
            3,
            &[],
            "terminal executions",
            crate::ChurnTrip::Window,
        );

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(facts.churn_guard_parked);
    }

    /// `pr_review_recovery`'s representation: an open `churn_guard_parked`
    /// attention item, task status untouched.
    #[test]
    fn true_via_open_attention_item() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        db.file_churn_guard_parked_attention(
            &work_item_id,
            "pr_review_recovery",
            3,
            &[],
            "terminal pr_review executions",
        );

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(facts.churn_guard_parked);
    }

    /// Neither representation present: not reported as parked.
    #[test]
    fn false_when_neither_representation_present() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(!facts.churn_guard_parked);
    }
}

#[cfg(test)]
mod deliberate_parked_fact_tests {
    use crate::test_support::*;
    use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, RunDoneOutcome};

    fn stamp_run_done_outcome(db: &crate::WorkDb, execution_id: &str, outcome: &str) {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET run_done_outcome = ?2 WHERE id = ?1",
                rusqlite::params![execution_id, outcome],
            )
            .unwrap();
    }

    fn abandoned_execution(db: &crate::WorkDb, work_item_id: &str) -> String {
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Abandoned)
                .build(),
        )
        .unwrap()
        .id
    }

    /// Durable signal: the latest execution declared `blocked`.
    #[test]
    fn true_via_latest_run_done_outcome_blocked() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let execution_id = abandoned_execution(&db, &work_item_id);
        stamp_run_done_outcome(&db, &execution_id, RunDoneOutcome::Blocked.as_str());

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(facts.deliberate_parked);
    }

    /// Nudge-breaker park never stamps `run_done_outcome`; the open
    /// attention item is the other representation of the same fact.
    #[test]
    fn true_via_open_park_attention_without_column() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let execution_id = abandoned_execution(&db, &work_item_id);
        db.create_attention_item(boss_protocol::CreateAttentionItemInput {
            execution_id: Some(execution_id),
            work_item_id: None,
            kind: boss_engine_storage_values::attention_kinds::NUDGE_BREAKER_ATTENTION_KIND.to_owned(),
            status: None,
            title: "nudge breaker parked".to_owned(),
            body_markdown: "parked".to_owned(),
            resolved_at: None,
        })
        .unwrap();

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(facts.deliberate_parked);
    }

    /// An older blocked declaration must not park a later execution that
    /// did not declare blocked — operator start mints a new latest row.
    /// Production always files an open `run_done_declared_blocked`
    /// attention item alongside the column stamp, so this also pins that
    /// the attention half of the fact is scoped to the latest execution,
    /// not "any execution of this work item, ever": without that scoping
    /// the open item on `older` alone would keep `deliberate_parked` true
    /// forever, even though the column half already says otherwise.
    #[test]
    fn false_when_only_an_older_execution_declared_blocked() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let older = abandoned_execution(&db, &work_item_id);
        stamp_run_done_outcome(&db, &older, RunDoneOutcome::Blocked.as_str());
        db.create_attention_item(boss_protocol::CreateAttentionItemInput {
            execution_id: Some(older.clone()),
            work_item_id: None,
            kind: boss_engine_storage_values::attention_kinds::RUN_DONE_BLOCKED_ATTENTION_KIND.to_owned(),
            status: None,
            title: "Run ended: worker declared itself blocked".to_owned(),
            body_markdown: "blocked".to_owned(),
            resolved_at: None,
        })
        .unwrap();
        let _newer = abandoned_execution(&db, &work_item_id);

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(!facts.deliberate_parked);
    }

    #[test]
    fn false_when_latest_declared_delivered() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let execution_id = abandoned_execution(&db, &work_item_id);
        stamp_run_done_outcome(&db, &execution_id, RunDoneOutcome::Delivered.as_str());

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(!facts.deliberate_parked);
    }

    #[test]
    fn false_when_neither_column_nor_open_attention() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let _execution_id = abandoned_execution(&db, &work_item_id);

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(!facts.deliberate_parked);
    }

    #[test]
    fn false_when_latest_row_is_completed_progression_question_after_failed_worker() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let worker = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&work_item_id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Failed)
                    .build(),
            )
            .unwrap();
        stamp_run_done_outcome(&db, &worker.id, RunDoneOutcome::Blocked.as_str());
        let prog = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&work_item_id)
                    .kind(ExecutionKind::Progression)
                    .status(ExecutionStatus::Completed)
                    .build(),
            )
            .unwrap();
        stamp_run_done_outcome(&db, &prog.id, RunDoneOutcome::Blocked.as_str());

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        assert!(
            !facts.deliberate_parked,
            "a completed progression question run must not mark the work item deliberately parked"
        );
    }
}

#[cfg(test)]
mod owner_park_admission_tests {
    use crate::WorkDbTestCreators;
    use crate::test_support::*;
    use boss_protocol::{CreateProjectInput, CreateTaskInput, LAST_STATUS_ACTOR_HUMAN};

    fn request_refusal(db: &crate::WorkDb, work_item_id: &str) -> String {
        db.request_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(work_item_id)
                .build(),
        )
        .unwrap_err()
        .to_string()
    }

    #[test]
    fn admission_agrees_with_request_execution_for_a_directly_parked_task() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_test_chore_manual(&db, &product_id, "parked start").id;
        db.park_work_item_as_actor(&work_item_id, true, Some("not now"), LAST_STATUS_ACTOR_HUMAN)
            .unwrap();

        let facts = db.dispatch_admission_facts(&work_item_id).unwrap();
        let request = request_refusal(&db, &work_item_id);
        let reason = facts.ineligible_reason.expect("parked row is ineligible");
        assert_eq!(reason, request);
        assert!(reason.contains("un-park it first"), "{reason}");
    }

    #[test]
    fn admission_agrees_with_request_execution_for_a_child_of_a_parked_project() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let project_id = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&product_id)
                    .name("Parked project")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap()
            .id;
        let child = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(&product_id)
                    .project_id(&project_id)
                    .name("child")
                    .autostart(false)
                    .build(),
            )
            .unwrap()
            .id;
        db.park_work_item_as_actor(&project_id, true, Some("focus elsewhere"), LAST_STATUS_ACTOR_HUMAN)
            .unwrap();

        let facts = db.dispatch_admission_facts(&child).unwrap();
        let request = request_refusal(&db, &child);
        let reason = facts.ineligible_reason.expect("project-parked child is ineligible");
        assert_eq!(reason, request);
        assert!(
            reason.contains(&format!("because project {project_id} is parked")),
            "{reason}"
        );
    }
}

#[cfg(test)]
mod automatic_admission_tests {
    use crate::WorkDbTestCreators;
    use crate::test_support::{
        create_test_chore, create_test_chore_manual, create_test_product, open_db, request_manual_execution,
    };
    use boss_protocol::{
        CreateProjectInput, CreateRevisionInput, CreateTaskInput, DispatchFocus, DispatchFocusTargetKind,
        ExecutionKind, ExecutionStatus, LAST_STATUS_ACTOR_HUMAN, RequestExecutionInput, WorkItemPatch,
    };

    fn set_concurrency_limit(db: &crate::WorkDb, limit: usize) {
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![
                    crate::dispatch_admission::METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT,
                    limit.to_string()
                ],
            )
            .unwrap();
    }

    fn execution_statuses(db: &crate::WorkDb, work_item_id: &str) -> Vec<ExecutionStatus> {
        db.list_executions(Some(work_item_id))
            .unwrap()
            .into_iter()
            .map(|execution| execution.status)
            .collect()
    }

    fn count_status(statuses: &[Vec<ExecutionStatus>], wanted: ExecutionStatus) -> usize {
        statuses.iter().flatten().filter(|status| **status == wanted).count()
    }

    #[test]
    fn automatic_reconcile_queues_beyond_the_cap_and_admits_as_slots_free() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 2);
        let chores: Vec<_> = (0..5)
            .map(|index| create_test_chore(&db, &product.id, format!("chore {index}")))
            .collect();

        db.reconcile_product_executions(&product.id).unwrap();
        let statuses: Vec<_> = chores.iter().map(|chore| execution_statuses(&db, &chore.id)).collect();
        assert_eq!(count_status(&statuses, ExecutionStatus::Ready), 2);
        assert_eq!(count_status(&statuses, ExecutionStatus::Queued), 0);
        assert_eq!(statuses.iter().filter(|row| row.is_empty()).count(), 3);

        let overflow = chores
            .iter()
            .find(|chore| execution_statuses(&db, &chore.id).is_empty())
            .expect("an overflow chore");
        let overflow_wait = db.get_task_runtime(&overflow.id).unwrap();
        assert_eq!(
            overflow_wait.dispatch_wait_reason.as_deref(),
            Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_INTERACTIVE_CAP)
        );

        // A pass with no free slot leaves the overflow unminted.
        assert_eq!(db.admit_queued_executions(2).unwrap(), 0);
        let statuses: Vec<_> = chores.iter().map(|chore| execution_statuses(&db, &chore.id)).collect();
        assert_eq!(count_status(&statuses, ExecutionStatus::Ready), 2);
        assert_eq!(statuses.iter().filter(|row| row.is_empty()).count(), 3);

        // Freeing one slot mints exactly one overflow row on the next pass.
        let ready_execution = chores
            .iter()
            .find_map(|chore| {
                db.list_executions(Some(&chore.id))
                    .unwrap()
                    .into_iter()
                    .find(|execution| execution.status == ExecutionStatus::Ready)
            })
            .expect("a ready execution");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'cancelled' WHERE id = ?1",
                [&ready_execution.id],
            )
            .unwrap();
        assert_eq!(db.admit_queued_executions(2).unwrap(), 1);
        let statuses: Vec<_> = chores.iter().map(|chore| execution_statuses(&db, &chore.id)).collect();
        assert_eq!(count_status(&statuses, ExecutionStatus::Ready), 2);
        assert_eq!(count_status(&statuses, ExecutionStatus::Queued), 0);
        assert_eq!(count_status(&statuses, ExecutionStatus::Cancelled), 1);
        assert_eq!(statuses.iter().filter(|row| row.is_empty()).count(), 2);
    }

    #[test]
    fn admission_mints_a_park_cancelled_row_after_a_slot_frees() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        let target = create_test_chore(&db, &product.id, "parked then released");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &target.id), vec![ExecutionStatus::Ready]);

        db.park_work_item_as_actor(&target.id, true, Some("not now"), LAST_STATUS_ACTOR_HUMAN)
            .unwrap();
        assert_eq!(execution_statuses(&db, &target.id), vec![ExecutionStatus::Cancelled]);

        let filler = create_test_chore(&db, &product.id, "filler");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &filler.id), vec![ExecutionStatus::Ready]);

        db.park_work_item_as_actor(&target.id, false, None, LAST_STATUS_ACTOR_HUMAN)
            .unwrap();
        db.reconcile_item_execution(&target.id).unwrap();
        assert_eq!(
            execution_statuses(&db, &target.id),
            vec![ExecutionStatus::Cancelled],
            "un-parking at the cap leaves the park cancel in place"
        );

        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'cancelled' WHERE work_item_id = ?1",
                [&filler.id],
            )
            .unwrap();
        assert_eq!(db.admit_queued_executions(1).unwrap(), 1);
        let statuses = execution_statuses(&db, &target.id);
        assert!(
            statuses.contains(&ExecutionStatus::Ready),
            "admission must mint the un-parked item once a slot is free: {statuses:?}"
        );
        assert!(
            statuses.contains(&ExecutionStatus::Cancelled),
            "the park cancel stays in history: {statuses:?}"
        );
    }

    #[test]
    fn admission_does_not_jump_a_projects_ordinal_order() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Sequenced project")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        let first = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("First")
                    .autostart(true)
                    .build(),
            )
            .unwrap();
        let second = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("Second")
                    .autostart(true)
                    .build(),
            )
            .unwrap();
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &first.id), vec![ExecutionStatus::Ready]);
        assert_eq!(
            execution_statuses(&db, &second.id),
            vec![ExecutionStatus::WaitingDependency]
        );

        // Simulate a cap having parked the later task's row as `queued`.
        // Admission must restore the ordinal verdict, not jump the queue.
        let second_execution = db.list_executions(Some(&second.id)).unwrap().remove(0);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'queued' WHERE id = ?1",
                [&second_execution.id],
            )
            .unwrap();
        db.admit_queued_executions(8).unwrap();
        assert_eq!(
            execution_statuses(&db, &second.id),
            vec![ExecutionStatus::WaitingDependency]
        );
        assert_eq!(execution_statuses(&db, &first.id), vec![ExecutionStatus::Ready]);

        // Once the first task is done, the next pass admits the second.
        db.update_work_item(&first.id, WorkItemPatch::builder().status("done").build())
            .unwrap();
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &second.id), vec![ExecutionStatus::Ready]);
        assert_eq!(
            db.list_executions(Some(&second.id)).unwrap()[0].kind,
            ExecutionKind::TaskImplementation
        );
    }

    #[test]
    fn explicit_cli_start_promotes_a_budget_queued_row() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        let first = create_test_chore(&db, &product.id, "first");
        let second = create_test_chore(&db, &product.id, "second");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &first.id), vec![ExecutionStatus::Ready]);
        assert!(execution_statuses(&db, &second.id).is_empty());

        let queued = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&second.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Queued)
                    .build(),
            )
            .unwrap();
        crate::dispatch_admission::stamp_interactive_cap_wait(&db.connect().unwrap(), &queued.id).unwrap();
        let started = request_manual_execution(&db, &second.id);
        assert_eq!(started.id, queued.id);
        assert_eq!(started.status, ExecutionStatus::Ready);
        assert!(started.dispatch_wait_reason.is_none());
    }

    #[test]
    fn explicit_board_start_claims_a_budget_queued_row() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        let first = create_test_chore(&db, &product.id, "first");
        let second = create_test_chore(&db, &product.id, "second");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &first.id), vec![ExecutionStatus::Ready]);

        let queued = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&second.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Queued)
                    .build(),
            )
            .unwrap();
        let prepared = db
            .prepare_board_execution(
                RequestExecutionInput::builder()
                    .work_item_id(&second.id)
                    .explicit_start(true)
                    .build(),
                |_| false,
            )
            .unwrap();
        assert_eq!(prepared.execution.id, queued.id);
        assert_eq!(prepared.execution.status, ExecutionStatus::Claimed);
        assert!(prepared.claimed);
        assert!(prepared.execution.dispatch_wait_reason.is_none());
    }

    #[test]
    fn backed_off_ready_rows_do_not_fill_the_admission_budget() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 2);
        let held: Vec<_> = (0..2)
            .map(|index| create_test_chore(&db, &product.id, format!("held {index}")))
            .collect();
        db.reconcile_product_executions(&product.id).unwrap();
        for chore in &held {
            let execution = db.list_executions(Some(&chore.id)).unwrap().remove(0);
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET dispatch_not_before = '9999999999' WHERE id = ?1",
                    [&execution.id],
                )
                .unwrap();
        }
        let eligible = create_test_chore(&db, &product.id, "eligible");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &eligible.id), vec![ExecutionStatus::Ready]);
    }

    #[test]
    fn out_of_focus_ready_rows_do_not_fill_the_admission_budget() {
        let (_dir, db) = open_db();
        let focused_product = create_test_product(&db);
        let other_product = create_test_product(&db);
        set_concurrency_limit(&db, 2);
        let mut focus = DispatchFocus::default();
        focus.insert(DispatchFocusTargetKind::Product, focused_product.id.clone());
        db.save_dispatch_focus(&focus).unwrap();
        let held: Vec<_> = (0..2)
            .map(|index| create_test_chore(&db, &other_product.id, format!("held {index}")))
            .collect();
        db.reconcile_product_executions(&other_product.id).unwrap();
        assert_eq!(
            held.iter()
                .map(|chore| execution_statuses(&db, &chore.id))
                .filter(|row| row == &vec![ExecutionStatus::Ready])
                .count(),
            2
        );
        let eligible = create_test_chore(&db, &focused_product.id, "in focus");
        db.reconcile_product_executions(&focused_product.id).unwrap();
        assert_eq!(execution_statuses(&db, &eligible.id), vec![ExecutionStatus::Ready]);
    }

    #[test]
    fn later_higher_class_work_displaces_unstarted_lower_class_ready() {
        struct OpenPr;
        impl crate::PrStateChecker for OpenPr {
            fn check(&self, _pr_url: &str) -> anyhow::Result<crate::PrOpenState> {
                Ok(crate::PrOpenState::Open)
            }
        }

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        let parent = create_test_chore(&db, &product.id, "parent");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &parent.id), vec![ExecutionStatus::Ready]);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/99' WHERE id = ?1",
                [&parent.id],
            )
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&parent.id)
                    .name("CI fix")
                    .description("fix CI")
                    .created_via(format!("{}rem_1", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                    .autostart(true)
                    .build(),
                &OpenPr,
            )
            .unwrap();
        db.reconcile_product_executions(&product.id).unwrap();
        assert!(
            execution_statuses(&db, &revision.id).is_empty(),
            "overflow revision must not mint while the cap is full of chores"
        );
        assert_eq!(db.admit_queued_executions(1).unwrap(), 1);
        assert_eq!(execution_statuses(&db, &revision.id), vec![ExecutionStatus::Ready]);
        assert_eq!(execution_statuses(&db, &parent.id), vec![ExecutionStatus::Queued]);
    }

    #[test]
    fn high_priority_work_displaces_but_is_not_displaced_by_a_ci_fix() {
        struct OpenPr;
        impl crate::PrStateChecker for OpenPr {
            fn check(&self, _pr_url: &str) -> anyhow::Result<crate::PrOpenState> {
                Ok(crate::PrOpenState::Open)
            }
        }

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        let medium = create_test_chore(&db, &product.id, "medium");
        db.reconcile_product_executions(&product.id).unwrap();
        let high = create_test_chore(&db, &product.id, "high");
        set_task_priority(&db, &high.id, "high");

        let flag = crate::flags::HIGH_PRIORITY_DISPATCH_FIRST.name;
        db.set_metadata(flag, "false").unwrap();
        assert_eq!(db.admit_queued_executions(1).unwrap(), 0);
        db.set_metadata(flag, "true").unwrap();
        assert_eq!(db.admit_queued_executions(1).unwrap(), 1);
        assert_eq!(execution_statuses(&db, &high.id), vec![ExecutionStatus::Ready]);
        assert_eq!(execution_statuses(&db, &medium.id), vec![ExecutionStatus::Queued]);

        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/99' WHERE id = ?1",
                [&medium.id],
            )
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&medium.id)
                    .name("CI fix")
                    .description("fix CI")
                    .created_via(format!("{}rem_1", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                    .autostart(true)
                    .build(),
                &OpenPr,
            )
            .unwrap();
        assert_eq!(db.admit_queued_executions(1).unwrap(), 0);
        assert_eq!(execution_statuses(&db, &high.id), vec![ExecutionStatus::Ready]);
        assert!(execution_statuses(&db, &revision.id).is_empty());
    }

    #[test]
    fn admission_promotes_a_queued_row_with_autostart_off() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        let filler = create_test_chore(&db, &product.id, "filler");
        let gated = create_test_chore_manual(&db, &product.id, "autostart off");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &filler.id), vec![ExecutionStatus::Ready]);
        db.create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&gated.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();
        crate::dispatch_helpers::reconcile_work_item_execution(
            &db.connect().unwrap(),
            &mut boss_protocol::ExecutionReconcileResult::default(),
            &gated.id,
            ExecutionKind::ChoreImplementation,
            ExecutionStatus::Ready,
        )
        .unwrap();
        assert_eq!(execution_statuses(&db, &gated.id), vec![ExecutionStatus::Queued]);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'cancelled' WHERE work_item_id = ?1",
                [&filler.id],
            )
            .unwrap();
        assert_eq!(db.admit_queued_executions(1).unwrap(), 1);
        assert_eq!(execution_statuses(&db, &gated.id), vec![ExecutionStatus::Ready]);
    }

    #[test]
    fn admission_does_not_mint_implementation_beside_a_live_progression_run() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 8);
        let stuck = create_test_chore_manual(&db, &product.id, "stuck");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'todo', autostart = 1,
                        dispatch_failed_reason = 'cube_workspace_lease_failed'
                 WHERE id = ?1",
                [&stuck.id],
            )
            .unwrap();
        db.create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&stuck.id)
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
        assert_eq!(db.admit_queued_executions(8).unwrap(), 0);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
                [&stuck.id],
            )
            .unwrap();
        assert_eq!(db.admit_queued_executions(8).unwrap(), 0);
        let kinds: Vec<ExecutionKind> = db
            .list_executions(Some(&stuck.id))
            .unwrap()
            .into_iter()
            .map(|execution| execution.kind)
            .collect();
        assert_eq!(kinds, vec![ExecutionKind::Progression]);
    }

    fn set_task_priority(db: &crate::WorkDb, work_item_id: &str, priority: &str) {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET priority = ?2 WHERE id = ?1",
                rusqlite::params![work_item_id, priority],
            )
            .unwrap();
    }

    #[test]
    fn admission_prefers_high_priority_over_medium_and_low_when_the_cap_overflows() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        // Oldest first so FIFO would pick low, and TEXT DESC would pick medium
        // (`medium` > `low` > `high`). Numeric rank must pick high.
        let low = create_test_chore(&db, &product.id, "low");
        let medium = create_test_chore(&db, &product.id, "medium");
        let high = create_test_chore(&db, &product.id, "high");
        set_task_priority(&db, &low.id, "low");
        set_task_priority(&db, &medium.id, "medium");
        set_task_priority(&db, &high.id, "high");

        assert_eq!(db.admit_queued_executions(1).unwrap(), 1);
        assert_eq!(execution_statuses(&db, &high.id), vec![ExecutionStatus::Ready]);
        assert!(execution_statuses(&db, &medium.id).is_empty());
        assert!(execution_statuses(&db, &low.id).is_empty());
    }

    #[test]
    fn admission_does_not_remint_an_orphaned_revision_with_open_recovery_permanent() {
        struct OpenPr;
        impl crate::PrStateChecker for OpenPr {
            fn check(&self, _pr_url: &str) -> anyhow::Result<crate::PrOpenState> {
                Ok(crate::PrOpenState::Open)
            }
        }

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 8);
        let parent = create_test_chore(&db, &product.id, "parent");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/99' WHERE id = ?1",
                [&parent.id],
            )
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&parent.id)
                    .name("CI fix")
                    .description("fix CI")
                    .created_via(format!("{}rem_1", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                    .autostart(false)
                    .build(),
                &OpenPr,
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("DELETE FROM work_executions WHERE work_item_id = ?1", [&revision.id])
            .unwrap();
        db.create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Orphaned)
                .build(),
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision.id])
            .unwrap();
        db.upsert_work_item_attention(
            &revision.id,
            crate::ATTENTION_KIND_RECOVERY_PERMANENT,
            "Worker vanished",
            "permanent recovery hold",
        )
        .unwrap();

        assert_eq!(db.admit_queued_executions(8).unwrap(), 0);
        assert_eq!(execution_statuses(&db, &revision.id), vec![ExecutionStatus::Orphaned]);
    }

    #[test]
    fn automatic_paths_do_not_promote_a_queued_row_while_the_cap_is_full() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        let filler = create_test_chore(&db, &product.id, "filler");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &filler.id), vec![ExecutionStatus::Ready]);

        let overflow = create_test_chore(&db, &product.id, "overflow");
        let queued = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&overflow.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Queued)
                    .build(),
            )
            .unwrap();
        crate::dispatch_admission::stamp_interactive_cap_wait(&db.connect().unwrap(), &queued.id).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'active', updated_at = '0' WHERE id = ?1",
                [&overflow.id],
            )
            .unwrap();

        assert!(
            !db.list_orphan_active_candidates(0).unwrap().contains(&overflow.id),
            "a queued row is a capacity hold, not an orphan"
        );
        db.reconcile_active_dispatch(|_| false).unwrap();
        assert_eq!(execution_statuses(&db, &overflow.id), vec![ExecutionStatus::Queued]);
        assert_eq!(execution_statuses(&db, &filler.id), vec![ExecutionStatus::Ready]);

        let automatic = db
            .request_execution(RequestExecutionInput::builder().work_item_id(&overflow.id).build())
            .unwrap();
        assert_eq!(automatic.id, queued.id);
        assert_eq!(automatic.status, ExecutionStatus::Queued);
    }

    #[test]
    fn admission_does_not_displace_ready_work_for_a_revision_that_cannot_mint() {
        struct OpenPr;
        impl crate::PrStateChecker for OpenPr {
            fn check(&self, _pr_url: &str) -> anyhow::Result<crate::PrOpenState> {
                Ok(crate::PrOpenState::Open)
            }
        }

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        set_concurrency_limit(&db, 1);
        let parent = create_test_chore(&db, &product.id, "parent");
        db.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(execution_statuses(&db, &parent.id), vec![ExecutionStatus::Ready]);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/99' WHERE id = ?1",
                [&parent.id],
            )
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&parent.id)
                    .name("CI fix")
                    .description("fix CI")
                    .created_via(format!("{}rem_1", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                    .autostart(true)
                    .build(),
                &OpenPr,
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&parent.id])
            .unwrap();

        assert_eq!(db.admit_queued_executions(1).unwrap(), 0);
        assert_eq!(execution_statuses(&db, &parent.id), vec![ExecutionStatus::Ready]);
        assert!(
            execution_statuses(&db, &revision.id).is_empty(),
            "a revision whose chain root has no PR must not mint"
        );
    }
}
