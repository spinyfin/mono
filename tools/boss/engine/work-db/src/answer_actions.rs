//! The owner decides; the engine acts.
//!
//! A progression run that needs the owner asks one question. This module makes
//! sure every answer to it does something, in two places:
//!
//! - **When the question is asked** ([`refuse_question_shape`], from the
//!   `run_done` applier). A question may bind a board change to an answer
//!   ([`boss_protocol::AnswerAction`]); each bound change is checked against the
//!   run's neighbourhood and against the board as it stands. A question worded
//!   so that the owner would have to make the change themselves is refused, and
//!   so is one that asks for an action (criterion 1 or 2) with no answer the
//!   engine carries out, because no answer to it could change anything.
//! - **When the owner answers** ([`apply_bound_in_tx`], from the answer
//!   transaction). The change bound to the chosen answer is made as the
//!   answerer, in the transaction that records the answer. If it cannot be
//!   made, the whole answer is refused with the reason and the question stays
//!   open. An answer is never recorded with its change left undone.
//!
//! An answer that carries no bound change still restores the item's stuck
//! state and appends the answer to the item's description for the next
//! progression run. A bound change is made with the owner's authority, not
//! the agent's. The agent's `archive-revision` needs proof that a revision
//! is dead (its parent PR green, or the revision already delivered); the
//! owner's answer is the decision that it is not wanted, so no such proof is
//! asked for. What still refuses a change is a fact, not a permission: a
//! worker is on the revision, or the engine's own start path declines. Only
//! a human answerer may make a bound change.

use super::*;
use crate::moot_ci_fix::retire_attempts_of_closed_revision_in_tx;
use crate::progression_scope::check_progression_scope_on;
use crate::progression_verbs::resolve_target;
use crate::task_status_audit::abandon_cause;
use boss_protocol::{
    AnswerAction, ChoiceDisposition, LAST_STATUS_ACTOR_HUMAN, OperatorAnswer, OperatorAnswerType, OperatorQuestion,
    OperatorQuestionError, OperatorQuestionRecord, OwnerAction, ProgressionQuestionCriterion, RunDoneProposalPayload,
};

/// `tasks.archived_by` for a revision the owner's answer closed.
pub(crate) const ARCHIVE_MECHANISM_OWNER_ANSWER: &str = "operator_answer_archive_revision";

/// How a question must be put instead, appended to every refusal here.
const HOW_TO_ASK: &str = "The owner decides and the engine acts: word each answer as what happens when it is picked, \
     and bind a board change to an answer with `--on-answer '<answer>=<change>'`, where the change is \
     `archive-revision <id>`, `start <id>`, `undepend <dependent-id> <prerequisite-id>`, \
     `set-priority <id> <low|medium|high|critical>`, `stop-worker <id>` or `merge <id>`. Multiple-choice options \
     with `park` or `archive` disposition are also carried out by the engine. A create-prerequisite or \
     link-prerequisite question is carried out without a binding. A different open question cannot be answered by \
     a bound change: ask your own question about the decision it needs.";

/// A bound change resolved against the board: what making it would do.
enum Plan {
    ArchiveRevision(Task),
    Start(Task),
    Undepend {
        dependent: String,
        prerequisite: String,
    },
    SetPriority {
        task: Task,
        priority: String,
    },
    /// The execution a worker is on, and the status it was found in.
    StopWorker {
        task: Task,
        execution_id: String,
        status: String,
    },
    Merge {
        task: Task,
        pr_url: String,
    },
    /// The board is already as the change would leave it.
    AlreadyDone(String),
}

/// An execution a worker is on, or is being started on, for `work_item_id`.
fn worker_on(conn: &Connection, work_item_id: &str) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT id, status FROM work_executions
             WHERE work_item_id = ?1 AND status IN ('claimed','running','waiting_human')
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// The worker (never a progression run) on `work_item_id`: its execution and
/// that execution's status. A pane is attached once the status is `running` or
/// `waiting_human`; `claimed` is the window while it is being spawned.
fn live_worker_on(conn: &Connection, work_item_id: &str) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT id, status FROM work_executions
             WHERE work_item_id = ?1 AND kind <> 'progression'
               AND status IN ('claimed','running','waiting_human')
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// What [`drop_dependency_by_owner_decision`] did.
pub(crate) struct DroppedDependency {
    /// What was done, for the item's description and the next progression run.
    pub made: String,
    /// Whether the prerequisite was queued behind the dependent.
    pub requeued: bool,
}

/// `prerequisite` when it is an open revision of the pull request `dependent`
/// works on. Dropping a dependency on such a row is a reordering of two
/// writers of one branch, not a loss of work: both still run, one at a time.
fn open_revision_of_same_pr(conn: &Connection, dependent: &str, prerequisite: &str) -> Result<Option<Task>> {
    let Some(task) = query_task(conn, prerequisite)?
        .filter(|task| task.deleted_at.is_none() && task.kind == TaskKind::Revision && !task.status.is_terminal())
    else {
        return Ok(None);
    };
    Ok((chain_root(conn, prerequisite)? == chain_root(conn, dependent)?).then_some(task))
}

/// Remove `dependent`'s dependency on `prerequisite` because the owner decided
/// it, and make whatever that needs true instead of handing it back:
///
/// - A prerequisite that is a revision of the same pull request with runs
///   waiting to start is put behind the dependent. Its waiting runs are
///   withdrawn with a recorded cause and it waits on the dependent, so it is
///   started again when the dependent has published.
/// - A prerequisite a worker is on is left to finish. Work on one pull request
///   runs one at a time, so the dependent's run is held until that worker stops
///   and then starts. Nothing is asked in the meantime.
///
/// The dependent is then unblocked and given a run to dispatch.
pub(crate) fn drop_dependency_by_owner_decision(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent: &str,
    prerequisite: &str,
    now: &str,
    actor: &str,
) -> Result<DroppedDependency> {
    deps::delete_edge(conn, dependent, prerequisite, RELATION_BLOCKS)?;
    let after = step_ahead_of(pending, conn, dependent, prerequisite, now, actor)?;
    crate::dep_helpers::maybe_engine_unblock_dependent_as_actor(pending, conn, dependent, now, actor)?;
    stage_task_board_change(pending, conn, dependent)?;
    let mut made = format!("`{dependent}` no longer waits on `{prerequisite}`");
    let requeued = matches!(after, Some(SteppedAhead::Requeued(_)));
    match after {
        Some(SteppedAhead::Requeued(withdrawn)) => made.push_str(&format!(
            "; `{prerequisite}` now waits on `{dependent}` instead and its {withdrawn} not-yet-started run(s) \
             were taken out of the queue, so it starts again once `{dependent}` has published"
        )),
        Some(SteppedAhead::WorkerFinishing { execution, status }) => made.push_str(&format!(
            "; a worker is on `{prerequisite}` ({execution}, `{status}`) and is left to finish, and because work \
             on one pull request runs one at a time `{dependent}` starts when that worker stops, with nothing \
             further to decide"
        )),
        None => {}
    }
    Ok(DroppedDependency { made, requeued })
}

enum SteppedAhead {
    /// The prerequisite waits on the dependent; this many runs left the queue.
    Requeued(usize),
    WorkerFinishing {
        execution: String,
        status: String,
    },
}

fn step_ahead_of(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent: &str,
    prerequisite: &str,
    now: &str,
    actor: &str,
) -> Result<Option<SteppedAhead>> {
    let Some(task) = open_revision_of_same_pr(conn, dependent, prerequisite)? else {
        return Ok(None);
    };
    // Only two revisions compete for the branch. A pull request's own item has
    // no run to order against its revision, and a revision cannot wait on the
    // pull request it is there to change.
    if query_task(conn, dependent)?.is_none_or(|task| task.kind != TaskKind::Revision) {
        return Ok(None);
    }
    if let Some((execution, status)) = worker_on(conn, prerequisite)? {
        return Ok(Some(SteppedAhead::WorkerFinishing { execution, status }));
    }
    let mut stmt = conn.prepare(
        "SELECT id FROM work_executions
         WHERE work_item_id = ?1 AND status IN ('queued', 'ready', 'waiting_dependency')",
    )?;
    let waiting = stmt
        .query_map([prerequisite], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    // With nothing queued there is no run to reorder, and a reversed edge that
    // would close a cycle is not added: one-at-a-time dispatch still keeps the
    // two off the branch together.
    if waiting.is_empty() || deps::would_create_cycle(conn, prerequisite, dependent)? {
        return Ok(None);
    }
    deps::insert_edge(conn, prerequisite, dependent, RELATION_BLOCKS, now)?;
    if task.status.can_still_change_pr() {
        crate::chain_helpers::abandon_pending_executions(
            pending,
            conn,
            prerequisite,
            now,
            abandon_cause::OWNER_ANSWER_DROPPED_DEPENDENCY.by(actor),
        )?;
        // The dependency block mints a fresh run when the dependent settles.
        crate::dep_helpers::maybe_engine_block_dependent_as_actor(pending, conn, prerequisite, now, actor)?;
    } else {
        // A restarted `in_review` revision keeps its status while it waits, so
        // its run is parked rather than withdrawn; the waiting-writer sweep
        // promotes it once the dependent settles.
        for execution in &waiting {
            if let Some(demoted) = update_execution_status(conn, execution, ExecutionStatus::WaitingDependency)? {
                stage_execution_status_changed(pending, &demoted);
            }
        }
    }
    stage_task_board_change(pending, conn, prerequisite)?;
    Ok(Some(SteppedAhead::Requeued(waiting.len())))
}

/// Resolve `action` against the board. `item` is the item the question is
/// about. The inner `Err` says, in words for whoever reads the refusal, why the
/// change cannot be made.
fn plan(conn: &Connection, item: &Task, action: &OwnerAction) -> Result<std::result::Result<Plan, String>> {
    let open_task = |id: &str| -> Result<Option<Task>> { Ok(query_task(conn, id)?.filter(|t| t.deleted_at.is_none())) };
    Ok(match action {
        OwnerAction::ArchiveRevision { revision } => {
            let id = resolve_target(conn, revision)?;
            if id == item.id {
                return Ok(Err(format!(
                    "{revision} is the item itself; offer the option `Archive this item` instead"
                )));
            }
            let Some(task) = query_task(conn, &id)? else {
                return Ok(Err(format!("{revision} is not a known item")));
            };
            if task.kind != TaskKind::Revision || chain_root(conn, &task.id)? != chain_root(conn, &item.id)? {
                return Ok(Err(format!("{revision} is not a revision of this item's pull request")));
            }
            if task.deleted_at.is_some() || task.status.is_terminal() {
                return Ok(Ok(Plan::AlreadyDone(format!("{revision} is already closed"))));
            }
            if let Some((execution, status)) = worker_on(conn, &task.id)? {
                return Ok(Err(format!(
                    "a worker is on {revision} ({execution}, `{status}`); it has to finish or be stopped before \
                     the revision can be closed"
                )));
            }
            Ok(Plan::ArchiveRevision(task))
        }
        OwnerAction::Start { item: target } => {
            let id = resolve_target(conn, target)?;
            let Some(task) = open_task(&id)? else {
                return Ok(Err(format!("{target} is not an open item")));
            };
            if task.status.is_terminal() {
                return Ok(Err(format!("{target} is already `{}`", task.status)));
            }
            let starting: Option<String> = conn
                .query_row(
                    "SELECT status FROM work_executions
                     WHERE work_item_id = ?1 AND kind <> 'progression'
                       AND status IN ('queued','ready','claimed','running','waiting_human')
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    [&task.id],
                    |row| row.get(0),
                )
                .optional()?;
            match starting {
                Some(status) => Ok(Plan::AlreadyDone(format!("{target} already has a `{status}` run"))),
                None => Ok(Plan::Start(task)),
            }
        }
        OwnerAction::Undepend {
            dependent,
            prerequisite,
        } => {
            let dependent_id = resolve_target(conn, dependent)?;
            let prerequisite_id = resolve_target(conn, prerequisite)?;
            if open_task(&dependent_id)?.is_none() {
                return Ok(Err(format!("{dependent} is not an open item")));
            }
            if deps::query_edge(conn, &dependent_id, &prerequisite_id, RELATION_BLOCKS)?.is_none() {
                return Ok(Ok(Plan::AlreadyDone(format!(
                    "{dependent} does not depend on {prerequisite}"
                ))));
            }
            Ok(Plan::Undepend {
                dependent: dependent_id,
                prerequisite: prerequisite_id,
            })
        }
        OwnerAction::SetPriority { item: target, priority } => {
            let id = resolve_target(conn, target)?;
            let Some(task) = open_task(&id)? else {
                return Ok(Err(format!("{target} is not an open item")));
            };
            let requested = match normalize_priority(Some(priority)) {
                Ok(requested) if !priority.trim().is_empty() => requested,
                _ => return Ok(Err(format!("`{priority}` is not a priority"))),
            };
            if task.status.is_terminal() {
                return Ok(Err(format!("{target} is already `{}`", task.status)));
            }
            if task.priority == requested {
                return Ok(Ok(Plan::AlreadyDone(format!(
                    "{target} already has priority `{requested}`"
                ))));
            }
            Ok(Plan::SetPriority {
                task,
                priority: requested,
            })
        }
        OwnerAction::StopWorker { item: target } => {
            let id = resolve_target(conn, target)?;
            let Some(task) = open_task(&id)? else {
                return Ok(Err(format!("{target} is not an open item")));
            };
            Ok(match live_worker_on(conn, &task.id)? {
                Some((execution_id, status)) => Plan::StopWorker {
                    task,
                    execution_id,
                    status,
                },
                None => Plan::AlreadyDone(format!("no worker is on {target}")),
            })
        }
        OwnerAction::Merge { item: target } => {
            let id = resolve_target(conn, target)?;
            let Some(task) = open_task(&id)? else {
                return Ok(Err(format!("{target} is not an open item")));
            };
            let Some(pr_url) = task.pr_url.clone().filter(|url| !url.trim().is_empty()) else {
                return Ok(Err(format!("{target} has no pull request to merge")));
            };
            if task.status == TaskStatus::Done {
                return Ok(Ok(Plan::AlreadyDone(format!("{target} is already done"))));
            }
            if task.status != TaskStatus::InReview {
                return Ok(Err(format!(
                    "{target} is `{}`, not in review, so its pull request is not up for a merge request",
                    task.status
                )));
            }
            if crate::merge_intent::query_active(conn, &task.id, &pr_url)?.is_some() {
                return Ok(Ok(Plan::AlreadyDone(format!(
                    "a merge request already stands for {target}'s pull request"
                ))));
            }
            Ok(Plan::Merge { task, pr_url })
        }
    })
}

/// Why the wording of `question` hands a board change to the owner, or `None`.
/// Checked: the question, each option label, and the parts of the explanation
/// that say what an answer does. `Context:` and `Details:` are free to describe
/// the board.
fn handoff_wording(question: &OperatorQuestion) -> Option<String> {
    let refusal = |place: &str, phrase: String| {
        format!("{place} asks the owner to make a board change themselves (\"{phrase}\"). {HOW_TO_ASK}")
    };
    if let Some(phrase) = boss_protocol::owner_handoff_wording(&question.text) {
        return Some(refusal("the question", phrase));
    }
    if let OperatorAnswerType::MultipleChoice { choices, .. } = &question.answer_type {
        for choice in choices {
            let phrase =
                boss_protocol::owner_voiced_label(choice).or_else(|| boss_protocol::owner_handoff_wording(choice));
            if let Some(phrase) = phrase {
                return Some(refusal(&format!("the option `{choice}`"), phrase));
            }
        }
    }
    boss_protocol::owner_handoff_wording(&boss_protocol::explanation_decision_text(
        &question.explanation,
        &question.answer_type,
    ))
    .map(|phrase| refusal("the explanation of what an answer does", phrase))
}

/// Whether the question offers an option the engine carries out without a
/// bound change: the item-local dispositions.
fn offers_item_disposition_answer_type(answer_type: &OperatorAnswerType) -> bool {
    matches!(
        answer_type,
        OperatorAnswerType::MultipleChoice { options, .. }
            if options
                .iter()
                .any(|opt| matches!(opt.disposition, ChoiceDisposition::Archive | ChoiceDisposition::Park))
    )
}

fn offers_item_disposition(question: &OperatorQuestion) -> bool {
    offers_item_disposition_answer_type(&question.answer_type)
}

/// Whether `answer_type` is a multiple-choice card with exactly one
/// `ChoiceDisposition::Resume` option and every other option being an
/// item-local terminal/park disposition (`Park` or `Archive`).
fn has_single_resume_with_terminal_alternatives(answer_type: &OperatorAnswerType) -> bool {
    let OperatorAnswerType::MultipleChoice { options, .. } = answer_type else {
        return false;
    };
    let mut resume_count = 0usize;
    let mut non_resume_count = 0usize;
    for opt in options {
        match opt.disposition {
            ChoiceDisposition::Resume => resume_count += 1,
            ChoiceDisposition::Archive | ChoiceDisposition::Park => non_resume_count += 1,
            ChoiceDisposition::RemoveDependency
            | ChoiceDisposition::Restart
            | ChoiceDisposition::ArchiveRevision
            | ChoiceDisposition::RetryCi
            | ChoiceDisposition::ForceMerge
            | ChoiceDisposition::RewriteOntoBase => return false,
        }
    }
    resume_count == 1 && non_resume_count >= 1
}

/// Whether choosing a `ChoiceDisposition::Resume` option on a progression
/// question should directly resume and re-dispatch the item (setting
/// `autostart = true` and minting a continuation execution) rather than merely
/// restoring the pre-question stuck snapshot.
///
/// Applies only when:
/// - the owner chose `ChoiceDisposition::Resume`,
/// - the card has the unambiguous "resume now vs. park/archive" shape (exactly
///   one `Resume` option and at least one `Park`/`Archive` alternative, so
///   multi-`Resume` cards with "keep waiting" alternatives stay on the
///   restore-to-progression path),
/// - the card binds no `--on-answer` board actions, and
/// - either the card has no `run_done` proposal or it is a Criterion 1
///   (`HumanOnlyAction`) / Criterion 2 (`VerbsExhausted`) action card (never a
///   Criterion 3 policy judgment card).
pub(crate) fn resume_disposition_starts_item(
    conn: &Connection,
    proposal_id: &str,
    question: &boss_protocol::OperatorQuestionView,
    disposition: Option<ChoiceDisposition>,
) -> Result<bool> {
    if disposition != Some(ChoiceDisposition::Resume) {
        return Ok(false);
    }
    if !has_single_resume_with_terminal_alternatives(&question.answer_type) {
        return Ok(false);
    }
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM worker_proposals
             WHERE id = ?1 AND kind = 'run_done'",
            [proposal_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(payload) = payload else {
        return Ok(true);
    };
    let Ok(actions) = boss_protocol::run_done_answer_actions(&payload) else {
        return Ok(false);
    };
    if !actions.is_empty() {
        return Ok(false);
    }
    Ok(matches!(
        boss_protocol::run_done_question_criterion(&payload),
        Some(ProgressionQuestionCriterion::HumanOnlyAction | ProgressionQuestionCriterion::VerbsExhausted)
    ))
}

/// Whether any answer to `question` is one the engine carries out: a bound
/// change, an item-local disposition, or a built-in prerequisite question.
fn offers_executable_answer(question: &OperatorQuestion, actions: &[AnswerAction]) -> bool {
    !actions.is_empty()
        || offers_item_disposition(question)
        || matches!(
            question.answer_type,
            OperatorAnswerType::CreatePrerequisiteTask { .. } | OperatorAnswerType::LinkPrerequisiteTask { .. }
        )
}

/// What [`apply_bound_in_tx`] did, for the answer transaction.
#[derive(Default)]
pub(crate) struct BoundApplication {
    pub touched: Vec<String>,
    /// Executions the change cancelled while a worker was on them. Their pane
    /// and workspace lease are released by the caller once the answer commits.
    pub stopped_executions: Vec<String>,
    pub retired_attempts: Vec<CiRemediation>,
}

/// Why the question a `run_done` declaration carries may not be asked as it
/// stands, in words for the run that asked; `None` when it may. Runs before
/// anything is stamped, so a refusal leaves the run free to ask properly.
pub(crate) fn refuse_question_shape(
    conn: &Connection,
    execution: &WorkExecution,
    payload: &RunDoneProposalPayload,
    payload_json: &str,
) -> Result<Option<String>> {
    let actions = match boss_protocol::run_done_answer_actions(payload_json) {
        Ok(actions) => actions,
        Err(message) => return Ok(Some(message)),
    };
    let Some(question) = &payload.question else {
        return Ok(None);
    };
    if execution.kind != ExecutionKind::Progression {
        // Only a progression run has a neighbourhood to bound a change by.
        return Ok((!actions.is_empty()).then(|| {
            "only a progression run can bind a board change to an answer; ask the decision and let the next run \
             of this task act on it"
                .to_owned()
        }));
    }
    if let Some(reason) = handoff_wording(question) {
        return Ok(Some(reason));
    }
    let Some(item) = query_task(conn, &execution.work_item_id)? else {
        return Ok(None);
    };
    for bound in &actions {
        let spelling = bound.action.spelling();
        for target in bound.action.targets() {
            let id = resolve_target(conn, target)?;
            if check_progression_scope_on(conn, &execution.id, &id).is_err() {
                return Ok(Some(format!(
                    "`{spelling}` is bound to `{}`, but {target} is outside the neighbourhood this run was spawned \
                     for (the item, its revisions, and its direct prerequisites and dependents)",
                    bound.answer
                )));
            }
        }
        match plan(conn, &item, &bound.action)? {
            Ok(Plan::AlreadyDone(why)) => {
                return Ok(Some(format!(
                    "`{spelling}` is bound to `{}`, but it would change nothing: {why}. Bind a change that is \
                     still needed",
                    bound.answer
                )));
            }
            Ok(_) => {}
            Err(why) => {
                return Ok(Some(format!(
                    "`{spelling}` is bound to `{}`, but it cannot be made: {why}",
                    bound.answer
                )));
            }
        }
    }
    let asks_for_an_action = matches!(
        boss_protocol::run_done_question_criterion(payload_json),
        Some(ProgressionQuestionCriterion::HumanOnlyAction | ProgressionQuestionCriterion::VerbsExhausted)
    );
    if asks_for_an_action && !offers_executable_answer(question, &actions) {
        return Ok(Some(format!(
            "this question cites criterion 1 or 2, so it asks for an action, but none of its answers is carried \
             out by the engine: whatever the owner picks, nothing on the board changes and the next run is \
             refused the same way. {HOW_TO_ASK} If nothing the engine can do would move the item, do not ask: \
             end the run, and the engine asks the owner whether to park, archive or keep trying once the \
             attempts run out"
        )));
    }
    Ok(None)
}

fn refused(action: &OwnerAction, why: &str) -> anyhow::Error {
    OperatorQuestionError::ValidationFailed {
        message: format!(
            "the engine could not make the change this answer carries (`{}`): {why}. Nothing was changed and \
             the question is still open",
            action.spelling()
        ),
    }
    .into()
}

/// A refusal from an engine path the change routes through becomes the reason
/// the answer is refused; a database fault stays an engine error.
fn or_refusal<T>(action: &OwnerAction, result: Result<T>) -> Result<T> {
    result.map_err(|error| {
        if error.chain().any(|cause| cause.is::<rusqlite::Error>()) {
            error
        } else {
            refused(action, &format!("{error:#}"))
        }
    })
}

fn name_of(task: &Task) -> String {
    format!("`{}` ({})", task.id, task.name)
}

/// Per-item inputs for [`apply_bound_in_tx`].
pub(crate) struct BoundAnswerInput<'a> {
    pub task: &'a Task,
    pub question: &'a OperatorQuestionRecord,
    pub proposal_id: &'a str,
    pub answer: &'a OperatorAnswer,
    pub actor: &'a str,
}

/// Make the change bound to `answer`, if the question binds one to it, as
/// the owner. Returns the other items the change touched and the executions it
/// stopped, for the board and the worker teardown; empty when the answer
/// carries no change. An `Err` carrying an [`OperatorQuestionError`] means the change
/// could not be made; the caller's transaction is then dropped, so the answer
/// is not recorded either.
///
/// Apply any board change bound to `input.answer` on `input.proposal_id` inside
/// the answer transaction, so a change that starts the item itself sees it
/// restored. The caller's board publication reconciles the product and wakes
/// the scheduler, which is what dispatches work the change released or started.
/// A bound change is refused unless `input.actor` is the owner.
pub(crate) fn apply_bound_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    input: BoundAnswerInput<'_>,
) -> Result<BoundApplication> {
    let BoundAnswerInput {
        task,
        question,
        proposal_id,
        answer,
        actor,
    } = input;
    let conn: &Connection = tx;
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM worker_proposals
             WHERE id = ?1 AND kind = 'run_done'",
            [proposal_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(payload) = payload else {
        return Ok(BoundApplication::default());
    };
    let actions: Vec<AnswerAction> = boss_protocol::run_done_answer_actions(&payload).map_err(|message| {
        anyhow::Error::from(OperatorQuestionError::ValidationFailed {
            message: format!("the change this answer carries cannot be read ({message}); nothing was changed"),
        })
    })?;
    let Some(bound) = actions.iter().find(|bound| bound.applies_to(answer)) else {
        return Ok(BoundApplication::default());
    };
    if actor != LAST_STATUS_ACTOR_HUMAN {
        return Err(OperatorQuestionError::ValidationFailed {
            message: "only the owner can make the board change this answer carries; nothing was changed and \
                 the question is still open"
                .into(),
        }
        .into());
    }
    let action = &bound.action;
    // The scope was checked when the question was asked; the stored snapshot
    // is checked again so a change can never reach outside it.
    for target in action.targets() {
        let id = resolve_target(conn, target)?;
        if check_progression_scope_on(conn, &question.question.execution_id, &id).is_err() {
            return Err(refused(
                action,
                &format!("{target} is outside what the run that asked may touch"),
            ));
        }
    }
    let now = now_string();
    let mut application = BoundApplication::default();
    let made = match plan(conn, task, action)?.map_err(|why| refused(action, &why))? {
        Plan::AlreadyDone(why) => format!("nothing was left to change: {why}"),
        Plan::ArchiveRevision(revision) => {
            let waiting: Vec<String> = {
                let mut stmt = conn.prepare(
                    "SELECT dependent_id FROM work_item_dependencies WHERE prerequisite_id = ?1 ORDER BY dependent_id",
                )?;
                collect_rows(stmt.query_map([&revision.id], |row| row.get(0))?)?
            };
            crate::chain_helpers::abandon_pending_executions(
                pending,
                conn,
                &revision.id,
                &now,
                abandon_cause::OWNER_ANSWER_ARCHIVED_REVISION.by(actor),
            )?;
            let reason = format!(
                "the owner's answer to a question about {} chose to close this revision (question {})",
                task.id, question.question.id
            );
            let archived = crate::chain_helpers::archive_revision_task_as_actor(
                conn,
                &revision.id,
                &now,
                ArchiveProvenance::new(ARCHIVE_MECHANISM_OWNER_ANSWER, &reason),
                actor,
            )?;
            anyhow::ensure!(archived == 1, "revision {} changed underneath the answer", revision.id);
            // Whatever was queued behind the revision is released.
            cascade_dependents_after_prereq_status_change(pending, conn, &revision.id, "archived", &now)?;
            let retired = retire_attempts_of_closed_revision_in_tx(
                conn, pending, &revision.id, "revision_archived_by_owner",
            )?;
            stage_task_board_change(pending, conn, &revision.id)?;
            let mut made = format!("closed revision {}", name_of(&revision));
            if !waiting.is_empty() {
                made.push_str(&format!("; {} no longer waits on it", waiting.join(", ")));
            }
            if !retired.is_empty() {
                made.push_str("; the CI attempt that created it was retired");
            }
            application.touched.push(revision.id);
            application.touched.extend(waiting);
            application.retired_attempts = retired;
            made
        }
        Plan::Start(target) => {
            or_refusal(
                action,
                crate::dispatch_helpers::request_execution_in_tx_as_actor(
                    pending,
                    conn,
                    RequestExecutionInput::builder()
                        .work_item_id(target.id.clone())
                        .explicit_start(true)
                        .build(),
                    |_| true,
                    actor,
                ),
            )?;
            stage_task_board_change(pending, conn, &target.id)?;
            let made = format!("started {}", name_of(&target));
            application.touched.push(target.id);
            made
        }
        Plan::Undepend {
            dependent,
            prerequisite,
        } => {
            let dropped = drop_dependency_by_owner_decision(pending, conn, &dependent, &prerequisite, &now, actor)?;
            if dropped.requeued {
                application.touched.push(prerequisite);
            }
            application.touched.push(dependent);
            dropped.made
        }
        Plan::SetPriority { task: target, priority } => {
            or_refusal(
                action,
                db.update_task_in_tx(
                    tx,
                    pending,
                    &target.id,
                    WorkItemPatch::builder().priority(priority.clone()).build(),
                    crate::task_status_audit::WriteAttribution {
                        actor,
                        provenance: Some("operator_answer_set_priority"),
                    },
                ),
            )?;
            stage_task_board_change(pending, conn, &target.id)?;
            let made = format!(
                "set the priority of {} from `{}` to `{priority}`",
                name_of(&target),
                target.priority
            );
            application.touched.push(target.id);
            made
        }
        Plan::StopWorker {
            task: target,
            execution_id,
            status,
        } => {
            let reason = format!(
                "the owner's answer to a question about {} chose to stop this worker (question {})",
                task.id, question.question.id
            );
            or_refusal(
                action,
                crate::executions_runs::cancel_execution_in_tx(
                    conn,
                    pending,
                    &execution_id,
                    crate::CancelExecutionOpts::builder().reason(reason).build(),
                ),
            )?;
            stage_task_board_change(pending, conn, &target.id)?;
            let made = format!(
                "stopped the worker on {} (execution {execution_id}, `{status}`); its pane and workspace are \
                 released",
                name_of(&target)
            );
            application.stopped_executions.push(execution_id);
            application.touched.push(target.id);
            made
        }
        Plan::Merge { task: target, pr_url } => {
            or_refusal(
                action,
                crate::merge_intent::record_merge_intent_in_tx(conn, &target.id, &pr_url, None),
            )?;
            stage_task_board_change(pending, conn, &target.id)?;
            let made = format!(
                "recorded the owner's request to merge {}'s pull request ({pr_url})",
                name_of(&target)
            );
            application.touched.push(target.id);
            made
        }
    };
    // The next progression run reads the item's description: tell it the
    // change is made, so it neither repeats it nor asks for it again.
    conn.execute(
        "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1 AND deleted_at IS NULL",
        params![
            task.id,
            format!(
                "\nThe engine made the change bound to this answer (`{}`): {made}. It is done; do not repeat it \
                 or ask for it again.\n",
                action.spelling()
            ),
            now
        ],
    )?;
    stage_task_board_change(pending, conn, &task.id)?;
    tracing::info!(
        work_item_id = %task.id,
        question_id = %question.question.id,
        change = %action.spelling(),
        actor,
        made = %made,
        "operator answer: made the board change bound to the chosen answer",
    );
    Ok(application)
}

#[cfg(test)]
mod tests {
    use boss_protocol::{
        ChoiceDisposition, FileCountBypassSpec, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion,
        engine_option_sets, owner_handoff_wording, owner_voiced_label,
    };

    use super::offers_item_disposition;
    use crate::progression_ladder::QUESTION_TEXT;

    /// Every question text the engine words itself.
    fn engine_worded_questions() -> Vec<String> {
        vec![
            QUESTION_TEXT.to_owned(),
            OperatorAnswerType::prerequisite_question_text("Fix the fixture race"),
            OperatorAnswerType::link_prerequisite_unresolved_question_text(),
            OperatorAnswerType::link_prerequisite_question_text("Land the wiring", Some("acme/widget#9")),
            OperatorAnswerType::file_count_split_question_text(
                "Storage and migration",
                &FileCountBypassSpec::new(41, 30),
            ),
        ]
    }

    /// The guard on the option sets the engine defines: none may be worded so
    /// that the owner, not the engine, makes the change. An option such as "I
    /// will delete the cancelled row now", or a question such as "Please
    /// delete that row on the board", fails here.
    #[test]
    fn no_engine_defined_option_or_question_hands_a_board_change_to_the_owner() {
        for (question, labels) in engine_option_sets() {
            assert!(!labels.is_empty(), "{question}");
            for label in labels {
                assert_eq!(owner_voiced_label(&label), None, "{question}: `{label}`");
                assert_eq!(owner_handoff_wording(&label), None, "{question}: `{label}`");
                assert_eq!(
                    OperatorAnswerType::validate_choices(&[label.clone(), "Other".into()]),
                    Ok(()),
                    "{question}: `{label}` must be a valid button label"
                );
            }
        }
        for text in engine_worded_questions() {
            assert_eq!(owner_handoff_wording(&text), None, "{text}");
        }
    }

    /// The guard has teeth: the shapes it exists to keep out are named.
    #[test]
    fn the_guard_names_an_option_that_leaves_the_change_to_the_owner() {
        assert!(owner_voiced_label("I will delete the cancelled row now").is_some());
        assert!(owner_handoff_wording("Please delete that row on the board so conflict work can start").is_some());
        assert!(owner_handoff_wording("You archive the cancelled build-fix.").is_some());
    }

    /// Item-disposition options (`archive` and `park`) count as engine-executed;
    /// plain `resume` options do not.
    #[test]
    fn archive_and_park_dispositions_are_carried_out_by_the_engine() {
        let question_with = |disposition: ChoiceDisposition| OperatorQuestion {
            text: "What next?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::new("Act on this item", disposition),
                OperatorChoiceOption::resume("Keep trying"),
            ]),
            explanation: "Context:\nc".into(),
        };
        assert!(offers_item_disposition(&question_with(ChoiceDisposition::Archive)));
        assert!(offers_item_disposition(&question_with(ChoiceDisposition::Park)));
        assert!(!offers_item_disposition(&question_with(ChoiceDisposition::Resume)));
    }
}
