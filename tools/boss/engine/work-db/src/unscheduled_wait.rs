//! Why work items with nothing pending are waiting, for any number of items
//! at once.
//!
//! This is the half of the wait classifier (see [`super::queued_wait`]) that
//! reads an item's own row rather than a pending execution: a card the board
//! lists as queued, an `active` item with no run pending or live, and an item
//! in review. The answer comes from the task row, its revision chain, review
//! batches and attention items, none of which the board runtime cache
//! versions, so every board assembly asks again for every such card.
//!
//! [`classify`] therefore reads set-based. Each of the three branches loads
//! what it decides on with a fixed number of statements, each driven from the
//! item ids (`json_each` over one bound array), and decides in memory. The
//! statements a board assembly spends here do not grow with its cards. A
//! single item is classified by passing one item: there is no per-item
//! implementation that could disagree with this one.
//!
//! Each predicate is the one the dispatch machinery uses, read through its
//! `*_among` sibling or its shared SQL fragment, so the classifier names
//! exactly the hold the engine is honouring.
use std::time::Instant;

use super::db_diagnostics::StatementCounter;
use super::queued_wait::DispatchWait;
use super::review_badge::{ReviewKey, review_family_cte};
use super::*;
use boss_engine_storage_values::attention_kinds::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND;
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_AWAITING_DISPATCH, DISPATCH_WAIT_REASON_AWAITING_MERGE,
    DISPATCH_WAIT_REASON_AWAITING_PARENT_PR, DISPATCH_WAIT_REASON_AWAITING_REDISPATCH,
    DISPATCH_WAIT_REASON_AWAITING_REVIEW, DISPATCH_WAIT_REASON_CONFLICT_DEFERRED, DISPATCH_WAIT_REASON_DEFERRED,
    DISPATCH_WAIT_REASON_DELIBERATE_PARK, DISPATCH_WAIT_REASON_DISPATCH_FAILED, DISPATCH_WAIT_REASON_DISPATCH_PAUSED,
    DISPATCH_WAIT_REASON_FOCUS_MODE, DISPATCH_WAIT_REASON_HUMAN_DRIVEN, DISPATCH_WAIT_REASON_HUMAN_REVIEW,
    DISPATCH_WAIT_REASON_INTERACTIVE_CAP, DISPATCH_WAIT_REASON_PARKED, DISPATCH_WAIT_REASON_PR_OPEN,
    DISPATCH_WAIT_REASON_RECOVERY_ATTENTION, DISPATCH_WAIT_REASON_REPO_UNRESOLVED, DISPATCH_WAIT_REASON_REVIEW_BATCH,
    DISPATCH_WAIT_REASON_REVIEW_COMPLETE, DISPATCH_WAIT_REASON_REVIEW_RESERVATION,
    DISPATCH_WAIT_REASON_REVISION_PENDING, DISPATCH_WAIT_REASON_RUN_ENDED, DISPATCH_WAIT_REASON_UNCLASSIFIED,
    DISPATCH_WAIT_REASON_WORKSPACE_POSITIONING_REFUSED, ReviewHeadReview, review_head_wait_label,
    review_reservation_wait_label,
};

/// An item to classify: its row and the status of its most recent execution.
pub(super) struct Candidate<'a> {
    pub task: &'a Task,
    pub latest: Option<&'a ExecutionStatus>,
    /// The execution `latest` describes, as the caller's projection selected
    /// it. `None` means the caller selected none; diagnostics never pick one.
    pub execution_id: Option<&'a str>,
}

/// What classifying the items of one branch cost.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct BranchCost {
    /// Items that reached the branch.
    pub cards: usize,
    /// Statements the branch ran; zero when the caller supplied no counter.
    pub statements: u64,
    pub millis: f64,
}

/// What one [`classify`] call cost, by branch.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct ClassifyCost {
    /// `todo` items with automatic start on.
    pub queued: BranchCost,
    /// `active` items with no run pending or live.
    pub idle_active: BranchCost,
    /// Items in review, or whose latest run is waiting for review.
    pub review: BranchCost,
    /// Open positioning-refusal lookup over the whole candidate set, plus the
    /// selected-execution-kind read used by [`branch_of`], plus the items that
    /// wait was named from. Two statements when the set is non-empty, counted
    /// here so production traces match the statements run.
    pub holds: BranchCost,
}

impl ClassifyCost {
    pub(crate) fn cards(&self) -> usize {
        self.queued.cards + self.idle_active.cards + self.review.cards + self.holds.cards
    }

    pub(crate) fn statements(&self) -> u64 {
        self.queued.statements + self.idle_active.statements + self.review.statements + self.holds.statements
    }

    pub(crate) fn millis(&self) -> f64 {
        self.queued.millis + self.idle_active.millis + self.review.millis + self.holds.millis
    }
}

/// The branch that names an item's wait.
enum Branch {
    Queued,
    IdleActive,
    Review,
    /// The latest run is parked waiting for its PR to merge.
    AwaitingMerge,
}

/// Which branch names `task`'s wait, or `None` when it is not waiting with
/// nothing pending.
fn branch_of(task: &Task, latest: Option<&ExecutionStatus>, latest_kind: Option<&str>) -> Option<Branch> {
    if task.deleted_at.is_none() {
        match latest {
            Some(ExecutionStatus::WaitingReview) => return Some(Branch::Review),
            Some(ExecutionStatus::WaitingMerge) => return Some(Branch::AwaitingMerge),
            // A live PR-review execution is attached to the PR, not doing the
            // item's implementation. Other live kinds on an in_review item
            // (a CI-fix or conflict worker) are not a review of the head.
            Some(ExecutionStatus::Running | ExecutionStatus::WaitingHuman)
                if task.status == TaskStatus::InReview && latest_kind == Some("pr_review") =>
            {
                return Some(Branch::Review);
            }
            _ => {}
        }
    }
    if task.deleted_at.is_some() || latest.is_some_and(|status| !status.is_terminal()) {
        return None;
    }
    match task.status {
        TaskStatus::Todo if task.autostart => Some(Branch::Queued),
        TaskStatus::Active => Some(Branch::IdleActive),
        TaskStatus::InReview => Some(Branch::Review),
        _ => None,
    }
}

/// Classify every candidate that has nothing pending. The result holds an
/// entry for each item in one of the classified states and none for the rest.
///
/// `counter`, when given, attributes statements to branches; it must be the
/// only statement counter on `conn`.
pub(super) fn classify(
    conn: &Connection,
    candidates: &[Candidate<'_>],
    counter: Option<&StatementCounter<'_>>,
    walk: super::queued_wait::RootWalk,
) -> Result<(HashMap<String, DispatchWait>, ClassifyCost)> {
    classify_with_diagnostics(conn, candidates, counter, walk, true)
}

/// The dependency walk describes roots; it does not expose dispatch anomalies.
pub(super) fn classify_for_walk(
    conn: &Connection,
    candidates: &[Candidate<'_>],
) -> Result<HashMap<String, DispatchWait>> {
    classify_with_diagnostics(conn, candidates, None, super::queued_wait::RootWalk::Skip, false).map(|(waits, _)| waits)
}

fn classify_with_diagnostics(
    conn: &Connection,
    candidates: &[Candidate<'_>],
    counter: Option<&StatementCounter<'_>>,
    walk: super::queued_wait::RootWalk,
    diagnostics: bool,
) -> Result<(HashMap<String, DispatchWait>, ClassifyCost)> {
    let mut waits = HashMap::new();
    let ids: Vec<&str> = candidates.iter().map(|candidate| candidate.task.id.as_str()).collect();
    let mut hold_messages = HashMap::new();
    let mut holds = measured(counter, usize::from(!ids.is_empty()), || {
        hold_messages = open_positioning_hold_messages(conn, &ids)?;
        Ok(())
    })?;
    let (mut queued, mut idle_active, mut review) = (Vec::new(), Vec::new(), Vec::new());
    let mut held_cards = 0;
    // Only a live run on an `in_review` item needs its kind, to tell a PR
    // review from a CI-fix or conflict worker.
    let execution_ids: Vec<&str> = candidates
        .iter()
        .filter(|candidate| {
            candidate.task.status == TaskStatus::InReview
                && matches!(
                    candidate.latest,
                    Some(ExecutionStatus::Running | ExecutionStatus::WaitingHuman)
                )
        })
        .filter_map(|candidate| candidate.execution_id)
        .collect();
    let mut kinds = HashMap::new();
    let kind_cost = measured(counter, usize::from(!execution_ids.is_empty()), || {
        kinds = execution_kinds_among(conn, &execution_ids)?;
        Ok(())
    })?;
    holds.statements += kind_cost.statements;
    holds.millis += kind_cost.millis;
    for candidate in candidates {
        // Deleted and terminal rows are not waiting to dispatch. Skip the hold
        // before `branch_of`: a leftover open attention on a done card would
        // otherwise name a `workspace_positioning_refused` wait forever.
        let terminal = candidate.task.deleted_at.is_some()
            || matches!(candidate.task.status, TaskStatus::Done | TaskStatus::Archived);
        // Same predicate as `positioning_hold_active`: the task-row rewrite or
        // the open attention item. Review-phase holds keep `in_review` /
        // `merge_conflict` / `ci_failure`, so the attention set is what names
        // them here — ahead of the Review branch, which would otherwise call
        // them a review-batch or human-review wait.
        if !terminal
            && (candidate.task.blocked_reason.as_deref() == Some(DISPATCH_WAIT_REASON_WORKSPACE_POSITIONING_REFUSED)
                || hold_messages.contains_key(&candidate.task.id))
        {
            held_cards += 1;
            let mut wait = DispatchWait::named(DISPATCH_WAIT_REASON_WORKSPACE_POSITIONING_REFUSED);
            // `blocked_detail` belongs to the hold only when the hold rewrote
            // the row; a review-phase hold leaves the earlier conflict / CI
            // diagnostic there, which must not stand in for cube's message.
            let hold_rewrote_row =
                candidate.task.blocked_reason.as_deref() == Some(DISPATCH_WAIT_REASON_WORKSPACE_POSITIONING_REFUSED);
            wait.label = positioning_hold_label(
                candidate.task.blocked_detail.as_deref().filter(|_| hold_rewrote_row),
                hold_messages.get(&candidate.task.id).map(String::as_str),
            )
            .or(wait.label);
            wait.reads_other_items = true;
            waits.insert(candidate.task.id.clone(), wait);
            continue;
        }
        match branch_of(
            candidate.task,
            candidate.latest,
            candidate.execution_id.and_then(|id| kinds.get(id)).map(String::as_str),
        ) {
            Some(Branch::Queued) => queued.push(candidate),
            Some(Branch::IdleActive) => idle_active.push(candidate.task),
            Some(Branch::Review) => review.push(candidate.task),
            Some(Branch::AwaitingMerge) => {
                waits.insert(
                    candidate.task.id.clone(),
                    DispatchWait::named(DISPATCH_WAIT_REASON_AWAITING_MERGE),
                );
            }
            None => {}
        }
    }
    holds.cards = held_cards;
    let cost = ClassifyCost {
        queued: measured(counter, queued.len(), || classify_queued(conn, &queued, &mut waits))?,
        idle_active: measured(counter, idle_active.len(), || {
            classify_idle_active(conn, &idle_active, &mut waits)
        })?,
        review: measured(counter, review.len(), || {
            classify_review(conn, &review, &mut waits, walk)
        })?,
        holds,
    };
    name_deferred_conflicts(conn, &mut waits)?;
    let unexplained: Vec<_> = candidates
        .iter()
        .filter(|candidate| waits.get(&candidate.task.id).is_some_and(DispatchWait::is_unclassified))
        .map(|candidate| super::wait_diagnostics::Unclassified {
            work_item_id: &candidate.task.id,
            execution_id: candidate.execution_id,
            execution_status: candidate.latest.map(ExecutionStatus::as_str),
        })
        .collect();
    if diagnostics {
        super::wait_diagnostics::log_unclassified(conn, &unexplained);
    }
    Ok((waits, cost))
}

/// The wait of one item whose latest run is parked for its PR to merge.
pub(super) fn merge_wait(conn: &Connection, work_item_id: &str) -> Result<DispatchWait> {
    Ok(if super::conflict_deferral::has_open_deferral(conn, work_item_id)? {
        DispatchWait {
            // Read from the conflict ledger, which no runtime epoch versions.
            reads_other_items: true,
            ..DispatchWait::named(DISPATCH_WAIT_REASON_CONFLICT_DEFERRED)
        }
    } else {
        DispatchWait::named(DISPATCH_WAIT_REASON_AWAITING_MERGE)
    })
}

/// Say so when an item that is only waiting for its merge has a conflicted
/// PR whose resolution is being held until that merge is requested.
///
/// "Waiting for its pull request to merge" and "review complete" are the two
/// answers that would otherwise hide it: the card would read as ready while
/// nothing is going to resolve the conflict until someone asks for the
/// merge. Every other answer names something that has to happen first, so it
/// is left alone. Costs no statement unless a card is waiting for its merge.
fn name_deferred_conflicts(conn: &Connection, waits: &mut HashMap<String, DispatchWait>) -> Result<()> {
    let merge_only: Vec<&str> = waits
        .iter()
        .filter(|(_, wait)| {
            matches!(
                wait.reason.as_deref(),
                Some(DISPATCH_WAIT_REASON_AWAITING_MERGE | DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
            )
        })
        .map(|(id, _)| id.as_str())
        .collect();
    if merge_only.is_empty() {
        return Ok(());
    }
    for id in super::conflict_deferral::open_deferrals_among(conn, &merge_only)? {
        waits.insert(id, DispatchWait::named(DISPATCH_WAIT_REASON_CONFLICT_DEFERRED));
    }
    Ok(())
}

/// The review branch for one item, whatever its status: the classification
/// of a run parked waiting for review.
pub(super) fn review_wait(conn: &Connection, task: &Task, walk: super::queued_wait::RootWalk) -> Result<DispatchWait> {
    let mut waits = HashMap::new();
    classify_review(conn, &[task], &mut waits, walk)?;
    name_deferred_conflicts(conn, &mut waits)?;
    Ok(waits
        .remove(&task.id)
        .expect("the review branch names every item it is given"))
}

/// [`review_wait`] for a set of items.
pub(super) fn review_waits(
    conn: &Connection,
    tasks: &[&Task],
    walk: super::queued_wait::RootWalk,
) -> Result<HashMap<String, DispatchWait>> {
    let mut waits = HashMap::new();
    if !tasks.is_empty() {
        classify_review(conn, tasks, &mut waits, walk)?;
        name_deferred_conflicts(conn, &mut waits)?;
    }
    Ok(waits)
}

fn measured(
    counter: Option<&StatementCounter<'_>>,
    cards: usize,
    work: impl FnOnce() -> Result<()>,
) -> Result<BranchCost> {
    if cards == 0 {
        return Ok(BranchCost::default());
    }
    let statements = || counter.map_or(0, StatementCounter::total);
    let (before, started) = (statements(), Instant::now());
    work()?;
    Ok(BranchCost {
        cards,
        statements: statements() - before,
        millis: started.elapsed().as_secs_f64() * 1000.0,
    })
}

fn name(waits: &mut HashMap<String, DispatchWait>, task: &Task, code: &str) {
    waits.insert(task.id.clone(), DispatchWait::named(code));
}

fn name_composed(
    waits: &mut HashMap<String, DispatchWait>,
    task: &Task,
    code: &str,
    label: String,
    reads_other_items: bool,
    not_before: Option<String>,
) {
    waits.insert(
        task.id.clone(),
        DispatchWait {
            reason: Some(code.to_owned()),
            label: Some(label),
            reads_other_items,
            complete_caption: true,
            not_before,
            ..DispatchWait::default()
        },
    );
}

/// Outstanding required CI a Review-lane card still waits on. Only a poll of
/// `in_progress` or `pending` is that wait; `fail` belongs to CI-failure
/// surfaces, and unpolled (`NULL`) or `unknown` is not treated as a wait so a
/// clean current-head review can show as complete before the first poll.
pub(super) fn ci_names_if_outstanding(task: &Task) -> Option<Vec<String>> {
    ci_names_if_outstanding_parts(task.ci_required_state.as_deref(), task.ci_required_detail.as_deref())
}

fn ci_names_if_outstanding_parts(state: Option<&str>, detail: Option<&str>) -> Option<Vec<String>> {
    match state {
        Some("in_progress" | "pending") => Some(pending_ci_check_names(detail)),
        _ => None,
    }
}

pub(crate) fn pending_ci_check_names(detail: Option<&str>) -> Vec<String> {
    let Some(raw) = detail.filter(|text| !text.trim().is_empty()) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| {
            item.get("is_required").and_then(|v| v.as_bool()).unwrap_or(true)
                && item.get("surface").and_then(|v| v.as_str()) != Some("merge_queue")
                && item
                    .get("conclusion")
                    .and_then(|v| v.as_str())
                    .is_none_or(str::is_empty)
                && !matches!(item.get("state").and_then(|v| v.as_str()), Some("passed" | "failed"))
        })
        .filter_map(|item| item.get("name")?.as_str().map(str::to_owned))
        .filter(|name| !name.trim().is_empty())
        .collect()
}

/// Active or failing required PR-head check names from `ci_required_detail`
/// (excludes passed checks and merge-queue surface entries).
pub(crate) fn ci_check_names(detail: Option<&str>) -> Vec<String> {
    let Some(raw) = detail.filter(|text| !text.trim().is_empty()) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| {
            item.get("is_required").and_then(|v| v.as_bool()).unwrap_or(true)
                && item.get("surface").and_then(|v| v.as_str()) != Some("merge_queue")
                && item.get("state").and_then(|v| v.as_str()) != Some("passed")
        })
        .filter_map(|item| item.get("name")?.as_str().map(str::to_owned))
        .filter(|name| !name.trim().is_empty())
        .collect()
}

fn ids_of<'a>(tasks: &[&'a Task]) -> Vec<&'a str> {
    tasks.iter().map(|task| task.id.as_str()).collect()
}

/// The chain root of every task that is not its own root, each once.
fn other_roots<'a>(tasks: &[&Task], roots: &'a HashMap<String, String>) -> Vec<&'a str> {
    let mut others: Vec<&str> = tasks
        .iter()
        .map(|task| (task.id.as_str(), roots[&task.id].as_str()))
        .filter(|(id, root)| id != root)
        .map(|(_, root)| root)
        .collect();
    others.sort_unstable();
    others.dedup();
    others
}

fn has_pr(pr_url: Option<&str>) -> bool {
    pr_url.is_some_and(|url| !url.trim().is_empty())
}

/// Holds read from the task rows themselves, as the dispatch gates read them,
/// rather than from the caller's copy of the row.
struct RowHolds {
    human_driven: HashSet<String>,
    parked: HashSet<String>,
    deferred: HashSet<String>,
    stopped_work_continuation: bool,
}

impl RowHolds {
    /// `work_item_is_human_driven`, `parking::is_parked` and
    /// `work_item_is_deferred` for every id, in one statement.
    fn load(conn: &Connection, ids: &[&str]) -> Result<Self> {
        let mut holds = Self {
            human_driven: HashSet::new(),
            parked: HashSet::new(),
            deferred: HashSet::new(),
            stopped_work_continuation: true,
        };
        let sql = format!(
            "SELECT t.id,
                    t.deleted_at IS NULL AND COALESCE(t.human_driven, 0) != 0,
                    {parked},
                    t.deleted_at IS NULL AND COALESCE(t.deferred, 0) != 0,
                    {continuation}
             FROM tasks t WHERE t.id IN (SELECT value FROM json_each(?1))",
            parked = parking::parked_task_sql("t"),
            continuation = crate::stopped_work_continuation::enabled_sql(),
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([id_array(ids)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, bool>(4)?,
            ))
        })?;
        for row in rows {
            let (id, human_driven, parked, deferred, continuation) = row?;
            holds.stopped_work_continuation = continuation;
            // Each single-item read answers `false` for an id that is not a
            // task id.
            if !id.starts_with("task_") {
                continue;
            }
            if human_driven {
                holds.human_driven.insert(id.clone());
            }
            if parked {
                holds.parked.insert(id.clone());
            }
            if deferred {
                holds.deferred.insert(id);
            }
        }
        Ok(holds)
    }

    /// Holds shared by idle cards and review handling, including inherited
    /// holds.
    fn of(&self, task: &Task) -> Option<&'static str> {
        if task.human_driven || self.human_driven.contains(&task.id) {
            Some(DISPATCH_WAIT_REASON_HUMAN_DRIVEN)
        } else if task.is_parked() || self.parked.contains(&task.id) {
            Some(DISPATCH_WAIT_REASON_PARKED)
        } else {
            None
        }
    }
}

/// The columns of a task other than the item being classified that a
/// classification consults: a chain root, or a review's findings revision.
struct TaskBrief {
    kind: TaskKind,
    status: TaskStatus,
    pr_url: Option<String>,
    review_required_state: Option<String>,
    deleted: bool,
}

impl TaskBrief {
    fn of(task: &Task) -> Self {
        Self {
            kind: task.kind.clone(),
            status: task.status.clone(),
            pr_url: task.pr_url.clone(),
            review_required_state: task.review_required_state.clone(),
            deleted: task.deleted_at.is_some(),
        }
    }

    fn load(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, Self>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut stmt = conn.prepare(
            "SELECT id, kind, status, pr_url, review_required_state, deleted_at IS NOT NULL
             FROM tasks WHERE id IN (SELECT value FROM json_each(?1))",
        )?;
        let rows = stmt.query_map([id_array(ids)], |row| {
            let (kind, status): (String, String) = (row.get(1)?, row.get(2)?);
            let brief = Self {
                kind: parse_text_column(1, &kind)?,
                status: parse_text_column(2, &status)?,
                pr_url: row.get(3)?,
                review_required_state: row.get(4)?,
                deleted: row.get(5)?,
            };
            Ok((row.get::<_, String>(0)?, brief))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// First-line wait label for a positioning hold: the blocked-row detail when
/// the hold rewrote the task, otherwise the attention body's first line
/// (cube's readable message, prefixed `Workspace blocked:`).
fn positioning_hold_label(blocked_detail: Option<&str>, attention_body: Option<&str>) -> Option<String> {
    if let Some(detail) = blocked_detail.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(detail.to_owned());
    }
    attention_body.and_then(|body| {
        body.lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
    })
}

/// Open positioning-refusal attention bodies, keyed by work item. One
/// statement for the whole candidate set, matching [`open_attention_among`].
fn open_positioning_hold_messages(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT a.work_item_id, a.body_markdown
         FROM work_attention_items a
         WHERE a.status = 'open' AND a.kind = '{kind}'
           AND a.work_item_id IN (SELECT value FROM json_each(?1))",
        kind = DISPATCH_WAIT_REASON_WORKSPACE_POSITIONING_REFUSED,
    ))?;
    let rows = stmt.query_map([id_array(ids)], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Members of `ids` whose latest non-progression execution was abandoned
/// before a worker started: no `started_at` and no `work_runs` row. Those
/// rows are reminted once the item is runnable, so they must not be named
/// `run_ended`.
fn abandoned_never_started_among(conn: &Connection, ids: &[&str]) -> Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let mut stmt = conn.prepare(
        "SELECT e.work_item_id
         FROM work_executions e
         WHERE e.work_item_id IN (SELECT value FROM json_each(?1))
           AND e.kind <> 'progression'
           AND e.status = 'abandoned'
           AND e.started_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM work_runs r WHERE r.execution_id = e.id)
           AND e.id = (
             SELECT e2.id FROM work_executions e2
             WHERE e2.work_item_id = e.work_item_id AND e2.kind <> 'progression'
             ORDER BY e2.created_at DESC, e2.id DESC
             LIMIT 1
           )",
    )?;
    let found = stmt
        .query_map([id_array(ids)], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(found)
}

/// Human-cycle holds on a card or owner, and capacity deferrals anywhere in
/// its review family, including the producing revision. Read both in one batch.
pub(crate) struct ReviewAttentionHolds {
    human: HashSet<String>,
    pub(crate) capacity: HashSet<String>,
    settle_skips: bool,
    merge_request_authorized_roots: HashSet<String>,
    /// The `review_waiting_on_person_in_ready` kill switch, read by the same
    /// statement as the holds.
    waiting_in_ready: bool,
}

pub(crate) fn review_attention_holds_among(
    conn: &Connection,
    ids: &[&str],
    roots: &HashMap<String, String>,
) -> Result<ReviewAttentionHolds> {
    let mut holds = ReviewAttentionHolds {
        human: HashSet::new(),
        capacity: HashSet::new(),
        settle_skips: true,
        merge_request_authorized_roots: HashSet::new(),
        waiting_in_ready: true,
    };
    if ids.is_empty() {
        return Ok(holds);
    }
    let pairs: Vec<_> = ids.iter().map(|id| (*id, roots[*id].as_str())).collect();
    let family = format!(
        "WITH RECURSIVE owners(card, id) AS (
         SELECT value ->> 0, value ->> 1 FROM json_each(?1)), {}",
        super::review_badge::family_recursive_sql!()
    );
    let authorizes =
        super::merge_request_review_policy::authorizes_head_review_sql("owner.id", Some("owner.pr_head_sha"));
    let mut stmt = conn.prepare(&format!(
        "{family} SELECT o.card, a.kind, a.title, a.work_item_id IN (o.card, o.id)
         FROM owners o CROSS JOIN family f ON f.root = o.id
         CROSS JOIN work_attention_items a INDEXED BY work_attention_items_work_item_idx ON a.work_item_id = f.id
         WHERE a.status = 'open' AND a.kind IN ('pr_review_cycle_bound', ?2)
         UNION ALL SELECT DISTINCT o.id, 'merge_request_authorizes', '', 1
         FROM merge_intents active_mi
         CROSS JOIN owners o ON o.id = active_mi.work_item_id
         CROSS JOIN tasks owner ON owner.id = o.id
         WHERE active_mi.status = 'active'
           AND NULLIF(TRIM(owner.pr_head_sha), '') IS NOT NULL
           AND {authorizes}
         UNION ALL SELECT NULL, '', '', {enabled}
         UNION ALL SELECT NULL, 'waiting_in_ready', '', {waiting}",
        enabled = super::review_skip_policy::ENABLED_SQL,
        waiting = super::review_waiting::ENABLED_SQL
    ))?;
    let rows = stmt.query_map(
        params![
            serde_json::to_string(&pairs)?,
            PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND
        ],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        },
    )?;
    for row in rows {
        let (card, kind, title, own) = row?;
        let Some(card) = card else {
            if kind == "waiting_in_ready" {
                holds.waiting_in_ready = own;
            } else {
                holds.settle_skips = own;
            }
            continue;
        };
        if kind == "merge_request_authorizes" {
            holds.merge_request_authorized_roots.insert(card);
        } else if kind == "pr_review_cycle_bound" && own {
            holds.human.insert(card);
        } else if kind == PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND
            && title == super::review_batches::REVIEW_POOL_SLOT_ATTENTION_TITLE
        {
            holds.capacity.insert(card);
        }
    }
    Ok(holds)
}

/// The members of `ids` with an open attention item of one of `kinds`.
/// `kinds` are attention-kind constants, never caller data.
fn open_attention_among(conn: &Connection, ids: &[&str], kinds: &[&str]) -> Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let kinds = kinds
        .iter()
        .map(|kind| format!("'{kind}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut stmt = conn.prepare(&format!(
        "SELECT item.value FROM json_each(?1) item
         WHERE EXISTS(SELECT 1 FROM work_attention_items a
                      WHERE a.work_item_id = item.value AND a.status = 'open' AND a.kind IN ({kinds}))"
    ))?;
    let found = stmt
        .query_map([id_array(ids)], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(found)
}

/// A `todo` card with automatic start on, nothing pending for it and no live
/// run.
///
/// The named reasons are the reconciler's own refusals to mint an execution,
/// in its order (`reconcile_work_item_execution` /
/// `reconcile_revision_execution`). A never-started abandoned latest row is
/// reminted on the next reconcile, so once other holds do not apply it is
/// named [`DISPATCH_WAIT_REASON_AWAITING_DISPATCH`]. When none of the
/// refusals applies and there is no remintable row, the reconciler would
/// have minted one, so a genuine absence is unclassified.
fn classify_queued(
    conn: &Connection,
    cards: &[&Candidate<'_>],
    waits: &mut HashMap<String, DispatchWait>,
) -> Result<()> {
    let ids: Vec<&str> = cards.iter().map(|card| card.task.id.as_str()).collect();
    let holds = RowHolds::load(conn, &ids)?;
    let abandoned: Vec<&str> = cards
        .iter()
        .filter(|card| card.latest == Some(&ExecutionStatus::Abandoned))
        .map(|card| card.task.id.as_str())
        .collect();
    let remintable = abandoned_never_started_among(conn, &abandoned)?;
    let cap_full = !crate::dispatch_admission::interactive_admission_slots_available(conn)?;
    let (mut revisions, mut unowned) = (Vec::new(), Vec::new());
    let continuation = holds.stopped_work_continuation;
    for card in cards {
        let task = card.task;
        let code = if let Some(code) = holds.of(task) {
            code
        } else if task.deferred || holds.deferred.contains(&task.id) {
            DISPATCH_WAIT_REASON_DEFERRED
        } else if continuation && crate::dispatch_admission::owns_delivered_pr(&task.kind, task.pr_url.as_deref()) {
            DISPATCH_WAIT_REASON_PR_OPEN
        } else if card.latest.is_some() && !remintable.contains(&task.id) {
            // The reconciler never mints a replacement after a finished run.
            // A never-started abandoned row is reminted once the item is
            // runnable again; holds above still win, and the unowned /
            // revision fallbacks name it awaiting dispatch rather than
            // unclassified.
            DISPATCH_WAIT_REASON_RUN_ENDED
        } else if task.kind == TaskKind::Revision {
            revisions.push(task);
            continue;
        } else if has_pr(task.pr_url.as_deref()) {
            DISPATCH_WAIT_REASON_PR_OPEN
        } else {
            unowned.push(task);
            continue;
        };
        name(waits, task, code);
    }

    // A revision waits for its chain root's PR. One with no distinct root is
    // its own chain root or has a broken parent link: there is no parent PR
    // to wait for.
    if !revisions.is_empty() {
        let roots = chain_roots(conn, &ids_of(&revisions))?;
        let parents = TaskBrief::load(conn, &other_roots(&revisions, &roots))?;
        for task in revisions {
            let root = &roots[&task.id];
            let awaiting_parent = *root != task.id
                && parents
                    .get(root)
                    .is_some_and(|parent| !has_pr(parent.pr_url.as_deref()));
            name(
                waits,
                task,
                if awaiting_parent {
                    DISPATCH_WAIT_REASON_AWAITING_PARENT_PR
                } else if remintable.contains(&task.id) {
                    DISPATCH_WAIT_REASON_AWAITING_DISPATCH
                } else if mint_held_by_cap(cap_full, task) {
                    DISPATCH_WAIT_REASON_INTERACTIVE_CAP
                } else {
                    DISPATCH_WAIT_REASON_UNCLASSIFIED
                },
            );
        }
    }

    if !unowned.is_empty() {
        let unresolved = repo_unresolved_among(conn, &ids_of(&unowned))?;
        for task in unowned {
            name(
                waits,
                task,
                if unresolved.contains(&task.id) {
                    DISPATCH_WAIT_REASON_REPO_UNRESOLVED
                } else if remintable.contains(&task.id) {
                    DISPATCH_WAIT_REASON_AWAITING_DISPATCH
                } else if mint_held_by_cap(cap_full, task) {
                    DISPATCH_WAIT_REASON_INTERACTIVE_CAP
                } else {
                    DISPATCH_WAIT_REASON_UNCLASSIFIED
                },
            );
        }
    }
    Ok(())
}

/// Cap-full leftover cards that automatic reconcile would skip minting.
fn mint_held_by_cap(cap_full: bool, task: &Task) -> bool {
    cap_full && task.source_automation_id.is_none() && task.priority != crate::critical_priority::PRIORITY_CRITICAL
}

/// An `active` item with no run pending or live. The orphan sweep is what
/// starts a replacement run, so the sweep's own candidate predicate names the
/// ordinary state; the holds it leaves alone are named in turn. Anything
/// else is the anomaly [`DISPATCH_WAIT_REASON_UNCLASSIFIED`].
fn classify_idle_active(conn: &Connection, tasks: &[&Task], waits: &mut HashMap<String, DispatchWait>) -> Result<()> {
    let holds = RowHolds::load(conn, &ids_of(tasks))?;
    let mut rest = Vec::new();
    for task in tasks {
        if let Some(code) = holds.of(task) {
            name(waits, task, code);
        } else if task.deferred || holds.deferred.contains(&task.id) {
            name(waits, task, DISPATCH_WAIT_REASON_DEFERRED);
        } else if task.dispatch_failed_reason.is_some() {
            name(waits, task, DISPATCH_WAIT_REASON_DISPATCH_FAILED);
        } else {
            rest.push(*task);
        }
    }

    let recovery = open_attention_among(
        conn,
        &ids_of(&rest),
        &[ATTENTION_KIND_RECOVERY_PERMANENT, ATTENTION_KIND_RECOVERY_EXHAUSTED],
    )?;
    rest.retain(|task| {
        let flagged = recovery.contains(&task.id);
        if flagged {
            name(waits, task, DISPATCH_WAIT_REASON_RECOVERY_ATTENTION);
        }
        !flagged
    });

    let parked = super::dispatch_admission::deliberately_parked_among(conn, &ids_of(&rest))?;
    rest.retain(|task| {
        let parked = parked.contains(&task.id);
        if parked {
            name(waits, task, DISPATCH_WAIT_REASON_DELIBERATE_PARK);
        }
        !parked
    });
    if rest.is_empty() {
        return Ok(());
    }

    let ids = ids_of(&rest);
    let sweepable: HashSet<String> =
        super::dispatch::orphan_active_sql_candidates(conn, i64::MAX, Some(ids.as_slice()))?
            .into_iter()
            .collect();
    // The sweep leaves these to review handling: a delivered pull request,
    // a completed revision, a live review batch or a review pass that
    // review recovery owns.
    let review_owned = super::dispatch::review_handling_holds(conn, &ids)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT item.value FROM json_each(?1) item WHERE {}",
        super::dispatch::review_recovery_holds_sql("item.value")
    ))?;
    let review_recovery: HashSet<String> = stmt
        .query_map([id_array(&ids)], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Read at most once, and only when the sweep would redispatch something;
    // the pause's exemptions are then read for all of those items together.
    let redispatchable: Vec<&Task> = rest
        .iter()
        .copied()
        .filter(|task| sweepable.contains(&task.id) && !review_owned.contains(&task.id))
        .collect();
    let paused = match redispatchable.is_empty() {
        true => HashSet::new(),
        false => match super::dispatch_admission::PersistedPause::load(conn)? {
            Some(pause) => pause.held_among(conn, &redispatchable)?,
            None => HashSet::new(),
        },
    };
    let mut awaiting_review = Vec::new();
    for task in rest {
        let code = if sweepable.contains(&task.id) && !review_owned.contains(&task.id) {
            if paused.contains(&task.id) {
                DISPATCH_WAIT_REASON_DISPATCH_PAUSED
            } else {
                DISPATCH_WAIT_REASON_AWAITING_REDISPATCH
            }
        } else if review_owned.contains(&task.id) || review_recovery.contains(&task.id) {
            awaiting_review.push(task);
            DISPATCH_WAIT_REASON_AWAITING_REVIEW
        } else {
            DISPATCH_WAIT_REASON_UNCLASSIFIED
        };
        name(waits, task, code);
    }
    name_focus_held_reviews(conn, &awaiting_review, waits)
}

/// A held `active` item (for example a revision kept active after its run
/// completed) whose chain root has an AI review held by dispatch focus: say so
/// instead of the generic "with review and merge handling" phrase.
fn name_focus_held_reviews(
    conn: &Connection,
    tasks: &[&Task],
    waits: &mut HashMap<String, DispatchWait>,
) -> Result<()> {
    if tasks.is_empty() {
        return Ok(());
    }
    let roots = chain_roots(conn, &ids_of(tasks))?;
    let mut owners: Vec<&str> = tasks.iter().map(|task| roots[&task.id].as_str()).collect();
    owners.sort_unstable();
    owners.dedup();
    let live_reviews = live_family_reviews_among(conn, &owners)?;
    if !live_reviews.values().any(LiveFamilyReview::focus_held) {
        return Ok(());
    }
    let focus = super::dispatch_focus::load_dispatch_focus_on(conn)?;
    if !focus.is_active() {
        return Ok(());
    }
    let names = super::dispatch_focus::focus_target_names_for(conn, &focus)?;
    let owner_ci = owner_ci_among(conn, &owners)?;
    for task in tasks {
        let owner = &roots[&task.id];
        if !live_reviews.get(owner).is_some_and(LiveFamilyReview::focus_held) {
            continue;
        }
        let ci = owner_ci.get(owner).cloned().flatten();
        name_composed(
            waits,
            task,
            DISPATCH_WAIT_REASON_FOCUS_MODE,
            review_head_wait_label(ci.as_deref(), ReviewHeadReview::FocusHeld { names: names.clone() }),
            true,
            None,
        );
    }
    Ok(())
}

pub(crate) const HUMAN_HOLD_WAIT_LABEL: &str = "AI review cycle limit reached; decide whether to review or merge";
pub(crate) const CHANGES_REQUESTED_WAIT_LABEL: &str = "requested changes to address before merging";
pub(crate) const REVIEW_REQUIRED_WAIT_LABEL: &str = "approve the pull request on GitHub before merging";

/// Emit an actionable human-review wait, or wait on outstanding required CI first.
fn name_human_review_or_ci(
    waits: &mut HashMap<String, DispatchWait>,
    task: &Task,
    ci: Option<&[String]>,
    human_label: &str,
) {
    if let Some(ci) = ci {
        name_composed(
            waits,
            task,
            DISPATCH_WAIT_REASON_REVIEW_COMPLETE,
            review_head_wait_label(Some(ci), ReviewHeadReview::Complete),
            true,
            None,
        );
    } else {
        name_composed(
            waits,
            task,
            DISPATCH_WAIT_REASON_HUMAN_REVIEW,
            human_label.to_owned(),
            true,
            None,
        );
    }
}

/// Actionable caption when the current head has review findings that did not
/// produce a pending or owed revision, so a person must read them before merging.
pub(crate) fn findings_review_wait_label(findings_count: Option<i64>) -> String {
    match findings_count {
        Some(1) => "1 review finding to read before merging".to_owned(),
        Some(n) if n > 1 => format!("{n} review findings to read before merging"),
        _ => "review findings to read before merging".to_owned(),
    }
}

/// Actionable caption when the current head has review findings held on an
/// unanswered scope-decision chore in Needs Attention.
pub(crate) fn held_scope_decision_wait_label(count: i64) -> String {
    match count {
        1 => "1 review finding held for your decision in Needs Attention".to_owned(),
        n => format!("{n} review findings held for your decision in Needs Attention"),
    }
}

/// An item in review, or one whose latest run is parked waiting for review:
/// which of a human, a review batch, a findings revision, a review
/// reservation or the merge it is waiting for.
fn classify_review(
    conn: &Connection,
    tasks: &[&Task],
    waits: &mut HashMap<String, DispatchWait>,
    walk: super::queued_wait::RootWalk,
) -> Result<()> {
    const HUMAN_REVIEW: &str = DISPATCH_WAIT_REASON_HUMAN_REVIEW;
    let holds = RowHolds::load(conn, &ids_of(tasks))?;
    let mut rest = Vec::new();
    for task in tasks {
        match holds.of(task) {
            Some(code) => name(waits, task, code),
            None => rest.push(*task),
        }
    }
    if rest.is_empty() {
        return Ok(());
    }

    // The PR owner is the chain root; a human may be asked for on either row.
    let roots = chain_roots(conn, &ids_of(&rest))?;
    let ReviewAttentionHolds {
        human,
        capacity: pool_full,
        settle_skips,
        merge_request_authorized_roots,
        waiting_in_ready,
    } = review_attention_holds_among(conn, &ids_of(&rest), &roots)?;

    let mut owners: Vec<String> = rest.iter().map(|task| roots[&task.id].clone()).collect();
    owners.sort_unstable();
    owners.dedup();
    // Fetch skip state only for human holds, avoiding an extra current-head
    // query on boards without them. Reuse the result for the labels below.
    if !settle_skips {
        rest.retain(|task| {
            if human.contains(&task.id) && !merge_request_authorized_roots.contains(&roots[&task.id]) {
                let ci = ci_names_if_outstanding(task);
                name_human_review_or_ci(waits, task, ci.as_deref(), HUMAN_HOLD_WAIT_LABEL);
                false
            } else {
                true
            }
        });
    }
    if rest.is_empty() {
        return Ok(());
    }
    let mut reviews = None;
    if settle_skips && !human.is_empty() {
        let skip_reviews = super::review_badge::fetch_current_heads(conn, &owners, ReviewKey::Owner)?;
        rest.retain(|task| {
            let skip = skip_reviews
                .get(&roots[&task.id])
                .and_then(|review| review.gate_outcome.as_deref())
                .is_some_and(|outcome| crate::review_verdicts::SKIPPED_GATE_OUTCOMES.contains(&outcome));
            if !skip && human.contains(&task.id) && !merge_request_authorized_roots.contains(&roots[&task.id]) {
                let ci = ci_names_if_outstanding(task);
                name_human_review_or_ci(waits, task, ci.as_deref(), HUMAN_HOLD_WAIT_LABEL);
                return false;
            }
            true
        });
        if rest.is_empty() {
            return Ok(());
        }
        reviews = Some(skip_reviews);
    }

    // A live family `pr_review` (queued / ready / claimed / running) of the
    // owner's current head names the wait before the current-head batch
    // check, so a focus-held or running reviewer is reported as such.
    let mut live_owners: Vec<&str> = rest.iter().map(|task| roots[&task.id].as_str()).collect();
    live_owners.sort_unstable();
    live_owners.dedup();
    let live_reviews = live_family_reviews_among(conn, &live_owners)?;
    let owner_ci = owner_ci_among(conn, &live_owners)?;
    let needs_focus_names = rest
        .iter()
        .any(|task| live_reviews.get(&roots[&task.id]).is_some_and(|live| live.focus_held()));
    let focus = if needs_focus_names {
        Some(super::dispatch_focus::load_dispatch_focus_on(conn)?)
    } else {
        None
    };
    let focus_active = focus.as_ref().is_some_and(|focus| focus.is_active());
    let focus_names = if needs_focus_names && focus_active {
        super::dispatch_focus::focus_target_names_for(conn, focus.as_ref().expect("loaded when names are needed"))?
    } else {
        Vec::new()
    };
    rest.retain(|task| {
        let Some(live) = live_reviews.get(&roots[&task.id]) else {
            return true;
        };
        if let Some(reason) = live.quota_parked_reason.as_deref()
            && live.status == "ready"
        {
            name_composed(
                waits,
                task,
                super::review_batch_quota::parked_wait_code(reason),
                reason.to_owned(),
                true,
                live.not_before.clone(),
            );
            return false;
        }
        let ci = owner_ci
            .get(&roots[&task.id])
            .cloned()
            .unwrap_or_else(|| ci_names_if_outstanding(task));
        let (code, review) = if live.focus_held() && focus_active {
            (
                DISPATCH_WAIT_REASON_FOCUS_MODE,
                ReviewHeadReview::FocusHeld {
                    names: focus_names.clone(),
                },
            )
        } else {
            (DISPATCH_WAIT_REASON_REVIEW_BATCH, ReviewHeadReview::Live)
        };
        let compose = matches!(review, ReviewHeadReview::FocusHeld { .. }) || ci.is_some();
        if let Some(fallback) = live.fallback_label.as_deref().filter(|_| !live.focus_held()) {
            let label = if ci.is_some() {
                format!("{}; {fallback}", review_head_wait_label(ci.as_deref(), review))
            } else {
                fallback.to_owned()
            };
            name_composed(waits, task, code, label, true, None);
        } else if compose {
            name_composed(
                waits,
                task,
                code,
                review_head_wait_label(ci.as_deref(), review),
                true,
                None,
            );
        } else {
            name(waits, task, DISPATCH_WAIT_REASON_REVIEW_BATCH);
        }
        false
    });

    let batched = live_current_head_batch_holds_among(conn, &ids_of(&rest), &roots)?;
    rest.retain(|task| {
        let Some(parked) = batched.get(&task.id) else {
            return true;
        };
        if let Some(reason) = parked.reason.as_deref() {
            name_composed(
                waits,
                task,
                super::review_batch_quota::parked_wait_code(reason),
                reason.to_owned(),
                true,
                parked.not_before.clone(),
            );
            return false;
        }
        let ci = owner_ci
            .get(&roots[&task.id])
            .cloned()
            .unwrap_or_else(|| ci_names_if_outstanding(task));
        if let Some(ci) = ci {
            name_composed(
                waits,
                task,
                DISPATCH_WAIT_REASON_REVIEW_BATCH,
                review_head_wait_label(Some(&ci), ReviewHeadReview::Live),
                true,
                None,
            );
        } else {
            name(waits, task, DISPATCH_WAIT_REASON_REVIEW_BATCH);
        }
        false
    });
    if rest.is_empty() {
        return Ok(());
    }

    // The current-head verdict of each remaining owner, then the rows it and
    // the fallback below read: each owner that is not the item itself, and
    // each findings revision.
    let reviews = match reviews {
        Some(reviews) => reviews,
        None => {
            let mut owners: Vec<String> = rest.iter().map(|task| roots[&task.id].clone()).collect();
            owners.sort_unstable();
            owners.dedup();
            super::review_badge::fetch_current_heads(conn, &owners, ReviewKey::Owner)?
        }
    };
    let mut others = other_roots(&rest, &roots);
    others.extend(
        reviews
            .values()
            .filter_map(|review| review.findings_revision_id.as_deref()),
    );
    others.sort_unstable();
    others.dedup();
    let others = TaskBrief::load(conn, &others)?;

    let mut undecided = Vec::new();
    let mut walk_ids: Vec<(&str, &str)> = Vec::new();
    for task in rest {
        let review = reviews.get(&roots[&task.id]);
        let outcome = review
            .filter(|_| task.review_required_state.as_deref() != Some("approved"))
            .and_then(|review| review.gate_outcome.as_deref());
        let revision_pending = review
            .and_then(|review| review.findings_revision_id.as_deref())
            .and_then(|id| others.get(id))
            .is_some_and(|revision| {
                !revision.deleted
                    && matches!(
                        revision.status,
                        TaskStatus::Todo | TaskStatus::Active | TaskStatus::Blocked
                    )
            });
        let revision_owed = waiting_in_ready && review.is_some_and(|review| review.revision_owed);
        let merge_request_authorizes = merge_request_authorized_roots.contains(&roots[&task.id]);
        if let Some(label) = match outcome {
            Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP) if !merge_request_authorizes => {
                Some("AI review skipped: cycle limit reached. Start a review explicitly")
            }
            Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP) => Some(
                "AI review skipped: no-op; not verified clean. Start a review explicitly for an AI verdict. Merge may proceed if no-op skips link this head to an approved head",
            ),
            _ => None,
        } {
            let ci = owner_ci
                .get(&roots[&task.id])
                .cloned()
                .unwrap_or_else(|| ci_names_if_outstanding(task));
            name_human_review_or_ci(waits, task, ci.as_deref(), label);
        } else if human.contains(&task.id) && !merge_request_authorizes {
            let ci = owner_ci
                .get(&roots[&task.id])
                .cloned()
                .unwrap_or_else(|| ci_names_if_outstanding(task));
            name_human_review_or_ci(waits, task, ci.as_deref(), HUMAN_HOLD_WAIT_LABEL);
        } else if revision_pending || revision_owed {
            name(waits, task, DISPATCH_WAIT_REASON_REVISION_PENDING);
            walk_ids.push((task.id.as_str(), roots[&task.id].as_str()));
        } else if task.review_required_state.as_deref() == Some("changes_requested") {
            let ci = owner_ci
                .get(&roots[&task.id])
                .cloned()
                .unwrap_or_else(|| ci_names_if_outstanding(task));
            name_human_review_or_ci(waits, task, ci.as_deref(), CHANGES_REQUESTED_WAIT_LABEL);
        } else if let Some(review) = review.filter(|review| review.state == AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS) {
            let ci = owner_ci
                .get(&roots[&task.id])
                .cloned()
                .unwrap_or_else(|| ci_names_if_outstanding(task));
            if !waiting_in_ready {
                name(waits, task, HUMAN_REVIEW);
            } else if review.open_scope_decision_count > 0 {
                let label = held_scope_decision_wait_label(review.open_scope_decision_count);
                name_composed(waits, task, HUMAN_REVIEW, label, true, None);
            } else if let Some(ci) = ci {
                // Nothing for a person to do until the required checks finish.
                name_composed(
                    waits,
                    task,
                    DISPATCH_WAIT_REASON_REVIEW_COMPLETE,
                    review_head_wait_label(Some(&ci), ReviewHeadReview::Complete),
                    true,
                    None,
                );
            } else {
                let label = findings_review_wait_label(review.findings_count);
                name_composed(waits, task, HUMAN_REVIEW, label, true, None);
            }
        } else if review.is_some_and(|review| {
            matches!(
                review.state,
                AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING | AI_REVIEW_STATE_REVIEWED_ALL_CLEAR
            )
        }) {
            let ci = owner_ci
                .get(&roots[&task.id])
                .cloned()
                .unwrap_or_else(|| ci_names_if_outstanding(task));
            if let Some(ci) = ci {
                name_composed(
                    waits,
                    task,
                    DISPATCH_WAIT_REASON_REVIEW_COMPLETE,
                    review_head_wait_label(Some(&ci), ReviewHeadReview::Complete),
                    true,
                    None,
                );
            } else {
                name(waits, task, DISPATCH_WAIT_REASON_REVIEW_COMPLETE);
            }
        } else {
            undecided.push(task);
        }
    }
    if undecided.is_empty() {
        apply_wait_roots(conn, waits, &walk_ids, walk)?;
        return Ok(());
    }

    let reserved: HashSet<String> =
        WorkDb::pre_merge_review_admission_candidates_in(conn, Some(ids_of(&undecided).as_slice()))?
            .into_iter()
            .map(|candidate| candidate.task_id)
            .collect();
    let mut merging = Vec::new();
    for task in undecided {
        let state = task.review_required_state.as_deref();
        if reserved.contains(&task.id) || (!settle_skips && pool_full.contains(&task.id)) {
            waits.insert(
                task.id.clone(),
                DispatchWait {
                    reason: Some(DISPATCH_WAIT_REASON_REVIEW_RESERVATION.to_owned()),
                    label: Some(review_reservation_wait_label(pool_full.contains(&task.id))),
                    ..DispatchWait::default()
                },
            );
        } else if state == Some("approved") {
            name(waits, task, DISPATCH_WAIT_REASON_AWAITING_MERGE);
        } else if matches!(state, Some("required" | "review_required")) {
            let ci = owner_ci
                .get(&roots[&task.id])
                .cloned()
                .unwrap_or_else(|| ci_names_if_outstanding(task));
            name_human_review_or_ci(waits, task, ci.as_deref(), REVIEW_REQUIRED_WAIT_LABEL);
        } else {
            let root = &roots[&task.id];
            let own = TaskBrief::of(task);
            let owner = if *root == task.id {
                &own
            } else {
                others.get(root).unwrap_or(&own)
            };
            let merge_only = has_pr(owner.pr_url.as_deref())
                && matches!(owner.review_required_state.as_deref(), None | Some("unknown"))
                && (task_kind_excluded_from_ai_review(&owner.kind)
                    || reviews.get(root).is_some_and(|review| {
                        matches!(
                            review.state,
                            AI_REVIEW_STATE_NOT_REVIEWED | AI_REVIEW_STATE_REVIEW_NOT_REQUIRED
                        )
                    }));
            if merge_only {
                merging.push(task);
            } else {
                name(waits, task, DISPATCH_WAIT_REASON_UNCLASSIFIED);
            }
        }
    }

    // Inspect the owner's family only after the cheap fallback gates pass.
    // Name outstanding work even when there is no AI verdict.
    let mut owners: Vec<&str> = merging.iter().map(|task| roots[&task.id].as_str()).collect();
    owners.sort_unstable();
    owners.dedup();
    let outstanding = family_work_among(conn, &owners)?;
    for task in merging {
        let (revision, reviewer) = outstanding.get(&roots[&task.id]).copied().unwrap_or_default();
        if revision {
            name(waits, task, DISPATCH_WAIT_REASON_REVISION_PENDING);
            walk_ids.push((task.id.as_str(), roots[&task.id].as_str()));
        } else {
            name(
                waits,
                task,
                if reviewer {
                    DISPATCH_WAIT_REASON_REVIEW_BATCH
                } else {
                    DISPATCH_WAIT_REASON_AWAITING_MERGE
                },
            );
        }
    }
    apply_wait_roots(conn, waits, &walk_ids, walk)?;
    Ok(())
}

/// Overlay walked root-blocker captions onto waits that currently stop at an
/// unfinished findings revision. No statements when `walk_ids` is empty.
fn apply_wait_roots(
    conn: &Connection,
    waits: &mut HashMap<String, DispatchWait>,
    walk_ids: &[(&str, &str)],
    walk: super::queued_wait::RootWalk,
) -> Result<()> {
    if walk == super::queued_wait::RootWalk::Skip || walk_ids.is_empty() {
        return Ok(());
    }
    let owners: Vec<&str> = walk_ids.iter().map(|(_, owner)| *owner).collect();
    let resolved = super::wait_root::resolve_among(conn, &owners)?;
    for (id, owner) in walk_ids {
        if let Some(wait) = waits.get_mut(*id) {
            wait.apply_root(&resolved[*owner]);
        }
    }
    Ok(())
}

/// A live `pr_review` execution on a PR owner's family.
struct LiveFamilyReview {
    status: String,
    wait_reason: Option<String>,
    quota_parked_reason: Option<String>,
    not_before: Option<String>,
    fallback_label: Option<String>,
}

impl LiveFamilyReview {
    fn focus_held(&self) -> bool {
        self.wait_reason.as_deref() == Some(DISPATCH_WAIT_REASON_FOCUS_MODE)
            && matches!(self.status.as_str(), "ready" | "queued")
    }
}

/// For each PR owner, the most blocking live family `pr_review` (focus-held
/// ready rows beat running/claimed, which beat other ready rows).
fn live_family_reviews_among(conn: &Connection, owners: &[&str]) -> Result<HashMap<String, LiveFamilyReview>> {
    if owners.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(&live_family_reviews_sql())?;
    let rows = stmt.query_map([id_array(owners)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut live = HashMap::new();
    for row in rows {
        let (owner, status, wait_reason, quota_parked_reason, fallback_label, not_before) = row?;
        let candidate = LiveFamilyReview {
            status,
            wait_reason,
            quota_parked_reason,
            not_before,
            fallback_label,
        };
        match live.get(&owner) {
            Some(existing) if rank_live_review(existing) >= rank_live_review(&candidate) => {}
            _ => {
                live.insert(owner, candidate);
            }
        }
    }
    Ok(live)
}

fn rank_live_review(live: &LiveFamilyReview) -> u8 {
    if live.focus_held() {
        3
    } else if matches!(live.status.as_str(), "running" | "claimed") {
        2
    } else if live.quota_parked_reason.is_some() {
        1
    } else {
        0
    }
}

/// Outstanding CI names for each owner. Absent when the rollup is success.
fn owner_ci_among(conn: &Connection, owners: &[&str]) -> Result<HashMap<String, Option<Vec<String>>>> {
    if owners.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, ci_required_state, ci_required_detail
         FROM tasks WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = stmt.query_map([id_array(owners)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut ci = HashMap::new();
    for row in rows {
        let (id, state, detail) = row?;
        ci.insert(id, ci_names_if_outstanding_parts(state.as_deref(), detail.as_deref()));
    }
    Ok(ci)
}

/// Production SQL for [`live_family_reviews_among`]. Exposed so the query-plan
/// test can `EXPLAIN` the statement the classifier runs.
pub(crate) fn live_family_reviews_sql() -> String {
    format!(
        "{family}
         SELECT f.root, e.status, e.dispatch_wait_reason,
                (SELECT b.quota_parked_reason
                 FROM pr_review_batch_members m
                 JOIN pr_review_batches b ON b.id = m.batch_id
                 WHERE m.execution_id = e.id
                 LIMIT 1),
                CASE WHEN e.status IN ('ready', 'queued') THEN ({fallback_label}) END,
                e.dispatch_not_before
         FROM family f CROSS JOIN tasks t ON t.id = f.id
         CROSS JOIN work_executions e ON e.work_item_id = t.id
         CROSS JOIN tasks owner ON owner.id = f.root
         WHERE t.deleted_at IS NULL
           AND e.kind = 'pr_review'
           AND e.status IN ('ready', 'queued', 'claimed', 'running')
           AND {current_head}",
        family = review_family_cte("SELECT value FROM json_each(?1)", ReviewKey::Owner),
        current_head = current_head_review_predicate("e", "owner"),
        fallback_label = crate::review::light_review_fallback::queued_label_sql("e.id"),
    )
}

/// Kind of each selected execution, keyed by execution id so [`branch_of`]
/// pairs the kind with the same row [`Candidate::latest`] describes.
fn execution_kinds_among(conn: &Connection, execution_ids: &[&str]) -> Result<HashMap<String, String>> {
    if execution_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, kind FROM work_executions
         WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = stmt.query_map([id_array(execution_ids)], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut kinds = HashMap::new();
    for row in rows {
        let (id, kind) = row?;
        kinds.insert(id, kind);
    }
    Ok(kinds)
}

/// SQL predicate: execution `e` is a review of `owner`'s current head.
/// A live pre-merge batch at that SHA matches; an unbatched row matches
/// only when the owner head is unknown or `pr_head_before` actually equals
/// it. A missing `pr_head_before` is not coalesced to the owner head.
pub(crate) fn current_head_review_predicate(execution_alias: &str, owner_alias: &str) -> String {
    format!(
        "(EXISTS (
             SELECT 1 FROM pr_review_batch_members m
             JOIN pr_review_batches b ON b.id = m.batch_id
             WHERE m.execution_id = {e}.id
               AND b.phase = 'pre_merge'
               AND b.status NOT IN ('completed', 'failed')
               AND b.target_sha IS NOT NULL AND TRIM(b.target_sha) != ''
               AND b.target_sha = {owner}.pr_head_sha
         )
         OR (
             NOT EXISTS (
                 SELECT 1 FROM pr_review_batch_members m WHERE m.execution_id = {e}.id
             )
             AND (
                 {owner}.pr_head_sha IS NULL OR TRIM({owner}.pr_head_sha) = ''
                 OR (
                     {e}.pr_head_before IS NOT NULL AND TRIM({e}.pr_head_before) != ''
                     AND TRIM({e}.pr_head_before) = {owner}.pr_head_sha
                 )
             )
         ))",
        e = execution_alias,
        owner = owner_alias,
    )
}

/// Whether `execution` is a review of its PR owner's current head, using the
/// same rule as [`live_family_reviews_sql`].
pub(super) fn review_targets_current_head(conn: &Connection, execution: &WorkExecution) -> Result<bool> {
    let roots = chain_roots(conn, &[execution.work_item_id.as_str()])?;
    let owner_id = roots
        .get(&execution.work_item_id)
        .map(String::as_str)
        .unwrap_or(execution.work_item_id.as_str());
    let sql = format!(
        "SELECT {} FROM work_executions e CROSS JOIN tasks owner ON owner.id = ?2 WHERE e.id = ?1",
        current_head_review_predicate("e", "owner")
    );
    Ok(conn.query_row(&sql, params![execution.id, owner_id], |row| row.get(0))?)
}

/// Whether `execution` is a pre-merge review of a head older than its PR
/// owner's current one: a live pre-merge batch member whose target differs, or
/// an unbatched row whose recorded `pr_head_before` differs. Post-merge
/// reviews and rows with no recorded head are not.
pub(super) fn review_targets_earlier_pre_merge_head(conn: &Connection, execution: &WorkExecution) -> Result<bool> {
    let roots = chain_roots(conn, &[execution.work_item_id.as_str()])?;
    let owner_id = roots
        .get(&execution.work_item_id)
        .map(String::as_str)
        .unwrap_or(execution.work_item_id.as_str());
    Ok(conn.query_row(
        "SELECT owner.pr_head_sha IS NOT NULL AND TRIM(owner.pr_head_sha) != '' AND (
             EXISTS (
                 SELECT 1 FROM pr_review_batch_members m
                 JOIN pr_review_batches b ON b.id = m.batch_id
                 WHERE m.execution_id = e.id
                   AND b.phase = 'pre_merge'
                   AND b.status NOT IN ('completed', 'failed')
                   AND b.target_sha IS NOT NULL AND TRIM(b.target_sha) != ''
                   AND b.target_sha != owner.pr_head_sha
             )
             OR (
                 NOT EXISTS (SELECT 1 FROM pr_review_batch_members m WHERE m.execution_id = e.id)
                 AND e.pr_head_before IS NOT NULL AND TRIM(e.pr_head_before) != ''
                 AND TRIM(e.pr_head_before) != owner.pr_head_sha
             )
         )
         FROM work_executions e CROSS JOIN tasks owner ON owner.id = ?2 WHERE e.id = ?1",
        params![execution.id, owner_id],
        |row| row.get(0),
    )?)
}

#[derive(serde::Deserialize)]
struct ReviewQuotaHold {
    reason: Option<String>,
    not_before: Option<String>,
}

/// Members whose chain root has a live pre-merge batch at the current head,
/// paired with its optional quota hold and structured deadline.
fn live_current_head_batch_holds_among(
    conn: &Connection,
    ids: &[&str],
    roots: &HashMap<String, String>,
) -> Result<HashMap<String, ReviewQuotaHold>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let pairs: Vec<[&str; 2]> = ids
        .iter()
        .map(|id| [*id, roots.get(*id).map_or(*id, String::as_str)])
        .collect();
    let mut stmt = conn.prepare(
        r#"SELECT pair.value ->> 0,
                  (SELECT json_object('reason', b.quota_parked_reason,
                                      'not_before', CAST(b.quota_parked_until AS TEXT))
                   FROM pr_review_batches b
                   CROSS JOIN tasks owner ON owner.id = pair.value ->> 1
                   WHERE b.cycle_root_id = pair.value ->> 1 AND b.phase = 'pre_merge'
                     AND b.status NOT IN ('completed', 'failed')
                     AND (
                         owner.pr_head_sha IS NULL OR TRIM(owner.pr_head_sha) = ''
                         OR (
                             b.target_sha IS NOT NULL AND TRIM(b.target_sha) != ''
                             AND b.target_sha = owner.pr_head_sha
                         )
                     )
                   ORDER BY b.created_at DESC, b.id DESC
                   LIMIT 1)
           FROM json_each(?1) pair
           WHERE EXISTS (
               SELECT 1 FROM pr_review_batches b
               CROSS JOIN tasks owner ON owner.id = pair.value ->> 1
               WHERE b.cycle_root_id = pair.value ->> 1 AND b.phase = 'pre_merge'
                 AND b.status NOT IN ('completed', 'failed')
                 AND (
                     owner.pr_head_sha IS NULL OR TRIM(owner.pr_head_sha) = ''
                     OR (
                         b.target_sha IS NOT NULL AND TRIM(b.target_sha) != ''
                         AND b.target_sha = owner.pr_head_sha
                     )
                 )
           )"#,
    )?;
    let held = stmt
        .query_map([serde_json::to_string(&pairs)?], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    held.into_iter()
        .map(|(id, raw)| Ok((id, serde_json::from_str::<ReviewQuotaHold>(&raw)?)))
        .collect()
}

/// For each PR owner in `owners`, whether its family (the owner and every
/// revision under it) still has a live revision, and whether it has a
/// reviewer run that has not finished. An id that is not a PR owner (a
/// revision left as its own root by a broken parent link) has neither and is
/// absent from the result.
fn family_work_among(conn: &Connection, owners: &[&str]) -> Result<HashMap<String, (bool, bool)>> {
    if owners.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(&family_work_sql())?;
    let rows = stmt.query_map([id_array(owners)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            (row.get::<_, bool>(1)?, row.get::<_, bool>(2)?),
        ))
    })?;
    let mut outstanding = HashMap::new();
    for row in rows {
        let (owner, work) = row?;
        outstanding.insert(owner, work);
    }
    Ok(outstanding)
}

/// Production SQL for [`family_work_among`]. Exposed so the query-plan test
/// can `EXPLAIN` the statement the classifier runs.
///
/// One pass over the families, seeking each member's row and its review runs
/// by index. `CROSS JOIN` fixes that order: left to choose, the planner walks
/// `tasks` or `work_executions` and probes the family instead.
pub(crate) fn family_work_sql() -> String {
    format!(
        "{family}
         SELECT f.root,
                MAX(t.kind = 'revision' AND t.status IN ('todo', 'active', 'blocked')),
                MAX(EXISTS(SELECT 1 FROM work_executions e
                           WHERE e.work_item_id = t.id AND e.kind = 'pr_review'
                             AND e.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')))
         FROM family f CROSS JOIN tasks t ON t.id = f.id
         WHERE t.deleted_at IS NULL
         GROUP BY f.root",
        family = review_family_cte("SELECT value FROM json_each(?1)", ReviewKey::Owner),
    )
}

#[cfg(test)]
mod check_name_tests {
    #[test]
    fn pending_review_and_failed_trunk_are_not_outstanding_required_ci() {
        let detail = serde_json::json!([
            {"name": "Owner Approval", "state": "pending", "is_required": false},
            {"name": "Trunk Merge Queue (main)", "state": "failed", "conclusion": "FAILURE", "is_required": false},
            {"name": "build", "state": "pending", "is_required": true}
        ])
        .to_string();
        assert_eq!(super::pending_ci_check_names(Some(&detail)), vec!["build"]);
    }
}
