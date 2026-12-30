//! Progression candidates: the single SQL definition of "this item is stuck,
//! nothing is working it, and an administrative agent should be spent on it".
//!
//! Design: `tools/boss/docs/designs/task-persistence-parking-and-autonomous-progression.md`
//! section 2.1. The sweep that mints progression executions, the stuck report's
//! progression buckets, and `bossctl dispatch diagnose` all read these views, so
//! they cannot disagree about what a candidate is.
//!
//! ## The views
//!
//! - `progression_candidate_clauses` has one row per open, non-deleted task and
//!   one `0/1` column per clause of section 2.1, plus the facts a reader needs
//!   to say *why* an item is or is not a candidate. `bossctl dispatch diagnose`
//!   reads this view.
//! - `progression_candidates` keeps the rows where every clause holds. The sweep
//!   reads this view.
//! - `progression_candidate_base` evaluates every clause except dependency
//!   health. Clause 4 expands open task and project prerequisites from each
//!   dependent item by index, walking transitively to detect cycles and
//!   identifying ordinary unfinished waits without scanning retained edges.
//!   It does not depend on a prerequisite's progression candidacy or age.
//! - `progression_chain_roots`, `progression_family_keys`,
//!   `progression_live_families` and `progression_ladder_families` give
//!   clause 2 its "item, its revisions and its PR chain" reach. A chain root
//!   is found by walking up from the task by primary key, so naming one costs
//!   that chain's depth, not the task table. The live-family set starts from
//!   live and waiting executions and the ladder set from in-flight attempts;
//!   both look families up from those rows, and the live set is tested with a
//!   non-correlated `IN`, so its recursive walk runs once per statement.
//! - `progression_run_state` is the cheap per-item subset the stuck report
//!   reads: the item's own progression runs, nothing about the rest of the graph.
//!
//! ## The six clauses
//!
//! 1. **Eligible item.** Not parked (itself, its project, or its revision chain
//!    root, via [`crate::parking::parked_task_sql`]) and not a human hold:
//!    `human_driven`, `deferred`, an open operator question,
//!    `blocked: awaiting_operator_answer`, an operator-refused `worker_failed`
//!    and the other holds the stuck report counts as waiting on a human. Done,
//!    archived and soft-deleted rows are not rows of the view at all.
//! 2. **No progressing work** (`queued | ready | claimed | running |
//!    waiting_human`) on the item, its revisions, or any item sharing its PR.
//!    Dependency-waiting executions hold a family only while a prerequisite
//!    family is progressing, transitively. An idle gate cannot hide a failed
//!    revision forever. CI/conflict attempts with a revision hold only while
//!    that revision's family is progressing, and never hold their own revision
//!    as a ladder candidate. Attempts without a revision still protect the
//!    engine's mechanical work and revision-creation window. An in-flight
//!    ladder attempt is named separately in
//!    [`ProgressionClauses::no_inflight_ladder`] so diagnose can say which half
//!    of the clause failed.
//! 3. **Not waiting on capacity.** No queued execution of the item carries a
//!    slot, cap, workspace or pause wait reason. Waiting for bandwidth is not
//!    stuck.
//! 4. **Dependency clear.** An item waiting on unfinished prerequisites is
//!    progressed through those prerequisites, however long the chain or wait.
//!    A stuck root is considered through its own stuck state, even when its
//!    grace, cooldown, budget or a human hold currently prevents nomination.
//!    Dependency progression repairs missing, deleted or archived prerequisites,
//!    cycles (including a dependency on the item's own project), and stale
//!    blocks after all prerequisites finish or disappear. These are diagnosed
//!    at the broken edge's dependent or the cycle's members; downstream items
//!    wait for that repair. An open project holds dependents while parked or
//!    while it has open members. The stuck report reads the same value as
//!    `dependency_held`.
//! 5. **Stuck long enough.** In one of the stuck states the enumeration marks as
//!    progression-eligible ([`stuck_kind_sql`]) continuously for at least
//!    `progression.stuck_after`, measured from relevant task status transitions,
//!    ignoring excursions shorter than the progression recovery tolerance; or the
//!    grace was waived since the item entered that state (`tasks.progression_grace_waived_at`).
//! 6. **Cooldown and budget.** No progression run within the fallback
//!    `progression.cooldown` (6 hours by default; four times that, capped at 24
//!    hours, after a `no_changes_needed` run) unless that run has an event that
//!    makes the wait pointless: an action it filed reached a terminal state, or
//!    the owner answered its question
//!    ([`crate::progression_events::run_ended_early_sql`]). The last
//!    [`INFRASTRUCTURE_FAILURE_CAP`] runs since the owner's last "keep trying"
//!    were not all infrastructure failures (the engine asks the owner about such
//!    an item: `progression_ladder`),
//!    and the item's create budget (`progression.max_creates_per_item_window`
//!    revisions-plus-precursors in the rolling window) is not exhausted. A run
//!    that is already in flight still sees the same cap at the verbs (exhaustion
//!    there is a refusal so the agent can ask); an item that arrives at the
//!    sweep already over budget is not nominated again.
//!
//!    A run whose agent never started ([`launch_failed_sql`]), or whose
//!    recorded failure is a host-environment error ([`environment_failed_sql`]:
//!    DNS / ENOTFOUND / connection-refused / "Can't reach the API server"),
//!    starts the separate launch backoff: 2 minutes, doubling per consecutive
//!    failure up to 30 minutes, reset when an agent starts. It does not start
//!    the calibrated cooldown or count toward the infrastructure-failure cap.
//!    The cap is the engine admitting it cannot unstick *this item*; a failed
//!    launch or a laptop that slept and dropped DNS says nothing about the
//!    item. Such an item is retried each time its launch backoff ends, and
//!    [`WorkDb::progression_launch_backoff`] reports the wait so it is never
//!    silent.
//!
//! ## Keeping the views current
//!
//! [`views_sql`] interpolates the same Rust helpers the stuck report uses
//! (`stuck_kind_sql`, `human_held_sql`, the wait-reason constants, the
//! infrastructure-failure cap, the cooldown multiplier, [`parked_task_sql`]).
//! [`WorkDb::init`] recreates them on every open after migrations so an
//! existing `state.db` always evaluates the predicate this binary ships. A
//! later edit to those helpers is therefore a behaviour change on existing
//! databases without a new migration. Tests that drop the views to simulate an
//! older schema get them back on reopen.
//!
//! ## Limits
//!
//! `progression.stuck_after`, `progression.cooldown`, and the create-budget
//! pair are read from the `metadata` table (the engine publishes them with
//! [`WorkDb::configure_progression_calibration`]); an absent key falls back to the
//! design's placeholder, so the views are usable by a process that never ran the
//! engine, such as `bossctl` against a copied database.
use std::collections::HashSet;

use crate::parking::parked_task_sql;
use crate::*;
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_AUTOMATION_PAUSED, DISPATCH_WAIT_REASON_DISPATCH_PAUSED,
    DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED, DISPATCH_WAIT_REASON_FOCUS_MODE, DISPATCH_WAIT_REASON_POOL_EXHAUSTED,
    WAITING_FOR_WORKSPACE_REASON,
};
use boss_engine_storage_values::environment_failure::{environment_unreachable_sql, is_environment_unreachable};
use boss_engine_storage_values::progression::{
    CREATED_VIA_PROGRESSION_SWEEP, DEFAULT_COOLDOWN_SECS, DEFAULT_MAX_CREATES_PER_ITEM_WINDOW,
    DEFAULT_MAX_CREATES_WINDOW_SECS, DEFAULT_STUCK_AFTER_SECS, INFRASTRUCTURE_FAILURE_CAP, METADATA_KEY_COOLDOWN_SECS,
    METADATA_KEY_MAX_CREATES_PER_ITEM_WINDOW, METADATA_KEY_MAX_CREATES_WINDOW_SECS, METADATA_KEY_STUCK_AFTER_SECS,
    NO_ACTION_COOLDOWN_CAP_SECS, NO_ACTION_COOLDOWN_MULTIPLIER,
};

/// (Re)create the candidate views. Idempotent drop-then-create.
/// [`WorkDb::init`] calls this after migrations on every open so a database
/// evaluates the predicate this binary ships (the helpers interpolated into
/// [`views_sql`] are live Rust, not frozen SQL).
#[doc(hidden)]
pub fn migrate_views(conn: &Connection) -> Result<()> {
    conn.execute_batch(&views_sql())?;
    Ok(())
}

/// Every view this module defines, dropped dependents first.
const DROP_VIEWS: &str = "DROP VIEW IF EXISTS progression_candidates;
         DROP VIEW IF EXISTS progression_candidate_clauses;
         DROP VIEW IF EXISTS progression_real_candidates;
         DROP VIEW IF EXISTS progression_dependency_waiting;
         DROP VIEW IF EXISTS progression_dependency_cycles;
         DROP VIEW IF EXISTS progression_candidate_base;
         DROP VIEW IF EXISTS progression_run_state;
         DROP VIEW IF EXISTS progression_driver_streak_executions;
         DROP VIEW IF EXISTS progression_live_tasks;
         DROP VIEW IF EXISTS progression_live_execution_tasks;
         DROP VIEW IF EXISTS progression_ladder_families;
         DROP VIEW IF EXISTS progression_live_families;
         DROP VIEW IF EXISTS progression_family_keys;
         DROP VIEW IF EXISTS progression_chain_roots;
         DROP VIEW IF EXISTS progression_prereq_task_edges;";

/// Drop the views. SQLite re-parses every view when an `ALTER TABLE` runs, so
/// [`WorkDb::init`] drops them before the migration runner and recreates them
/// from [`views_sql`] afterwards; a test that simulates an older database by
/// dropping a table they read drops them first too.
#[doc(hidden)]
pub fn drop_views(conn: &Connection) -> Result<()> {
    conn.execute_batch(DROP_VIEWS)?;
    Ok(())
}

const NOW: &str = "CAST(strftime('%s','now') AS INTEGER)";

/// Execution statuses that mean someone or something is working the item, or is
/// about to (design 2.1 clause 2), including a `waiting_dependency` gate.
const LIVE_OR_PENDING: &str = "('queued','ready','waiting_dependency','claimed','running','waiting_human')";

/// Execution statuses of a progression run that died rather than reported.
const INFRASTRUCTURE_FAILED: &str = "('failed','orphaned','abandoned')";

/// Whether progression execution `x` failed before its driver started: the
/// durable `launch_failed` marker (which includes slot collisions, without
/// counting them in the driver's pre-start streak), or a run that never reached
/// run start (`started_at IS NULL`, which is how an exhausted pre-run retry
/// ends and also covers legacy pre-start failures). `pre_start_failure_count`
/// is not evidence either way: a pre-run failure that was retried resets the
/// run, and a run that started on the retry and then died has a non-zero count.
/// A historical retry counter must never override evidence that the agent
/// later started. A run's driver session identity is not used as evidence
/// that it started either: teardown clears it, so it cannot tell a failed
/// launch from a run that started and died.
pub(crate) fn launch_failed_sql(x: &str) -> String {
    format!("({x}.status = 'failed' AND ({x}.launch_failed = 1 OR {x}.started_at IS NULL))")
}

/// Recorded error text of execution `x`: `last_error`, else the latest run's
/// `error_text`. The candidate view and the ladder read the same body.
pub(crate) fn execution_error_sql(x: &str) -> String {
    format!(
        "COALESCE(NULLIF(TRIM({x}.last_error), ''),
                 (SELECT r.error_text FROM work_runs r
                  WHERE r.execution_id = {x}.id
                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), '')"
    )
}

/// Whether progression execution `x` died because the host could not reach
/// the API (DNS / ENOTFOUND / connection-refused), not because of the item.
/// Generated from [`is_environment_unreachable`].
pub(crate) fn environment_failed_sql(x: &str) -> String {
    let error = execution_error_sql(x);
    format!(
        "({x}.status IN {INFRASTRUCTURE_FAILED} AND ({}))",
        environment_unreachable_sql(&error)
    )
}

/// A run that is not evidence about the item: it never launched, or the host
/// could not reach the network. Shares the launch backoff and is left out of
/// the infrastructure-failure cap.
pub(crate) fn environment_or_launch_failed_sql(x: &str) -> String {
    format!("({} OR {})", launch_failed_sql(x), environment_failed_sql(x))
}

/// True when recorded failure text is a host-environment error. Same
/// classifier the candidate view SQL uses.
pub(crate) fn error_is_environment_failure(error: Option<&str>) -> bool {
    error.is_some_and(is_environment_unreachable)
}

/// The progression runs of item `a` that count as attempts, as a `WHERE`
/// fragment over execution alias `x`: not cancelled, and not withdrawn by the
/// engine before it ever started.
fn attempt_sql(x: &str, a: &str) -> String {
    format!(
        "{x}.work_item_id = {a}.id AND {x}.kind = 'progression' AND {x}.status <> 'cancelled'
         AND NOT ({x}.status = 'abandoned' AND {x}.started_at IS NULL)"
    )
}

pub(crate) fn limit_sql(key: &str, default: i64) -> String {
    format!("COALESCE((SELECT CAST(value AS INTEGER) FROM metadata WHERE key = '{key}'), {default})")
}

/// Open attention rows of the given kinds on the item or any of its executions.
///
/// Two indexed arms, one per way an attention row names the item (a row names
/// exactly one: the table's CHECK constraint). A single
/// `work_item_id = .. OR execution_id IN (..)` test cannot seek either index,
/// so SQLite walked the attention table once per item instead. Each arm names
/// its index: with statistics in which most rows share one `execution_id`
/// (NULL) or most open rows share a kind, the planner otherwise prefers a walk
/// of the table or of the open-kind index, which costs every open attention
/// row per item. `CROSS JOIN` keeps the item's executions as the outer loop,
/// so the execution index is sought rather than walked.
fn open_attention_sql(a: &str, kind_predicate: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM work_attention_items wa INDEXED BY work_attention_items_work_item_idx
                  WHERE wa.work_item_id = {a}.id AND wa.status = 'open' AND ({kind_predicate}))
          OR EXISTS (SELECT 1 FROM work_executions wx
                     CROSS JOIN work_attention_items wa INDEXED BY work_attention_items_execution_idx
                       ON wa.execution_id = wx.id
                     WHERE wx.work_item_id = {a}.id AND wa.status = 'open' AND ({kind_predicate})))"
    )
}

/// Name of the per-item attention CTE [`stuck_since_sql`] defines: every
/// attention row on the item or one of its executions, read once per item so
/// the episode reconstruction tests each ledger event against the item's own
/// rows rather than the whole table.
const ITEM_ATTENTION_CTE: &str = "item_attention";

/// The body of [`ITEM_ATTENTION_CTE`] for item alias `a`; the arms are those
/// of [`open_attention_sql`] and never return the same row twice.
fn item_attention_sql(a: &str) -> String {
    format!(
        "SELECT wa.kind AS kind, wa.created_at AS created_at, wa.resolved_at AS resolved_at
         FROM work_attention_items wa INDEXED BY work_attention_items_work_item_idx
         WHERE wa.work_item_id = {a}.id
         UNION ALL
         SELECT wa.kind, wa.created_at, wa.resolved_at
         FROM work_executions wx
         CROSS JOIN work_attention_items wa INDEXED BY work_attention_items_execution_idx
           ON wa.execution_id = wx.id
         WHERE wx.work_item_id = {a}.id"
    )
}

/// The "waiting on a human" holds, in SQL. This is the one definition: the stuck
/// report reads clause 1 from the clause view rather than keeping a Rust copy.
fn human_held_sql(a: &str) -> String {
    let not_positioning_held = crate::dispatch_helpers::not_positioning_held_sql(a);
    let worker = crate::review_retry::WORKER_QUESTION_PREDICATE_SQL;
    // COALESCE: a NULL `blocked_reason` makes several terms NULL, and a NULL hold
    // must read as "not held", not poison the clause that negates it.
    // Positioning refusals use the shared predicate so an open attention item
    // holds a review-phase row the same way `blocked_reason` holds a rewritten
    // todo/active row.
    format!(
        "COALESCE({a}.deferred = 1 OR {a}.human_driven = 1
          OR {a}.blocked_reason IN ('awaiting_operator_answer', 'awaiting_gatekeeper', 'awaiting_brief_edit', 'question_dismissed', 'deletion_signoff')
          OR NOT {not_positioning_held}
          OR EXISTS (SELECT 1 FROM operator_questions oq WHERE oq.work_item_id = {a}.id AND oq.status IN ('open', 'pending_gatekeeper') AND {worker})
          OR EXISTS (SELECT 1 FROM gatekeeper_events ge WHERE ge.work_item_id = {a}.id AND ge.state IN ('queued', 'evaluating'))
          OR EXISTS (SELECT 1 FROM work_executions hx WHERE hx.work_item_id = {a}.id AND hx.status = 'waiting_human')
          OR ({a}.blocked_reason = 'worker_failed' AND COALESCE(
                (SELECT hb.basis FROM task_status_audit hb
                 WHERE hb.work_item_id = {a}.id AND hb.property = 'blocked_reason'
                 ORDER BY hb.id DESC LIMIT 1), '') = 'operator_no')
          OR ({a}.status = 'blocked' AND {a}.blocked_reason IS NULL AND COALESCE(
                (SELECT sa.actor FROM task_status_audit sa
                 WHERE sa.work_item_id = {a}.id AND sa.property = 'status'
                 ORDER BY sa.id DESC LIMIT 1), {a}.last_status_actor) <> 'engine')
          OR ({a}.status = 'todo' AND {a}.autostart = 0
              AND {a}.dispatch_failed_reason IS NULL AND {a}.blocked_reason IS NULL
              AND COALESCE((SELECT aa.actor FROM task_status_audit aa
                            WHERE aa.work_item_id = {a}.id AND aa.property = 'autostart'
                            ORDER BY aa.id DESC LIMIT 1), {a}.last_status_actor) <> 'engine'
              AND NOT EXISTS (SELECT 1 FROM work_executions qx
                              WHERE qx.work_item_id = {a}.id AND qx.status IN ('queued','ready'))), 0)"
    )
}

/// How [`classify_sql`] decides whether an attention (or conflict-deferral)
/// predicate held. Live rows use today's open status; historical snapshots
/// evaluate the same predicates at an event timestamp, over the item's rows in
/// [`ITEM_ATTENTION_CTE`].
enum ClassifyAttention<'a> {
    Live,
    At(&'a str),
}

/// The stuck state an item is in, as the `S<n>_...` code the stuck report uses
/// (its `classification` prefix; `root` is the alias of the item's chain-root
/// task, joined by the caller), or NULL when the item is in no state a
/// progression agent addresses: a human hold (`S8`, `S12`, `S21`), a stalled or
/// paused queue (`S20`, `S23`), the merge queue (`S17`), a PR that is behind but
/// mergeable (`S18`), or simply healthy. The branches follow the order of
/// `stuck_report::classification` so the two never classify one item two ways.
fn stuck_kind_sql(a: &str, root: &str) -> String {
    classify_sql(a, root, ClassifyAttention::Live, true)
}

fn classify_sql(a: &str, root: &str, attention: ClassifyAttention<'_>, include_cycle: bool) -> String {
    let attention_open = |predicate: &str| match attention {
        ClassifyAttention::Live => open_attention_sql(a, predicate),
        ClassifyAttention::At(at) => format!(
            "EXISTS (SELECT 1 FROM {ITEM_ATTENTION_CTE} wa
                     WHERE ({predicate})
                       AND CAST(wa.created_at AS INTEGER) <= {at}
                       AND (wa.resolved_at IS NULL OR CAST(wa.resolved_at AS INTEGER) > {at}))"
        ),
    };
    let chain_root_ci = format!("{root}.ci_required_state");
    let positioning_hold = boss_engine_storage_values::attention_kinds::WORKSPACE_POSITIONING_REFUSED;
    let not_positioning_held = match attention {
        ClassifyAttention::Live => crate::dispatch_helpers::not_positioning_held_sql(a),
        ClassifyAttention::At(at) => format!(
            "(COALESCE({a}.blocked_reason, '') <> '{positioning_hold}'
              AND NOT EXISTS (SELECT 1 FROM work_attention_items ph
                              WHERE ph.work_item_id = {a}.id AND ph.kind = '{positioning_hold}'
                                AND CAST(ph.created_at AS INTEGER) <= {at}
                                AND (ph.resolved_at IS NULL OR CAST(ph.resolved_at AS INTEGER) > {at})))"
        ),
    };
    let deferred_status = crate::conflict_deferral::CONFLICT_STATUS_DEFERRED;
    let open_deferral = match attention {
        ClassifyAttention::At(at) => format!(
            "EXISTS (SELECT 1 FROM conflict_resolutions cr
                     WHERE cr.work_item_id = {a}.id
                       AND (cr.status = '{deferred_status}' OR cr.deferral_end_reason IS NOT NULL)
                       AND CAST(cr.created_at AS INTEGER) <= {at}
                       AND (cr.status = '{deferred_status}'
                            OR CAST(COALESCE(cr.finished_at, cr.created_at) AS INTEGER) > {at}))"
        ),
        ClassifyAttention::Live => format!(
            "EXISTS (SELECT 1 FROM conflict_resolutions cr
                     WHERE cr.work_item_id = {a}.id AND cr.status = '{deferred_status}')"
        ),
    };
    let cycle_branch = if include_cycle {
        format!(
            "WHEN {a}.id IN (SELECT work_item_id FROM progression_dependency_cycles) THEN 'S4_dependency_cycle'\n           "
        )
    } else {
        String::new()
    };
    let trunk_queue = attention_open("wa.kind LIKE 'trunk_queue_%'");
    let abandoned = attention_open("wa.kind = 'abandoned_branch_no_pr'");
    let recovery = attention_open("wa.kind IN ('worker_recovery_permanent_error', 'worker_recovery_exhausted')");
    let review_churn = attention_open("wa.kind = 'churn_guard_parked'");
    format!(
        "CASE
           {cycle_branch}WHEN {a}.dispatch_failed_reason IS NOT NULL THEN
               CASE {a}.dispatch_failed_reason
                   WHEN 'churn_guard' THEN 'S2_churn_guard'
                   WHEN 'deliberate_park' THEN 'S3_deliberate_park'
                   ELSE 'S1_dispatch_failure' END
           WHEN NOT {not_positioning_held} THEN NULL
           WHEN {a}.blocked_reason IS NOT NULL THEN
               CASE
                   WHEN {a}.blocked_reason IN ('worker_failed', 'spawning_attempt_retired_unsuccessfully')
                        AND {a}.kind = 'revision' AND {chain_root_ci} = 'success' THEN 'S13_revision_chain'
                   WHEN {a}.blocked_reason = 'worker_failed' THEN 'S7_worker_failed'
                   WHEN {a}.blocked_reason = 'dependency' THEN 'S4_dependency'
                   WHEN {a}.blocked_reason = 'execution_recovery_failed' THEN 'S9_execution_recovery'
                   WHEN {a}.blocked_reason = 'spawning_attempt_retired_unsuccessfully' THEN 'S10_retired_attempt'
                   WHEN {a}.blocked_reason = 'merge_conflict' THEN 'S5_merge_conflict'
                   WHEN {a}.blocked_reason IN ('ci_failure', 'ci_failure_exhausted') THEN 'S6_ci_failure'
                   WHEN {a}.blocked_reason = 'pr_binding_unresolved' THEN 'S11_pr_binding'
                   ELSE NULL
               END
           WHEN CAST({a}.deferred AS INTEGER) = 1
                OR ({a}.status = 'todo' AND CAST({a}.autostart AS INTEGER) = 0) THEN NULL
           WHEN {trunk_queue} THEN NULL
           WHEN {a}.pr_url IS NULL AND {abandoned} THEN 'S22_abandoned_branch'
           WHEN {recovery} THEN 'S14_worker_recovery'
           WHEN {a}.status = 'in_review' AND {a}.pr_mergeable_state = 'conflicting'
                AND NOT ({open_deferral}) THEN 'S5_merge_conflict'
           WHEN {a}.status = 'in_review' AND {a}.ci_required_state = 'fail'
                AND NOT EXISTS (
                    SELECT 1 FROM ci_main_red_waits mw
                     WHERE mw.status = 'waiting'
                       AND (mw.work_item_id = {a}.id OR mw.parent_work_item_id = {a}.id)
                ) THEN 'S6_ci_failure'
           WHEN {a}.status = 'in_review' AND {review_churn} THEN 'S16_review_churn'
           ELSE NULL
         END"
    )
}

/// Reconstruct the current stuck episode from the fields that determine its
/// kind, including ledger-carried `deferred`/`autostart` and attention (and
/// conflict-deferral) lifecycle events. Brief excursions outside that kind do
/// not end an episode until they last as long as the progression recovery
/// tolerance. Cycle membership is present-day graph health: age it from the
/// newest `blocks` edge among the cycle rather than from unrelated ledger
/// history. Ledger id breaks ties between changes made in the same second.
fn stuck_since_sql(a: &str) -> String {
    let properties = [
        "status",
        "blocked_reason",
        "dispatch_failed_reason",
        "pr_mergeable_state",
        "ci_required_state",
        "deferred",
        "autostart",
    ];
    // Carry event ids rather than values: NULL is a real clear. Attention and
    // deferral lifecycle rows share this window so they inherit the last
    // ledger write at or before their timestamp instead of today's task row.
    let carried = properties
        .iter()
        .map(|p| {
            format!(
                "MAX(CASE WHEN property = '{p}' THEN id END)
               OVER (ORDER BY changed_at, kind_ord, id) AS {p}_id,
             FIRST_VALUE(CASE WHEN property = '{p}' THEN old_value END)
               OVER (ORDER BY (property = '{p}') DESC, id) AS initial_{p}"
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let joins = properties
        .iter()
        .map(|p| format!("LEFT JOIN task_status_audit v_{p} ON v_{p}.id = event.{p}_id"))
        .collect::<Vec<_>>()
        .join(" ");
    let ledger_values = properties
        .iter()
        .map(|property| {
            format!(
                "CASE WHEN event.{property}_id IS NOT NULL THEN v_{property}.new_value
              ELSE event.initial_{property}
         END AS {property}"
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let quoted_properties = properties
        .iter()
        .map(|p| format!("'{p}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let historical_kind = classify_sql("snapshot", "root", ClassifyAttention::At("snapshot.changed_at"), false);
    let current_kind = stuck_kind_sql(a, "root");
    let item_attention = item_attention_sql(a);
    let debounce = boss_engine_storage_values::progression::STUCK_EPISODE_RECOVERY_SECS;
    let deferred_status = crate::conflict_deferral::CONFLICT_STATUS_DEFERRED;
    let cycle_since = format!(
        "COALESCE((SELECT MAX(created_at) FROM (
              SELECT CAST(d.created_at AS INTEGER) AS created_at
              FROM work_item_dependencies d
              WHERE d.dependent_id = {a}.id AND d.relation = 'blocks'
                AND d.dependent_id IN (SELECT work_item_id FROM progression_dependency_cycles)
                AND d.prerequisite_id IN (SELECT work_item_id FROM progression_dependency_cycles)
              UNION ALL
              SELECT CAST(d.created_at AS INTEGER) AS created_at
              FROM work_item_dependencies d
              WHERE d.prerequisite_id = {a}.id AND d.relation = 'blocks'
                AND d.dependent_id IN (SELECT work_item_id FROM progression_dependency_cycles)
                AND d.prerequisite_id IN (SELECT work_item_id FROM progression_dependency_cycles))), {NOW})"
    );
    format!(
        "CASE WHEN ({current_kind}) IS NULL THEN COALESCE(CAST({a}.updated_at AS INTEGER), {NOW})
         WHEN ({current_kind}) = 'S4_dependency_cycle' THEN {cycle_since}
         ELSE COALESCE((WITH current AS MATERIALIZED (
             SELECT ({current_kind}) AS kind
         ), {ITEM_ATTENTION_CTE} AS MATERIALIZED (
             {item_attention}
         ), history AS MATERIALIZED (
             SELECT id, property, old_value, new_value, CAST(changed_at AS INTEGER) AS changed_at
             FROM task_status_audit WHERE work_item_id = {a}.id AND property IN ({quoted_properties})
         ), extra AS (
             SELECT CAST(wa.created_at AS INTEGER) AS changed_at, 1 AS kind_ord
             FROM {ITEM_ATTENTION_CTE} wa
             WHERE CAST(wa.created_at AS INTEGER) IS NOT NULL
             UNION ALL
             SELECT CAST(wa.resolved_at AS INTEGER), 2
             FROM {ITEM_ATTENTION_CTE} wa
             WHERE wa.resolved_at IS NOT NULL
             UNION ALL
             SELECT CAST(cr.created_at AS INTEGER), 1
             FROM conflict_resolutions cr
             WHERE cr.work_item_id = {a}.id
               AND (cr.status = '{deferred_status}' OR cr.deferral_end_reason IS NOT NULL)
             UNION ALL
             SELECT CAST(cr.finished_at AS INTEGER), 2
             FROM conflict_resolutions cr
             WHERE cr.work_item_id = {a}.id AND cr.finished_at IS NOT NULL
               AND cr.deferral_end_reason IS NOT NULL
         ), stream AS (
             SELECT id, changed_at, 0 AS kind_ord, property, old_value, new_value FROM history
             UNION ALL
             SELECT 0, changed_at, kind_ord, NULL, NULL, NULL FROM extra
              WHERE changed_at IS NOT NULL
         ), carried AS (
             SELECT *, {carried} FROM stream
         ), snapshot AS MATERIALIZED (
             SELECT event.changed_at AS changed_at, event.kind_ord AS kind_ord,
                    event.id AS event_id, {ledger_values},
                    {a}.id AS id, {a}.kind AS kind, {a}.pr_url AS pr_url
             FROM carried event {joins}
         ), kinds AS (
             SELECT ROW_NUMBER() OVER (ORDER BY snapshot.changed_at, snapshot.kind_ord, snapshot.event_id) AS seq,
                    snapshot.changed_at, ({historical_kind}) IS current.kind AS is_current
             FROM current CROSS JOIN snapshot
         ), changes AS (
             SELECT *, is_current IS NOT LAG(is_current) OVER (ORDER BY seq) AS changed FROM kinds
         ), grouped AS (
             SELECT *, SUM(changed) OVER (ORDER BY seq) AS episode FROM changes
         ), episodes AS (
             SELECT episode, is_current, MIN(changed_at) AS began FROM grouped GROUP BY episode
         ), durations AS (
             SELECT *, LEAD(began, 1, {NOW}) OVER (ORDER BY episode) AS ended FROM episodes
         ), marked AS (
             SELECT *, MAX(CASE WHEN NOT is_current AND ended - began >= {debounce} THEN episode END)
                       OVER () AS reset_episode FROM durations
         )
         SELECT MIN(began) FROM marked
         WHERE is_current AND episode > COALESCE(reset_episode, -1)),
         NULLIF(CAST({a}.updated_at AS INTEGER), 0), {NOW}) END"
    )
}

/// Clause 3: no queued execution of the item is waiting on slots, the cap, a
/// workspace, or a pause.
fn not_capacity_wait_sql(a: &str) -> String {
    let reasons = [
        WAITING_FOR_WORKSPACE_REASON,
        DISPATCH_WAIT_REASON_POOL_EXHAUSTED,
        DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED,
        DISPATCH_WAIT_REASON_DISPATCH_PAUSED,
        DISPATCH_WAIT_REASON_AUTOMATION_PAUSED,
        DISPATCH_WAIT_REASON_FOCUS_MODE,
    ]
    .iter()
    .map(|reason| format!("'{}'", reason.replace('\'', "''")))
    .collect::<Vec<_>>()
    .join(", ");
    format!(
        "NOT EXISTS (SELECT 1 FROM work_executions cx
                     WHERE cx.work_item_id = {a}.id AND cx.status IN ('queued','ready')
                       AND (cx.dispatch_wait_reason IN ({reasons})
                            OR cx.dispatch_wait_reason LIKE 'Waiting for an available worker (%'))"
    )
}

/// Clause 2, execution half: nothing live or pending anywhere in the item's
/// family, including dependency waits backed by progressing work. `family` is
/// an SQL expression for the item's family key (NULL when its revision chain
/// has no root). The family test is a one-time `IN` set, not a correlated
/// lookup, because the walk behind it is a recursive query that must be
/// evaluated once per statement rather than once per candidate row.
fn no_live_work_sql(family: &str) -> String {
    format!("NOT COALESCE(({family}) IN (SELECT family_key FROM progression_live_families), 0)")
}

/// Clause 2, ladder half: no in-flight `ci_remediations` or
/// `conflict_resolutions` attempt doing work on the item's family (`family`,
/// as in [`no_live_work_sql`]). Never let an attempt's own revision exclude
/// itself; the execution half still protects live workers.
fn no_inflight_ladder_sql(item: &str, family: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM progression_ladder_families lf
                     WHERE lf.family_key = ({family}) AND lf.revision_task_id IS NOT {item}.id)"
    )
}

/// The root of task `x`'s revision chain (`x` is the alias of a `tasks` row),
/// or NULL when the chain has no root (a corrupt parent cycle). A revision
/// whose parent exists roots where its parent does; anything else, including a
/// revision whose parent is missing, roots at itself, as `chain_root` does.
///
/// The walk starts at `x` and follows `parent_task_id` by primary key, so it
/// costs the depth of one chain. A walk down from every root would read every
/// task in the database each time a statement names the chain roots.
fn chain_root_sql(x: &str) -> String {
    format!(
        "(WITH RECURSIVE chain_up(id, parent_task_id, kind) AS (
              SELECT {x}.id, {x}.parent_task_id, {x}.kind
              UNION
              SELECT chain_parent.id, chain_parent.parent_task_id, chain_parent.kind
              FROM chain_up JOIN tasks chain_parent ON chain_parent.id = chain_up.parent_task_id
              WHERE chain_up.kind = 'revision')
          SELECT chain_top.id FROM chain_up chain_top
          WHERE chain_top.kind <> 'revision' OR chain_top.parent_task_id IS NULL
             OR NOT EXISTS (SELECT 1 FROM tasks chain_missing WHERE chain_missing.id = chain_top.parent_task_id)
          LIMIT 1)"
    )
}

/// The family key of task `item` whose chain root is the `tasks` row `root`:
/// the PR the chain shares, else the item's own PR, else the root's id. NULL
/// when the chain has no root.
fn family_key_sql(item: &str, root: &str) -> String {
    format!(
        "CASE WHEN {root}.id IS NOT NULL
              THEN COALESCE(NULLIF({root}.pr_url, ''), NULLIF({item}.pr_url, ''), {root}.id) END"
    )
}

/// The view behind [`no_inflight_ladder_sql`]: one row per attempt in either
/// ladder table that is `pending` or `running`, with its family and its
/// revision. An open revision alone is not progress: it must have progressing
/// work in its family. A NULL revision still protects mechanical attempts and
/// the revision-creation window. Every family lookup goes forward from a row
/// already in hand, so the view costs the in-flight attempts, not the task
/// table.
fn ladder_families_select() -> String {
    let attempt = |table: &str| {
        format!(
            "SELECT rk.family_key AS family_key, r.revision_task_id AS revision_task_id
             FROM {table} r
             CROSS JOIN progression_family_keys rk ON rk.task_id = r.work_item_id
             LEFT JOIN tasks rt ON rt.id = r.revision_task_id AND rt.deleted_at IS NULL
             WHERE r.status IN ('pending', 'running')
               AND (r.revision_task_id IS NULL
                    OR (rt.id IS NOT NULL AND rt.status NOT IN ('done', 'archived')
                        AND (SELECT k.family_key FROM progression_family_keys k WHERE k.task_id = rt.id)
                            IN (SELECT family_key FROM progression_live_families)))"
        )
    };
    format!(
        "{} UNION {}",
        attempt("ci_remediations"),
        attempt("conflict_resolutions")
    )
}

/// Joins and predicate that expand one `work_item_dependencies d` row (already
/// bound to `d.relation = 'blocks'` by its caller) to its open prerequisite
/// task id `COALESCE(m.id, p.id)`. Includes the dependent among project
/// members so depending on one's own project is a cycle. Parked projects hold
/// dependents directly, without walking their members.
fn open_prereq_edge_joins_and_filter() -> (String, String) {
    let live = crate::live_chain_writer_sql("p");
    let writer = crate::revision_sequencing::has_writer_sql("p.id");
    let conflict_in_flight = crate::revision_sequencing::conflict_fix_in_flight_sql("p.id");
    let conflict_prefix = boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX;
    let recovery_prefix = boss_protocol::CREATED_VIA_CONFLICT_RECOVERY_PREFIX;
    let recovery_start = recovery_prefix.len() + 1;
    let joins = format!(
        "LEFT JOIN tasks p ON p.id = d.prerequisite_id AND p.deleted_at IS NULL
         LEFT JOIN projects pj ON pj.id = d.prerequisite_id
           AND pj.status NOT IN ('done', 'archived') AND pj.parked_at IS NULL
         LEFT JOIN tasks m ON m.project_id = pj.id AND m.deleted_at IS NULL
           AND m.status NOT IN ('done', 'archived')
         LEFT JOIN tasks dep ON dep.id = d.dependent_id
         LEFT JOIN progression_chain_roots tc ON tc.task_id = dep.id
         LEFT JOIN progression_chain_roots pc ON pc.task_id = p.id
         -- A recovery inherits the conflict revision's ordering identity.
         LEFT JOIN tasks source ON source.id = CASE
             WHEN dep.created_via LIKE '{recovery_prefix}%'
             THEN substr(dep.created_via, {recovery_start}) ELSE dep.id END
         LEFT JOIN progression_chain_roots sc ON sc.task_id = source.id"
    );
    let filter = format!(
        "((p.id IS NOT NULL AND CASE
              -- Conflict writer exclusion precedes status satisfaction,
              -- matching gating_prereqs_for.
              WHEN dep.kind = 'revision' AND source.kind = 'revision'
                   AND source.created_via LIKE '{conflict_prefix}%'
                   AND sc.root_id = pc.root_id
              THEN CASE WHEN p.id > source.id THEN {conflict_in_flight} ELSE {writer} END
              WHEN p.status IN ('done', 'archived') THEN 0
              WHEN dep.kind = 'revision' AND tc.root_id = pc.root_id
              THEN NOT (p.status = 'in_review' OR (p.kind = 'revision' AND NOT {live}))
              ELSE 1
          END)
          OR (pj.id IS NOT NULL AND m.id IS NOT NULL))"
    );
    (joins, filter)
}

/// Clause 4 uses graph health rather than progression candidacy. A failed or
/// throttled prerequisite still owns its recovery; its dependents keep waiting.
///
/// Evaluated per item starting from `{a}.id` via `work_item_dependencies_dependent_idx`
/// so cost follows that item's reachable open prerequisites rather than every
/// retained `blocks` edge in the database. The transitive closure uses UNION
/// (not UNION ALL), so even corrupt cycles terminate. Only cycle members are
/// nominated; other dependents wait for the repair upstream.
/// Missing/archived/deleted edges belong to their direct dependent. A done edge
/// is satisfied, so it is only a stale block once no unfinished prerequisite
/// remains.
fn dependency_held_sql(a: &str) -> String {
    let (joins, filter) = open_prereq_edge_joins_and_filter();
    format!(
        "((EXISTS (SELECT 1
                   FROM work_item_dependencies d
                   {joins}
                   WHERE d.dependent_id = {a}.id AND d.relation = 'blocks'
                     AND {filter})
           OR EXISTS (SELECT 1
                      FROM work_item_dependencies d
                      JOIN projects pp ON pp.id = d.prerequisite_id
                      WHERE d.dependent_id = {a}.id AND d.relation = 'blocks'
                        AND pp.parked_at IS NOT NULL
                        AND pp.status NOT IN ('done', 'archived')))
          AND NOT EXISTS (SELECT 1
                          FROM progression_dependency_cycles c
                          WHERE c.work_item_id = {a}.id)
          AND NOT EXISTS (SELECT 1
                          FROM work_item_dependencies d
                          LEFT JOIN tasks pt ON pt.id = d.prerequisite_id
                          LEFT JOIN projects pp ON pp.id = d.prerequisite_id
                          WHERE d.dependent_id = {a}.id AND d.relation = 'blocks'
                            AND ((pt.id IS NULL AND pp.id IS NULL)
                                 OR pt.deleted_at IS NOT NULL OR pt.status = 'archived'
                                 OR pp.status = 'archived'))
          AND NOT EXISTS (WITH RECURSIVE reach(prerequisite_id) AS (
                              SELECT COALESCE(m.id, p.id)
                              FROM work_item_dependencies d
                              {joins}
                              WHERE d.dependent_id = {a}.id AND d.relation = 'blocks'
                                AND {filter}
                              UNION
                              SELECT COALESCE(m.id, p.id)
                              FROM reach r
                              CROSS JOIN work_item_dependencies d
                                ON d.dependent_id = r.prerequisite_id AND d.relation = 'blocks'
                              {joins}
                              WHERE {filter}
                          )
                          SELECT 1 FROM reach WHERE prerequisite_id = {a}.id))"
    )
}

/// Clause 6, create-budget half: revisions and precursors a progression run
/// minted for this item inside the rolling window, identified by
/// `created_via LIKE 'progression:%'` (design 2.4).
fn create_budget_exhausted_sql(a: &str, max_creates: &str, window: &str) -> String {
    format!("({}) >= ({max_creates})", create_budget_used_sql(a, window))
}

/// SQL expressions for the per-item create cap and its rolling window, read from
/// metadata with the published defaults.
pub(crate) fn create_budget_limit_sqls() -> (String, String) {
    (
        limit_sql(
            METADATA_KEY_MAX_CREATES_PER_ITEM_WINDOW,
            i64::from(DEFAULT_MAX_CREATES_PER_ITEM_WINDOW),
        ),
        limit_sql(METADATA_KEY_MAX_CREATES_WINDOW_SECS, DEFAULT_MAX_CREATES_WINDOW_SECS),
    )
}

/// Count of revisions and precursors a progression run minted for `{a}` inside
/// the `window` (seconds) SQL expression. Shared by the candidate clause and the
/// diagnosis packet so the budget the agent reads is the one the sweep enforces.
pub(crate) fn create_budget_used_sql(a: &str, window: &str) -> String {
    // Two indexed arms (children by parent, precursors by dependent) rather than
    // one scan of every task with an OR across both relations. The unary `+`
    // keeps each arm on its own index: the `LIKE` is exactly the condition of
    // `tasks_progression_created_via_idx`, which would otherwise be walked
    // once per item.
    format!(
        "SELECT COUNT(*) FROM (
              SELECT created.id FROM tasks created
              WHERE created.parent_task_id = {a}.id
                AND +created.created_via LIKE 'progression:%'
                AND created.deleted_at IS NULL
                AND CAST(created.created_at AS INTEGER) > {NOW} - ({window})
              UNION
              SELECT created.id FROM work_item_dependencies d
              JOIN tasks created ON created.id = d.prerequisite_id
              WHERE d.dependent_id = {a}.id
                AND +created.created_via LIKE 'progression:%'
                AND created.deleted_at IS NULL
                AND CAST(created.created_at AS INTEGER) > {NOW} - ({window}))"
    )
}

/// Whether the item is inside the fallback cooldown after a progression run.
/// The cooldown is measured from the end of the run (its creation while it has
/// not ended), a run that was cancelled before it started does not start one, a
/// run the engine withdrew before it ever started (`abandoned` with no
/// `started_at`) is not an attempt at all. Failed launches use their own bounded
/// backoff instead. A run that judged the item not stuck (`no_changes_needed`)
/// waits the cooldown times [`NO_ACTION_COOLDOWN_MULTIPLIER`], capped at
/// [`NO_ACTION_COOLDOWN_CAP_SECS`]. A run that has an event
/// ([`crate::progression_events::run_ended_early_sql`]) is not in cooldown at
/// all. `completed_only` restricts the runs to ones that reached `completed`:
/// the cooldown the stuck report treats as "being handled" (design 3.2), as
/// opposed to the broader one that only throttles nomination.
fn in_cooldown_sql(a: &str, cooldown: &str, completed_only: bool) -> String {
    let status_filter = if completed_only {
        "px.status = 'completed'"
    } else {
        "px.status <> 'cancelled' AND NOT (px.status = 'abandoned' AND px.started_at IS NULL)"
    };
    let non_item_failure = environment_or_launch_failed_sql("px");
    let ended_early = crate::progression_events::run_ended_early_sql("px", a);
    format!(
        "EXISTS (SELECT 1 FROM work_executions px
                 WHERE px.work_item_id = {a}.id AND px.kind = 'progression' AND {status_filter}
                   AND NOT {non_item_failure}
                   AND COALESCE(CAST(px.finished_at AS INTEGER), CAST(px.created_at AS INTEGER))
                       + (CASE WHEN px.run_done_outcome = 'no_changes_needed'
                               THEN MIN(({cooldown}) * {NO_ACTION_COOLDOWN_MULTIPLIER},
                                        {NO_ACTION_COOLDOWN_CAP_SECS})
                               ELSE ({cooldown}) END) > {NOW}
                   AND NOT {ended_early})"
    )
}

/// Whether the item's last [`INFRASTRUCTURE_FAILURE_CAP`] progression runs all
/// ended in infrastructure failure, so the sweep stops nominating it (and the
/// engine asks the owner: `progression_ladder`). Runs from before the owner's
/// last "keep trying" answer (`progression_ladder.reset_at`) do not count, and
/// neither does a run that failed to launch ([`launch_failed_sql`]), died from
/// a host-environment error ([`environment_failed_sql`]), or belonged to a
/// cross-item driver post-start failure streak
/// (`progression_driver_streak_executions`): none of those is evidence about
/// the item.
fn infrastructure_failing_sql(a: &str) -> String {
    let attempt = attempt_sql("fx", a);
    let non_item_failure = environment_or_launch_failed_sql("fx");
    (0..INFRASTRUCTURE_FAILURE_CAP)
        .map(|offset| {
            format!(
                "COALESCE((SELECT fx.status FROM work_executions fx
                           WHERE {attempt} AND NOT {non_item_failure}
                             AND NOT EXISTS (SELECT 1 FROM progression_driver_streak_executions ds WHERE ds.execution_id = fx.id)
                             AND (CAST(fx.created_at AS INTEGER) >
                                  COALESCE((SELECT l.reset_at FROM progression_ladder l
                                            WHERE l.work_item_id = {a}.id), 0)
                                  OR (CAST(fx.created_at AS INTEGER) =
                                      COALESCE((SELECT l.reset_at FROM progression_ladder l
                                                WHERE l.work_item_id = {a}.id), 0)
                                      AND fx.rowid >
                                      COALESCE((SELECT l.reset_rowid FROM progression_ladder l
                                                WHERE l.work_item_id = {a}.id), 0)))
                           ORDER BY fx.created_at DESC, fx.id DESC LIMIT 1 OFFSET {offset})
                          IN {INFRASTRUCTURE_FAILED}, 0)"
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// When the latest failed launch's retry backoff ends; NULL outside backoff.
/// Only the five most recent attempts are needed to reach the 30-minute cap.
/// Started cancellations reset the streak too; withdrawn unstarted attempts
/// neither reset nor increase it. Execution history makes this survive restarts.
fn launch_backoff_until_sql(a: &str) -> String {
    let attempt = format!(
        "bx.work_item_id = {a}.id AND bx.kind = 'progression'
         AND (({}) OR bx.started_at IS NOT NULL)",
        attempt_sql("bx", a)
    );
    let launch_failed = environment_or_launch_failed_sql("bx");
    let history_attempt = attempt_sql("hx", a);
    let history_failed = environment_or_launch_failed_sql("hx");
    let streak = format!(
        "(SELECT COALESCE(MIN(CASE WHEN NOT failed THEN position - 1 END), COUNT(*))
          FROM (SELECT failed, ROW_NUMBER() OVER (ORDER BY created_at DESC, id DESC) AS position
                FROM (SELECT {history_failed} AS failed, hx.created_at, hx.id
                      FROM work_executions hx
                      WHERE hx.work_item_id = {a}.id AND hx.kind = 'progression'
                        AND (({history_attempt}) OR hx.started_at IS NOT NULL)
                      ORDER BY hx.created_at DESC, hx.id DESC LIMIT 5)))"
    );
    let until = format!(
        "COALESCE(CAST(bx.finished_at AS INTEGER), CAST(bx.created_at AS INTEGER))
         + MIN(120 << (({streak}) - 1), 1800)"
    );
    format!(
        "(SELECT CASE WHEN {launch_failed} AND {until} > {NOW} THEN {until} END
          FROM work_executions bx WHERE {attempt}
          ORDER BY bx.created_at DESC, bx.id DESC LIMIT 1)"
    )
}

/// The progression-run facts about one item: whether a run is live or pending,
/// whether the item is inside the cooldown after a run, whether the last
/// runs all died, and until when progression is backing off after a failed
/// launch. They depend only on the item's own progression executions, so
/// the stuck report reads them from their own cheap view.
fn run_state_select(cooldown: &str) -> String {
    let in_cooldown = in_cooldown_sql("t", cooldown, false);
    let in_completed_cooldown = in_cooldown_sql("t", cooldown, true);
    let infrastructure_failing = infrastructure_failing_sql("t");
    let launch_backoff_until = launch_backoff_until_sql("t");
    format!(
        "EXISTS (SELECT 1 FROM work_executions lx
                 WHERE lx.work_item_id = t.id AND lx.kind = 'progression'
                   AND lx.status IN {LIVE_OR_PENDING}) AS progression_live,
         {in_cooldown} AS in_cooldown,
         {in_completed_cooldown} AS in_completed_cooldown,
         ({infrastructure_failing}) AS infrastructure_failing,
         {launch_backoff_until} AS launch_backoff_until"
    )
}

fn views_sql() -> String {
    let stuck_after = limit_sql(METADATA_KEY_STUCK_AFTER_SECS, DEFAULT_STUCK_AFTER_SECS);
    let cooldown = limit_sql(METADATA_KEY_COOLDOWN_SECS, DEFAULT_COOLDOWN_SECS);
    let (max_creates, create_window) = create_budget_limit_sqls();
    let parked = parked_task_sql("t");
    let human_held = human_held_sql("t");
    let stuck_kind = stuck_kind_sql("t", "root");
    let stuck_since = stuck_since_sql("t");
    let no_live_work = no_live_work_sql(&family_key_sql("t", "root"));
    let no_inflight_ladder = no_inflight_ladder_sql("t", &family_key_sql("t", "root"));
    let chain_root_t = chain_root_sql("t");
    let chain_root_m = chain_root_sql("m");
    let not_capacity_wait = not_capacity_wait_sql("t");
    let dependency_held = dependency_held_sql("t");
    let ladder_families = ladder_families_select();
    let c5 = format!(
        "(s.stuck_kind IS NOT NULL
                 AND ((s.grace_stamp IS NOT NULL AND CAST(s.grace_stamp AS INTEGER) >= s.stuck_since)
                      OR {NOW} - s.stuck_since >= {stuck_after}))"
    );
    let c6 = "(NOT s.in_cooldown AND s.launch_backoff_until IS NULL AND NOT s.infrastructure_failing AND NOT s.create_budget_exhausted)";
    let create_budget_exhausted = create_budget_exhausted_sql("t", &max_creates, &create_window);
    let run_state = run_state_select(&cooldown);
    let driver_streak_view = crate::post_start_streak::progression_driver_streak_executions_view_sql();
    let (open_prereq_joins, open_prereq_filter) = open_prereq_edge_joins_and_filter();
    let dependency_cycles = crate::work_dependencies::cycle::members_sql();
    format!(
        "{DROP_VIEWS}

         CREATE VIEW progression_dependency_cycles AS {dependency_cycles};

         -- Progression executions belonging to a cross-item driver post-start
         -- failure streak; excluded from per-item infrastructure-failure strikes.
         {driver_streak_view};

         -- Every task with the root of its revision chain, walked up from the
         -- task. A revision whose parent is missing roots at itself, as
         -- `chain_root` does; a task in a parent cycle has no row.
         CREATE VIEW progression_chain_roots AS
         SELECT m.id AS task_id, {chain_root_m} AS root_id
         FROM tasks m
         WHERE {chain_root_m} IS NOT NULL;

         -- Tasks that share a PR: a chain shares its root's PR, and unrelated
         -- items bound to the same PR share it too. A single join over `tasks`,
         -- so a lookup by `task_id` costs that task's chain walk.
         CREATE VIEW progression_family_keys AS
         SELECT m.id AS task_id,
                r.id AS root_id,
                COALESCE(NULLIF(r.pr_url, ''), NULLIF(m.pr_url, ''), r.id) AS family_key
         FROM tasks m
         JOIN tasks r ON r.id = {chain_root_m};

         -- Follow waiting gates only back to actual progressing work. UNION
         -- terminates cycles; a cycle of idle waits cannot keep itself live.
         -- Both arms start from live or waiting executions and seek dependency
         -- edges and family keys from them, never scanning retained edges.
         CREATE VIEW progression_live_families AS
         WITH RECURSIVE waiting_edges(prerequisite_family, dependent_family) AS MATERIALIZED (
             SELECT pk.family_key, dk.family_key
             FROM work_executions e
             CROSS JOIN work_item_dependencies d
               ON d.dependent_id = e.work_item_id AND d.relation = 'blocks'
             {open_prereq_joins}
             CROSS JOIN progression_family_keys pk ON pk.task_id = COALESCE(m.id, p.id)
             CROSS JOIN progression_family_keys dk ON dk.task_id = e.work_item_id
             WHERE e.status = 'waiting_dependency'
               AND {open_prereq_filter}
               AND dk.family_key NOT IN (
                   SELECT ck.family_key FROM progression_dependency_cycles c
                   CROSS JOIN progression_family_keys ck ON ck.task_id = c.work_item_id)
         ),
         live(family_key) AS (
             SELECT k.family_key FROM work_executions e
             CROSS JOIN progression_family_keys k ON k.task_id = e.work_item_id
             WHERE e.status IN ('queued','ready','claimed','running','waiting_human','waiting_dependency')
               AND (e.status <> 'waiting_dependency' OR e.kind = 'progression')
             UNION
             SELECT w.dependent_family FROM live l
             JOIN waiting_edges w ON w.prerequisite_family = l.family_key
         )
         SELECT family_key FROM live;

         -- The in-flight CI-fix and conflict-resolution attempts, by family.
         CREATE VIEW progression_ladder_families AS
         {ladder_families};

         -- `+t.deleted_at` keeps the open-task filters off `tasks_product_idx`:
         -- with statistics the planner otherwise skip-scans that index, which
         -- covers every task ever created, to find the open ones.
         CREATE VIEW progression_run_state AS
         SELECT t.id AS work_item_id, {run_state}
         FROM tasks t
         WHERE +t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived');

         -- Every clause except clause 4. Dependency health is independent of
         -- the prerequisite's eligibility, grace, cooldown and budgets.
         CREATE VIEW progression_candidate_base AS
         SELECT s.work_item_id AS work_item_id,
                s.stuck_kind AS stuck_kind,
                s.stuck_since AS stuck_since,
                (s.grace_stamp IS NOT NULL AND CAST(s.grace_stamp AS INTEGER) >= s.stuck_since) AS grace_waived,
                s.c1_eligible AS c1_eligible,
                s.c2_no_live_work AS c2_no_live_work,
                s.c2_no_inflight_ladder AS c2_no_inflight_ladder,
                s.c3_not_capacity_wait AS c3_not_capacity_wait,
                {c5} AS c5_stuck_long_enough,
                {c6} AS c6_cooldown_and_budget_clear,
                s.progression_live AS progression_live,
                s.in_cooldown AS in_cooldown,
                s.infrastructure_failing AS infrastructure_failing,
                s.launch_backoff_until AS launch_backoff_until
         FROM (
             SELECT t.id AS work_item_id,
                    {stuck_kind} AS stuck_kind,
                    {stuck_since} AS stuck_since,
                    t.progression_grace_waived_at AS grace_stamp,
                    (NOT {parked} AND NOT {human_held}) AS c1_eligible,
                    {no_live_work} AS c2_no_live_work,
                    {no_inflight_ladder} AS c2_no_inflight_ladder,
                    {not_capacity_wait} AS c3_not_capacity_wait,
                    {create_budget_exhausted} AS create_budget_exhausted,
                    {run_state}
             FROM tasks t
             LEFT JOIN tasks root ON root.id = {chain_root_t}
             WHERE +t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')
         ) s;

         CREATE VIEW progression_candidate_clauses AS
         SELECT b.work_item_id AS work_item_id,
                b.stuck_kind AS stuck_kind,
                b.stuck_since AS stuck_since,
                b.grace_waived AS grace_waived,
                b.c1_eligible AS c1_eligible,
                b.c2_no_live_work AS c2_no_live_work,
                b.c2_no_inflight_ladder AS c2_no_inflight_ladder,
                b.c3_not_capacity_wait AS c3_not_capacity_wait,
                (t.blocked_reason IS NOT 'dependency' OR NOT ({dependency_held})) AS c4_dependency_clear,
                b.c5_stuck_long_enough AS c5_stuck_long_enough,
                b.c6_cooldown_and_budget_clear AS c6_cooldown_and_budget_clear,
                b.progression_live AS progression_live,
                b.in_cooldown AS in_cooldown,
                b.infrastructure_failing AS infrastructure_failing,
                b.launch_backoff_until AS launch_backoff_until,
                ({dependency_held}) AS dependency_held
         FROM progression_candidate_base b
         JOIN tasks t ON t.id = b.work_item_id;

         -- Cheapest clauses first: the stuck-age clause reconstructs the item's
         -- stuck episode from its ledger, so it runs only for rows every other
         -- clause admits.
         CREATE VIEW progression_candidates AS
         SELECT work_item_id, stuck_kind, stuck_since, grace_waived
         FROM progression_candidate_clauses
         WHERE stuck_kind IS NOT NULL AND c1_eligible AND c6_cooldown_and_budget_clear
           AND c3_not_capacity_wait AND c4_dependency_clear
           AND c2_no_live_work AND c2_no_inflight_ladder AND c5_stuck_long_enough;"
    )
}

/// One row of `progression_candidates`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressionCandidate {
    pub work_item_id: String,
    /// The `S<n>_...` stuck-state code, the prefix of the stuck report's
    /// classification.
    pub stuck_kind: String,
    /// Epoch seconds the item's current stuck state began.
    pub stuck_since: i64,
    /// The item was nominated before `progression.stuck_after` because a
    /// producer waived the grace.
    pub grace_waived: bool,
}

/// One row of `progression_candidate_clauses`: every clause of the predicate for
/// one open item, and the facts behind the buckets that name progression.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ProgressionClauses {
    pub work_item_id: String,
    /// The stuck state, or `None` when the item is in none a progression agent
    /// addresses.
    pub stuck_kind: Option<String>,
    pub stuck_since: i64,
    pub grace_waived: bool,
    /// Clause 1: not parked and not a human hold.
    pub eligible_item: bool,
    /// Clause 2, execution half: nothing live or pending on the item, its
    /// revisions or its PR.
    pub no_live_work: bool,
    /// Clause 2, ladder half: no in-flight CI-fix or conflict-resolution
    /// attempt doing work on the family, excluding the candidate's own attempt.
    #[builder(default = true)]
    pub no_inflight_ladder: bool,
    /// Clause 3: not waiting on capacity.
    pub not_capacity_wait: bool,
    /// Clause 4: not an ordinary wait on unfinished prerequisite work.
    pub dependency_clear: bool,
    /// Clause 5: in a stuck state for long enough, or the grace was waived.
    pub stuck_long_enough: bool,
    /// Clause 6: outside the cooldown, under the failure budget, and under the
    /// per-item create budget.
    pub cooldown_and_budget_clear: bool,
    /// A progression execution of the item is live or pending.
    pub progression_live: bool,
    /// Inside the cooldown after a progression run.
    pub in_cooldown: bool,
    /// The last progression runs all ended in infrastructure failure.
    pub infrastructure_failing: bool,
}

impl ProgressionClauses {
    /// Every clause holds: the item is a progression candidate.
    pub fn is_candidate(&self) -> bool {
        self.failing_clauses().is_empty()
    }

    /// The clauses that do not hold, as `(number, plain-words reason)`.
    pub fn failing_clauses(&self) -> Vec<(u8, &'static str)> {
        [
            (
                1,
                self.eligible_item,
                "parked, or waiting on a human (a question, a refusal, or a decision only the owner can make)",
            ),
            (
                2,
                self.no_live_work && self.no_inflight_ladder,
                if self.no_live_work {
                    "a CI-fix or conflict-resolution attempt is in flight on the item, its revisions, or its PR"
                } else {
                    "work is already live or pending on the item, its revisions, or its PR"
                },
            ),
            (
                3,
                self.not_capacity_wait,
                "waiting for a worker slot, the cap, or a pause",
            ),
            (
                4,
                self.dependency_clear,
                "waiting on unfinished prerequisite work; progress or repair the prerequisite first",
            ),
            (
                5,
                self.stuck_long_enough,
                "not in a stuck state a progression agent addresses, or not stuck for long enough yet",
            ),
            (
                6,
                self.cooldown_and_budget_clear,
                "inside the cooldown or launch backoff after a progression run, progression failed twice in a row, or the create budget is exhausted",
            ),
        ]
        .into_iter()
        .filter(|(_, holds, _)| !holds)
        .map(|(number, _, reason)| (number, reason))
        .collect()
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Whether progression is backing off after failed launches, and until
    /// when. `None` when no item is waiting on one.
    ///
    /// An item counts when its latest progression run failed to launch
    /// ([`launch_failed_sql`]) or died from a host-environment error
    /// ([`environment_failed_sql`]), the launch backoff from that run is still running,
    /// and every other clause that does not depend on time or on the run
    /// history holds, so the backoff is the one thing between the item and
    /// its next run. An item that stopped being stuck, was parked, or picked
    /// up live work in the meantime is not waiting on progression at all.
    pub fn progression_launch_backoff(&self) -> Result<Option<ProgressionLaunchBackoff>> {
        // The clause view below covers every open task: read it on an
        // independent connection so the shared one stays free for writers.
        let reader = self.reader()?;
        let conn = reader.connect()?;
        // The run-state view is cheap; the clause view is the expensive one,
        // so it is only read when some item is inside such a backoff.
        let any: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM progression_run_state WHERE launch_backoff_until IS NOT NULL)",
            [],
            |row| row.get(0),
        )?;
        if !any {
            return Ok(None);
        }
        let mut stmt = conn.prepare(&launch_backoff_sql())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let Some((_, latest_execution_id, latest_failure_epoch_s, latest_error)) = rows.first().cloned() else {
            return Ok(None);
        };
        Ok(Some(ProgressionLaunchBackoff {
            waiting_items: rows.len(),
            next_attempt_epoch_s: rows.iter().map(|row| row.0).min().unwrap_or_default(),
            latest_execution_id,
            latest_failure_epoch_s,
            latest_error,
        }))
    }

    /// The progression candidates, oldest-stuck first. `limit` bounds how many
    /// are returned; `None` returns them all.
    pub fn list_progression_candidates(&self, limit: Option<usize>) -> Result<Vec<ProgressionCandidate>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT work_item_id, stuck_kind, stuck_since, grace_waived FROM progression_candidates
             ORDER BY stuck_since ASC, work_item_id ASC LIMIT ?1",
        )?;
        let limit = limit.map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX));
        let rows = stmt.query_map([limit], read_candidate)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every clause of the predicate for one item, or `None` when the item is
    /// not an open, non-deleted task (finished, deleted, a project, or unknown).
    pub fn progression_clauses(&self, work_item_id: &str) -> Result<Option<ProgressionClauses>> {
        let conn = self.connect()?;
        read_clauses(&conn, work_item_id)
    }

    /// Mint a `ready` progression execution for `work_item_id`, bound to the
    /// stuck item itself, if the item is *still* a candidate. The check and the
    /// insert share one transaction, so an item that other work picked up since
    /// it was listed is not minted a second writer. Consumes the item's
    /// grace-waiver stamp. Returns `None` when the item is no longer a
    /// candidate.
    ///
    /// Re-evaluating the predicate for one item costs about as much as listing
    /// every candidate, so a caller with many items uses
    /// [`Self::mint_progression_executions`] instead.
    pub fn mint_progression_execution(&self, work_item_id: &str) -> Result<Option<WorkExecution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let still_candidate: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM progression_candidates WHERE work_item_id = ?1)",
            [work_item_id],
            |row| row.get(0),
        )?;
        if !still_candidate {
            return Ok(None);
        }
        let execution = insert_progression_execution(&tx, work_item_id)?;
        tx.commit()?;
        Ok(Some(execution))
    }

    /// Mint a `ready` progression execution for every current candidate, oldest
    /// stuck first. A freshly minted `ready` run is live work on that family:
    /// later candidates that share its `family_key` are skipped so one pass
    /// never gives two writers to the same PR family. Before any run is minted
    /// the escalation ladder (`progression_ladder`) is asked about every
    /// candidate: one whose attempts have run out is asked about, not given
    /// another run, and is reported in [`ProgressionMint::asked`]. An item
    /// whose execution cannot be inserted (for example its repository cannot
    /// be resolved) is skipped and reported; it does not stop the rest.
    ///
    /// The candidate predicate is evaluated over every open task, so the
    /// candidates are read on an independent connection, in one deferred
    /// snapshot, holding neither the writer lock nor the shared connection.
    /// The write transaction that follows evaluates the same predicate again
    /// for those items only, sought by id, and mints only the ones that are
    /// still candidates: an item that other work picked up, or that another
    /// pass minted a run for, between the read and the write is not given a
    /// second writer. An item that became a candidate after the read waits for
    /// the next pass. See
    /// [`Self::mint_cleared_progression_executions_in_one_transaction`] for
    /// the single-transaction fallback used when
    /// `progression_sweep_split_transaction` is off.
    pub fn mint_progression_executions(&self) -> Result<ProgressionMint> {
        self.mint_cleared_progression_executions(None)
    }

    /// [`Self::mint_progression_executions`] restricted to the candidates in
    /// `cleared`, when one is given. The sweep's network gate
    /// (`progression_network`) examines every candidate before a pass mints,
    /// and clears the ones an agent may be spent on; a candidate it is holding
    /// for a network or infrastructure failure, has just restarted, or has not
    /// examined yet (it became a candidate after the gate read the list) is
    /// neither minted a run nor put to the ladder in this pass.
    pub fn mint_cleared_progression_executions(&self, cleared: Option<&HashSet<String>>) -> Result<ProgressionMint> {
        self.mint_cleared_progression_executions_with(cleared, &|| {})
    }

    /// [`Self::mint_cleared_progression_executions`] with `between` run after
    /// the candidates are read and before the write transaction begins, while
    /// no connection is held. Tests use it to change the database in between.
    pub(crate) fn mint_cleared_progression_executions_with(
        &self,
        cleared: Option<&HashSet<String>>,
        between: &dyn Fn(),
    ) -> Result<ProgressionMint> {
        // Before the candidates are read: an item whose question is withdrawn
        // here is a candidate again in this same pass. Probe on the reader
        // connection first so idle passes skip the write lock; the retraction
        // re-evaluates inside the write transaction when a candidate exists.
        let has_retractable = {
            let reader = self.reader()?;
            let conn = reader.connect()?;
            crate::progression_ladder::has_retractable_questions(&conn)?
        };
        let retraction = if has_retractable {
            let mut conn = self.connect()?;
            let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut pending = PendingEvents::new();
            let retraction = crate::progression_ladder::retract_unwarranted_questions(&mut tx, &mut pending)?;
            commit_and_publish(tx, pending, self.event_bus())?;
            retraction
        } else {
            crate::progression_ladder::LadderRetraction::default()
        };
        let read = self.read_progression_pass(cleared)?;
        between();
        let mut mint = self.mint_read_progression_pass(&read)?;
        mint.retracted = retraction.retracted;
        let mut ladder_failed = retraction.failed;
        ladder_failed.append(&mut mint.ladder_failed);
        mint.ladder_failed = ladder_failed;
        Ok(mint)
    }

    /// The read half of a pass: the candidates (restricted to `cleared`, when
    /// one is given) and the items whose progression runs all died, read in one
    /// deferred snapshot on an independent connection.
    pub(crate) fn read_progression_pass(&self, cleared: Option<&HashSet<String>>) -> Result<ProgressionPassRead> {
        let reader = self.reader()?;
        let mut conn = reader.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let mut candidates = {
            let mut stmt = tx.prepare(
                "SELECT work_item_id FROM progression_candidates
                 ORDER BY stuck_since ASC, work_item_id ASC",
            )?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        candidates.retain(|id| cleared.is_none_or(|cleared| cleared.contains(id)));
        let infrastructure_failed = crate::progression_ladder::infrastructure_failed_items(&tx, None)?;
        tx.commit()?;
        Ok(ProgressionPassRead {
            candidates,
            infrastructure_failed,
        })
    }

    /// The write half of a pass: re-check what `read` named inside one
    /// `IMMEDIATE` transaction, by id, then run the ladder and mint. Nothing
    /// is written, and the writer lock is not taken, when the read named
    /// nothing.
    pub(crate) fn mint_read_progression_pass(&self, read: &ProgressionPassRead) -> Result<ProgressionMint> {
        if read.candidates.is_empty() && read.infrastructure_failed.is_empty() {
            return Ok(ProgressionMint::default());
        }
        let mut conn = self.connect()?;
        let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let infrastructure_failed =
            crate::progression_ladder::infrastructure_failed_items(&tx, Some(&read.infrastructure_failed))?;
        let candidates = if read.candidates.is_empty() {
            Vec::new()
        } else {
            let mut stmt = tx.prepare(&recheck_candidates_sql())?;
            stmt.query_map([serde_json::to_string(&read.candidates)?], read_candidate_with_family)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mint = mint_in_transaction(&mut tx, &mut pending, infrastructure_failed, candidates)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(mint)
    }

    /// Single-transaction fallback for a sweep pass: runs the retraction,
    /// candidate predicate, and mint in one `IMMEDIATE` transaction. The sweep
    /// uses this only when the `progression_sweep_split_transaction` kill
    /// switch is off.
    pub fn mint_cleared_progression_executions_in_one_transaction(
        &self,
        cleared: Option<&HashSet<String>>,
    ) -> Result<ProgressionMint> {
        let mut conn = self.connect()?;
        let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let retraction = crate::progression_ladder::retract_unwarranted_questions(&mut tx, &mut pending)?;
        let candidates = {
            let mut stmt = tx.prepare(&format!(
                "{} ORDER BY c.stuck_since ASC, c.work_item_id ASC",
                candidate_with_family_select()
            ))?;
            let mut candidates = stmt
                .query_map([], read_candidate_with_family)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            candidates.retain(|(candidate, _)| cleared.is_none_or(|cleared| cleared.contains(&candidate.work_item_id)));
            candidates
        };
        let infrastructure_failed = crate::progression_ladder::infrastructure_failed_items(&tx, None)?;
        let mut mint = mint_in_transaction(&mut tx, &mut pending, infrastructure_failed, candidates)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        mint.retracted = retraction.retracted;
        let mut ladder_failed = retraction.failed;
        ladder_failed.append(&mut mint.ladder_failed);
        mint.ladder_failed = ladder_failed;
        Ok(mint)
    }
}

/// What the read half of a pass found; see
/// [`WorkDb::mint_cleared_progression_executions`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ProgressionPassRead {
    /// Candidate ids, oldest stuck first.
    pub candidates: Vec<String>,
    /// Items the ladder should ask about because their runs all died.
    pub infrastructure_failed: Vec<String>,
}

/// The items waiting out a launch backoff, with the latest failed launch of
/// each; see [`WorkDb::progression_launch_backoff`].
pub(crate) fn launch_backoff_sql() -> String {
    let attempt = attempt_sql("x", "c");
    format!(
        "SELECT c.launch_backoff_until, x.id,
                COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER)),
                COALESCE(x.last_error, '')
         FROM (SELECT work_item_id AS id, launch_backoff_until FROM progression_candidate_clauses
               WHERE launch_backoff_until IS NOT NULL AND NOT progression_live AND stuck_kind IS NOT NULL
                 AND c1_eligible AND c2_no_live_work AND c2_no_inflight_ladder
                 AND c3_not_capacity_wait AND c4_dependency_clear) c
         JOIN work_executions x ON x.id = (SELECT x.id FROM work_executions x WHERE {attempt}
                                           ORDER BY x.created_at DESC, x.id DESC LIMIT 1)
         ORDER BY 3 DESC, x.id DESC"
    )
}

/// The write half's re-check: the candidates among the ids in `?1` (a JSON
/// array) that are still candidates, with their family keys, oldest stuck
/// first. Each id is sought, so it costs those items only.
pub(crate) fn recheck_candidates_sql() -> String {
    format!(
        "{} WHERE c.work_item_id = ids.value
         ORDER BY c.stuck_since ASC, c.work_item_id ASC",
        candidate_with_family_select_over("json_each(?1) ids CROSS JOIN")
    )
}

/// Candidate rows with their family key; the caller appends `WHERE` and
/// `ORDER BY`. The key is a correlated lookup so it is sought per candidate
/// rather than materialized for every task.
fn candidate_with_family_select() -> String {
    candidate_with_family_select_over("")
}

/// [`candidate_with_family_select`] with `driver` put before the candidate
/// view in the `FROM` clause: `json_each(?1) ids CROSS JOIN` makes the id list
/// the outer loop, so each candidate is sought by id instead of the open tasks
/// being walked and filtered.
fn candidate_with_family_select_over(driver: &str) -> String {
    format!(
        "SELECT c.work_item_id, c.stuck_kind, c.stuck_since, c.grace_waived,
                COALESCE((SELECT fk.family_key FROM progression_family_keys fk WHERE fk.task_id = c.work_item_id),
                         c.work_item_id)
         FROM {driver} progression_candidates c"
    )
}

fn read_candidate_with_family(row: &rusqlite::Row<'_>) -> rusqlite::Result<(ProgressionCandidate, String)> {
    Ok((read_candidate(row)?, row.get::<_, String>(4)?))
}

/// The ladder and the mint for candidates established inside `tx`.
fn mint_in_transaction(
    tx: &mut rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    infrastructure_failed: Vec<String>,
    candidates: Vec<(ProgressionCandidate, String)>,
) -> Result<ProgressionMint> {
    // The ladder first: an item whose attempts have run out is asked about
    // (and parked on the question) instead of being given another run.
    let pass = crate::progression_ladder::run_pass(tx, pending, infrastructure_failed, candidates)?;
    let mut mint = ProgressionMint {
        asked: pass.asked,
        ladder_failed: pass.failed,
        ..Default::default()
    };
    let mut minted_families = HashSet::new();
    for (candidate, family_key) in pass.mintable {
        if minted_families.contains(&family_key) {
            continue;
        }
        let savepoint = tx.savepoint()?;
        match insert_progression_execution(&savepoint, &candidate.work_item_id) {
            Ok(execution) => {
                savepoint.commit()?;
                minted_families.insert(family_key);
                mint.minted.push((candidate, execution));
            }
            Err(error) => {
                // Dropping the savepoint rolls this item back. The family is
                // still free, so a later member can be tried.
                drop(savepoint);
                mint.failed.push((candidate, format!("{error:#}")));
            }
        }
    }
    Ok(mint)
}

/// What one [`WorkDb::mint_progression_executions`] pass did.
#[derive(Debug, Default)]
pub struct ProgressionMint {
    /// Candidates a `ready` progression execution was minted for, oldest stuck
    /// first.
    pub minted: Vec<(ProgressionCandidate, WorkExecution)>,
    /// Candidates the insert failed for, with the reason.
    pub failed: Vec<(ProgressionCandidate, String)>,
    /// Items the escalation ladder asked the owner about instead of minting a
    /// run for (`progression_ladder`).
    pub asked: Vec<crate::progression_ladder::LadderQuestion>,
    /// Items the ladder meant to ask about and could not (the question could
    /// not be filed), or whose unwarranted question it could not withdraw,
    /// with the reason. They are not minted a run either: that
    /// would be the attempt the ladder ruled out. The next pass tries again.
    pub ladder_failed: Vec<(String, String)>,
    /// Items whose infrastructure-failure question the engine withdrew because
    /// the runs it counted never launched (`progression_ladder`). They are
    /// candidates again, in this pass when their cooldown allows.
    pub retracted: Vec<String>,
}

fn read_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProgressionCandidate> {
    Ok(ProgressionCandidate {
        work_item_id: row.get(0)?,
        stuck_kind: row.get(1)?,
        stuck_since: row.get(2)?,
        grace_waived: row.get(3)?,
    })
}

/// Insert the `ready` progression execution for `work_item_id` and consume the
/// item's grace-waiver stamp. The caller has established that the item is a
/// candidate, inside the transaction `conn` belongs to.
fn insert_progression_execution(conn: &Connection, work_item_id: &str) -> Result<WorkExecution> {
    let execution = insert_execution(
        conn,
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::Progression)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;
    conn.execute(
        "UPDATE work_executions SET created_via = ?2 WHERE id = ?1",
        params![execution.id, CREATED_VIA_PROGRESSION_SWEEP],
    )?;
    conn.execute(
        "UPDATE tasks SET progression_grace_waived_at = NULL WHERE id = ?1",
        [work_item_id],
    )?;
    Ok(execution)
}

/// Progression backing off after its agents failed to launch: the stuck items
/// that would be given a run now but for the backoff a failed launch started.
/// Nothing is asked of the owner and nothing is given up: each item is retried
/// when its launch backoff ends. See [`WorkDb::progression_launch_backoff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressionLaunchBackoff {
    /// Items waiting out that launch backoff.
    pub waiting_items: usize,
    /// Epoch seconds at which the first of those launch backoffs ends, which is when
    /// the next launch is attempted.
    pub next_attempt_epoch_s: i64,
    /// The most recent failed launch among those items.
    pub latest_execution_id: String,
    /// Epoch seconds at which it failed.
    pub latest_failure_epoch_s: i64,
    /// Why it failed, as recorded on the execution.
    pub latest_error: String,
}

/// A progression run's footprint on one item; see `progression_run_state`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RunState {
    /// A progression execution of the item is live or pending.
    pub live: bool,
    /// The item is inside the cooldown after a progression run.
    pub in_cooldown: bool,
    /// The item is inside the cooldown after a progression run that completed;
    /// a run that died leaves this false (it only throttles nomination).
    pub in_completed_cooldown: bool,
    /// The last progression runs all ended in infrastructure failure.
    pub infrastructure_failing: bool,
}

/// The run state of every open item that has any progression footprint.
pub(crate) fn run_states(conn: &Connection) -> Result<std::collections::HashMap<String, RunState>> {
    let mut stmt = conn.prepare(
        "SELECT work_item_id, progression_live, in_cooldown, in_completed_cooldown, infrastructure_failing
         FROM progression_run_state
         WHERE progression_live OR in_cooldown OR in_completed_cooldown OR infrastructure_failing",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            RunState {
                live: row.get(1)?,
                in_cooldown: row.get(2)?,
                in_completed_cooldown: row.get(3)?,
                infrastructure_failing: row.get(4)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Clause facts the stuck report shares with the sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SharedClauses {
    /// Clause 1: the item is neither parked nor waiting on a human.
    pub eligible: bool,
    /// An open prerequisite is live, parked, or a progression candidate
    /// (clause 4's raw test, without the item's own `blocked_reason` guard).
    pub dependency_held: bool,
    pub dependency_cycle: bool,
}

/// [`SharedClauses`] for every open item, read in one pass over the clause view.
/// The stuck report consults them per item; reading them once replaces a
/// re-evaluation of the whole candidate graph per item, and means the report and
/// the sweep share one definition of a human hold. An item absent from the map is
/// not an open task.
pub(crate) fn shared_clauses(conn: &Connection) -> Result<std::collections::HashMap<String, SharedClauses>> {
    let mut stmt =
        conn.prepare("SELECT work_item_id, c1_eligible, dependency_held, COALESCE(stuck_kind = 'S4_dependency_cycle', 0) FROM progression_candidate_clauses")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            SharedClauses {
                eligible: row.get(1)?,
                dependency_held: row.get(2)?,
                dependency_cycle: row.get(3)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn read_clauses(conn: &Connection, work_item_id: &str) -> Result<Option<ProgressionClauses>> {
    Ok(conn
        .query_row(
            "SELECT work_item_id, stuck_kind, stuck_since, grace_waived, c1_eligible, c2_no_live_work,
                    c2_no_inflight_ladder, c3_not_capacity_wait, c4_dependency_clear, c5_stuck_long_enough,
                    c6_cooldown_and_budget_clear, progression_live, in_cooldown, infrastructure_failing
             FROM progression_candidate_clauses WHERE work_item_id = ?1",
            [work_item_id],
            |row| {
                Ok(ProgressionClauses::builder()
                    .work_item_id(row.get::<_, String>(0)?)
                    .maybe_stuck_kind(row.get::<_, Option<String>>(1)?)
                    .stuck_since(row.get(2)?)
                    .grace_waived(row.get(3)?)
                    .eligible_item(row.get(4)?)
                    .no_live_work(row.get(5)?)
                    .no_inflight_ladder(row.get(6)?)
                    .not_capacity_wait(row.get(7)?)
                    .dependency_clear(row.get(8)?)
                    .stuck_long_enough(row.get(9)?)
                    .cooldown_and_budget_clear(row.get(10)?)
                    .progression_live(row.get(11)?)
                    .in_cooldown(row.get(12)?)
                    .infrastructure_failing(row.get(13)?)
                    .build())
            },
        )
        .optional()?)
}

impl WorkDb {
    /// Record a `progression` run, its host and its tmux hosting, **without
    /// touching the work item it was sent to diagnose**.
    ///
    /// [`WorkDb::start_execution_run_on_host_with_tmux_hosting`] also advances
    /// the item to `active`, consumes its `autostart` and clears its
    /// `dispatch_failed_*` stamp in the same transaction. For a progression run
    /// that would erase the very evidence of the stuck state the agent is
    /// started to inspect, so this variant writes only the execution and run
    /// rows. The run holds no cube lease: the lease, repo and workspace columns
    /// stay unset and `workspace_path` records the engine-owned scratch
    /// directory it runs in.
    pub fn start_progression_run_on_local_host(
        &self,
        execution_id: &str,
        agent_id: &str,
        scratch_path: &str,
        tmux_hosted: bool,
    ) -> Result<(WorkExecution, WorkRun)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.kind.holds_cube_lease() {
            bail!(
                "execution {execution_id} is a `{}` run; only a progression run may start without a lease",
                execution.kind
            );
        }
        if !execution.status.can_begin_run() {
            bail!(
                "execution {execution_id} is not ready and cannot start a run from status `{}`",
                execution.status
            );
        }

        let now = now_string();
        let updated = tx.execute(
            "UPDATE work_executions
             SET status = 'running',
                 workspace_path = ?2,
                 host_id = 'local',
                 started_at = COALESCE(started_at, ?3),
                 finished_at = NULL,
                 last_error = NULL
             WHERE id = ?1
               AND status IN ('ready', 'claimed')",
            params![execution_id, scratch_path, now],
        )?;
        if updated == 0 {
            let current = query_execution(&tx, execution_id).require("execution", execution_id)?;
            bail!(
                "execution {execution_id} is not ready and cannot start a run from status `{}`",
                current.status
            );
        }

        let run_id = next_id("run");
        tx.execute(
            "INSERT INTO work_runs (
                id, execution_id, agent_id, status, error_text, result_summary, transcript_path,
                artifacts_path, created_at, started_at, finished_at, host_id, tmux_hosted
             ) VALUES (?1, ?2, ?3, 'active', NULL, NULL, NULL, NULL, ?4, ?4, NULL, 'local', ?5)",
            params![run_id, execution_id, agent_id, now, tmux_hosted],
        )?;

        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let overflow = personas::allocate(&tx, &run_id)?;
        let run = query_run(&tx, &run_id)?.with_context(|| format!("missing run after insert: {run_id}"))?;
        let mut pending = PendingEvents::new();
        crate::exec_status_helpers::stage_execution_status_changed(&mut pending, &execution);
        commit_and_publish(tx, pending, self.event_bus())?;
        self.record_persona_overflow(u64::from(overflow));
        Ok((execution, run))
    }

    /// Drive a `progression` execution to the `failed` terminal status and
    /// record `result_summary` as the failure detail on its most recent run,
    /// even when that run was already closed as `completed` by the pane spawn
    /// (the normal case for a pane-hosted worker). The ordinary pane-parked
    /// finalizer always reports `completed`, which would hide a driver error
    /// from the candidate view's infrastructure-failure cap. Never touches the
    /// work item. Idempotent: returns `Ok(None)` if the execution is already
    /// terminal.
    pub fn fail_progression_execution(
        &self,
        execution_id: &str,
        result_summary: &str,
    ) -> Result<Option<WorkExecution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() || execution.kind.holds_cube_lease() {
            return Ok(None);
        }
        let updated = fail_progression_in_transaction(&tx, execution_id, result_summary)?;
        let mut pending = PendingEvents::new();
        stage_execution_terminal(&mut pending, &tx, execution_id, &updated.work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(updated))
    }

    /// End a progression execution that hit its completion-report limit when
    /// its normal blocked declaration could not be recorded: open `question`
    /// and park the item on it (unless the item already has an open/pending
    /// question or another live/pending execution), then fail the execution
    /// in the same transaction.
    pub fn fail_progression_with_question_at_limit(
        &self,
        execution_id: &str,
        result_summary: &str,
        question: &boss_protocol::OperatorQuestion,
    ) -> Result<Option<ProgressionCompletion>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() || execution.kind.holds_cube_lease() {
            return Ok(None);
        }
        let mut pending = PendingEvents::new();
        let mut attentions = Vec::new();
        let has_other_question: bool = tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM operator_questions
                 WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                   AND COALESCE(execution_id, '') <> ?2
             ) OR EXISTS(
                 SELECT 1 FROM operator_question_links
                 WHERE work_item_id = ?1 AND status = 'open'
                   AND COALESCE(execution_id, '') <> ?2
             )",
            params![execution.work_item_id, execution_id],
            |row| row.get(0),
        )?;
        let has_live_work =
            crate::progression_verbs::live_or_pending_execution(&tx, &execution.work_item_id)?.is_some();
        if !has_other_question && !has_live_work {
            crate::run_report_limit::open_question_at_limit_in_tx(&tx, execution_id, question, &mut attentions)?;
            let has_open_for_run: bool = tx.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM operator_questions
                     WHERE execution_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                 ) OR EXISTS(
                     SELECT 1 FROM operator_question_links
                     WHERE execution_id = ?1 AND status = 'open'
                 )",
                [execution_id],
                |row| row.get(0),
            )?;
            if has_open_for_run {
                crate::progression_done::park_awaiting_answer(
                    &tx,
                    &execution.work_item_id,
                    &question.text,
                    "report_limit_progression_question",
                )?;
                stage_task_board_change(&mut pending, &tx, &execution.work_item_id)?;
            }
        }
        let updated = fail_progression_in_transaction(&tx, execution_id, result_summary)?;
        stage_execution_terminal(&mut pending, &tx, execution_id, &updated.work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(ProgressionCompletion {
            execution: updated,
            attentions,
        }))
    }
}

/// Shared failure writes for driver failures and atomic deadline finalization.
pub(crate) fn fail_progression_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    execution_id: &str,
    result_summary: &str,
) -> Result<WorkExecution> {
    let now = now_string();
    let summary = normalize_optional_text(Some(result_summary.to_owned()));
    tx.execute(
        "UPDATE work_runs
             SET status = 'failed',
                 error_text = COALESCE(?2, error_text),
                 result_summary = COALESCE(?2, result_summary),
                 finished_at = COALESCE(finished_at, ?3)
             WHERE id = (SELECT id FROM work_runs WHERE execution_id = ?1
                         ORDER BY created_at DESC, id DESC LIMIT 1)",
        params![execution_id, summary, now],
    )?;
    tx.execute(
        "UPDATE work_executions
         SET status = 'failed', finished_at = ?2, last_error = COALESCE(?3, last_error)
         WHERE id = ?1",
        params![execution_id, now, summary],
    )?;
    query_execution(tx, execution_id).require("execution", execution_id)
}
