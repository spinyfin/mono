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
use serde::{Deserialize, Serialize};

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
            let retired =
                retire_attempts_of_closed_revision_in_tx(conn, pending, &revision.id, "revision_archived_by_owner")?;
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

/// Prefix of the `metadata` key holding the serialized [`ProgressionQuestionPremises`]
/// of an `operator_questions` row (`operator_question.premises.<question_id>`).
pub(crate) const QUESTION_PREMISES_METADATA_PREFIX: &str = "operator_question.premises.";

pub(crate) fn question_premises_metadata_key(question_id: &str) -> String {
    format!("{QUESTION_PREMISES_METADATA_PREFIX}{question_id}")
}

pub(crate) fn store_question_premises(
    conn: &Connection,
    question_id: &str,
    premises: &ProgressionQuestionPremises,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
        params![
            question_premises_metadata_key(question_id),
            serde_json::to_string(premises)?
        ],
    )?;
    Ok(())
}

/// Expected state of a neighbour row referenced by a progression question.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RowPremise {
    pub id: String,
    pub status: String,
    pub deleted: bool,
}

/// Expected `blocks` edge relevant to a progression question.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct EdgePremise {
    pub dependent_id: String,
    pub prerequisite_id: String,
}

/// Expected pull-request facts on the chain root when the question depends on them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PrPremise {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_ci_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_mergeable_state: Option<String>,
}

/// Checkable facts recorded on a progression question at the moment it is
/// raised. Re-evaluated whenever rows, blocking edges, or pull-request state
/// change; when any fact no longer holds, the card is withdrawn and the item's
/// pre-question state is restored without waiting for the owner.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ProgressionQuestionPremises {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_rows: Vec<RowPremise>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocking_edges: Vec<EdgePremise>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<(String, PrPremise)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_state: Option<crate::progression_ladder::PriorState>,
}

fn is_ci_classification(kind: &str) -> bool {
    kind.starts_with("S6_ci_failure")
        || kind.starts_with("S10_retired_attempt")
        || kind.starts_with("S13_revision_chain")
        || kind.starts_with("S17_merge_queue")
}

fn is_conflict_classification(kind: &str) -> bool {
    kind.starts_with("S5_merge_conflict") || kind.contains("conflict_deferred")
}

fn contains_bounded_token(haystack: &str, needle: &str, allow_colon_after: bool) -> bool {
    if needle.is_empty() {
        return false;
    }
    let is_id_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    for (idx, _) in haystack.match_indices(needle) {
        let before = haystack[..idx].chars().next_back();
        let after = haystack[idx + needle.len()..].chars().next();
        if before.is_some_and(is_id_char) {
            continue;
        }
        if after.is_some_and(is_id_char) {
            continue;
        }
        if !allow_colon_after && after == Some(':') {
            continue;
        }
        return true;
    }
    false
}

fn text_mentions_task(haystack: &str, task_id: &str, short_id: Option<i64>, product_slug: &str) -> bool {
    if contains_bounded_token(haystack, task_id, true) {
        return true;
    }
    let Some(n) = short_id else {
        return false;
    };
    // `P<n>` names a project, never a task, so only the task forms match.
    if contains_bounded_token(haystack, &format!("T{n}"), false) {
        return true;
    }
    !product_slug.is_empty() && contains_bounded_token(haystack, &format!("{product_slug}/{n}"), false)
}

fn extract_canonical_task_tokens(haystack: &str) -> Vec<String> {
    let mut out = Vec::new();
    let is_id_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    for (idx, _) in haystack.match_indices("task_") {
        if haystack[..idx].chars().next_back().is_some_and(is_id_char) {
            continue;
        }
        let token: String = haystack[idx..].chars().take_while(|c| is_id_char(*c)).collect();
        if token.len() > "task_".len() {
            out.push(token);
        }
    }
    out
}

fn question_search_text(question: &OperatorQuestion) -> String {
    let mut buf = format!("{}\n{}", question.text, question.explanation);
    match &question.answer_type {
        OperatorAnswerType::PerItemChoice { items, choices, .. } => {
            for item in items {
                buf.push('\n');
                buf.push_str(&item.label);
            }
            for choice in choices {
                buf.push('\n');
                buf.push_str(choice);
            }
        }
        OperatorAnswerType::MultipleChoice { choices, options, .. } => {
            for choice in choices {
                buf.push('\n');
                buf.push_str(choice);
            }
            for opt in options {
                if let Some(addendum) = &opt.addendum {
                    buf.push('\n');
                    buf.push_str(addendum);
                }
            }
        }
        OperatorAnswerType::CreatePrerequisiteTask { name, brief, .. } => {
            buf.push('\n');
            buf.push_str(name);
            buf.push('\n');
            buf.push_str(brief);
        }
        OperatorAnswerType::LinkPrerequisiteTask { name, .. } => {
            buf.push('\n');
            buf.push_str(name);
        }
        OperatorAnswerType::YesNo => {}
    }
    buf
}

fn query_relevant_blocking_edges(
    conn: &Connection,
    work_item_id: &str,
    referenced_rows: &[RowPremise],
) -> rusqlite::Result<Vec<EdgePremise>> {
    let mut edges = std::collections::BTreeSet::new();
    let mut stmt = conn.prepare(
        "SELECT dependent_id, prerequisite_id FROM work_item_dependencies
         WHERE dependent_id = ?1 AND relation = ?2",
    )?;
    for row in stmt.query_map(params![work_item_id, RELATION_BLOCKS], |row| {
        Ok(EdgePremise {
            dependent_id: row.get(0)?,
            prerequisite_id: row.get(1)?,
        })
    })? {
        edges.insert(row?);
    }
    if !referenced_rows.is_empty() {
        let mut by_ref = conn.prepare(
            "SELECT dependent_id, prerequisite_id FROM work_item_dependencies
             WHERE (dependent_id = ?1 OR prerequisite_id = ?1) AND relation = ?2",
        )?;
        for row_premise in referenced_rows {
            for edge in by_ref.query_map(params![&row_premise.id, RELATION_BLOCKS], |row| {
                Ok(EdgePremise {
                    dependent_id: row.get(0)?,
                    prerequisite_id: row.get(1)?,
                })
            })? {
                edges.insert(edge?);
            }
        }
    }
    Ok(edges.into_iter().collect())
}

fn referenced_rows_have_prefix(conn: &Connection, rows: &[RowPremise], prefix: &str) -> Result<bool> {
    for row in rows {
        let via: Option<String> = conn
            .query_row("SELECT created_via FROM tasks WHERE id = ?1", [&row.id], |r| r.get(0))
            .optional()?;
        if via.as_deref().is_some_and(|v| v.starts_with(prefix)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn capture_pr_premise(
    conn: &Connection,
    task: &Task,
    execution_id: Option<&str>,
    stuck_classification: &str,
    referenced_rows: &[RowPremise],
) -> Result<Option<(String, PrPremise)>> {
    let root = get_chain_root_task(conn, &task.id)?.unwrap_or_else(|| task.clone());
    if root.pr_url.is_none() {
        return Ok(None);
    }
    let episode_stuck_kind: Option<String> = match execution_id {
        Some(exec_id) => conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'progression.stuck_kind.' || ?1",
                [exec_id],
                |row| row.get(0),
            )
            .optional()?,
        None => None,
    };
    let (raw_head_sha, raw_ci_state, raw_mergeable_state): (Option<String>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT pr_head_sha, ci_required_state, pr_mergeable_state FROM tasks WHERE id = ?1",
            [&root.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .unwrap_or((None, None, None));
    let ci_relevant = is_ci_classification(stuck_classification)
        || episode_stuck_kind.as_deref().is_some_and(is_ci_classification)
        || matches!(
            task.blocked_reason.as_deref(),
            Some("ci_failure" | "ci_failure_exhausted" | "ci_flaky_retriggered")
        )
        || referenced_rows_have_prefix(conn, referenced_rows, CREATED_VIA_CI_FIX_PREFIX)?;
    let conflict_relevant = is_conflict_classification(stuck_classification)
        || episode_stuck_kind.as_deref().is_some_and(is_conflict_classification)
        || task.blocked_reason.as_deref() == Some("merge_conflict")
        || referenced_rows_have_prefix(conn, referenced_rows, CREATED_VIA_MERGE_CONFLICT_PREFIX)?;
    // The head only matters to a question about PR state; a product decision
    // survives a push or rebase, so it records no head.
    let head_sha = if ci_relevant || conflict_relevant {
        raw_head_sha.filter(|s| !s.is_empty())
    } else {
        None
    };
    let expected_ci_state = if ci_relevant {
        raw_ci_state.filter(|s| !s.is_empty())
    } else {
        None
    };
    let expected_mergeable_state = if conflict_relevant {
        raw_mergeable_state.filter(|s| !s.is_empty() && s != "unknown")
    } else {
        None
    };
    Ok(Some((
        root.id,
        PrPremise {
            head_sha,
            expected_ci_state,
            expected_mergeable_state,
        },
    )))
}

/// Capture the checkable premises of a question raised by a progression run.
pub(crate) fn capture_for_progression_run(
    conn: &Connection,
    execution: &WorkExecution,
    task: &Task,
    question: &OperatorQuestion,
    stuck_classification: &str,
    payload_json: Option<&str>,
) -> Result<ProgressionQuestionPremises> {
    let mut target_ids = std::collections::BTreeSet::new();
    if let Some(raw) = payload_json
        && let Ok(actions) = boss_protocol::run_done_answer_actions(raw)
    {
        for bound in &actions {
            let is_merge = matches!(bound.action, boss_protocol::OwnerAction::Merge { .. });
            for target in bound.action.targets() {
                if let Ok(resolved) = resolve_target(conn, target)
                    && resolved != task.id
                {
                    // Dependency-gated `merge` actions on a blocking prerequisite are
                    // reconciled by `prerequisite_decisions` when that prerequisite
                    // completes or is archived (including criterion-3 policy holds).
                    let owned_by_prerequisite_decisions = is_merge
                        && conn
                            .query_row(
                                "SELECT 1 FROM work_item_dependencies WHERE dependent_id = ?1 AND prerequisite_id = ?2 LIMIT 1",
                                params![task.id, resolved],
                                |_| Ok(()),
                            )
                            .optional()?
                            .is_some();
                    if !owned_by_prerequisite_decisions {
                        target_ids.insert(resolved);
                    }
                }
            }
        }
    }
    if let OperatorAnswerType::LinkPrerequisiteTask {
        work_item_id,
        existing_id,
        ..
    } = &question.answer_type
    {
        if !work_item_id.trim().is_empty() {
            if let Ok(resolved) = resolve_target(conn, work_item_id)
                && resolved != task.id
            {
                target_ids.insert(resolved);
            }
        } else if let Some(existing) = existing_id.as_deref().filter(|s| !s.trim().is_empty())
            && let Ok(resolved) = resolve_target(conn, existing)
            && resolved != task.id
        {
            target_ids.insert(resolved);
        }
    }

    let haystack = question_search_text(question);
    let mut candidate_ids = std::collections::BTreeSet::new();
    let raw_scope: Option<String> = conn
        .query_row(
            "SELECT progression_neighbourhood FROM work_executions WHERE id = ?1",
            [&execution.id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if let Some(raw_scope) = raw_scope
        && let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw_scope)
    {
        candidate_ids.extend(ids);
    }
    let root_id = chain_root(conn, &task.id)?;
    candidate_ids.extend(collect_chain_revision_ids_including_deleted(conn, &root_id)?);
    {
        let mut stmt = conn.prepare(
            "SELECT prerequisite_id FROM work_item_dependencies WHERE dependent_id = ?1
             UNION SELECT dependent_id FROM work_item_dependencies WHERE prerequisite_id = ?1",
        )?;
        for row in stmt.query_map([&task.id], |r| r.get::<_, String>(0))? {
            candidate_ids.insert(row?);
        }
    }
    for token in extract_canonical_task_tokens(&haystack) {
        let same_product: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND product_id = ?2)",
                params![&token, &task.product_id],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if same_product {
            candidate_ids.insert(token);
        }
    }
    let product_slug: String = conn
        .query_row("SELECT slug FROM products WHERE id = ?1", [&task.product_id], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or_default();
    for cand_id in candidate_ids {
        if cand_id == task.id || target_ids.contains(&cand_id) {
            continue;
        }
        let short_id: Option<i64> = conn
            .query_row("SELECT short_id FROM tasks WHERE id = ?1", [&cand_id], |r| r.get(0))
            .optional()?
            .flatten();
        if text_mentions_task(&haystack, &cand_id, short_id, &product_slug) {
            target_ids.insert(cand_id);
        }
    }

    let mut referenced_rows = Vec::with_capacity(target_ids.len());
    for id in target_ids {
        if let Some((status, deleted)) = conn
            .query_row(
                "SELECT status, deleted_at IS NOT NULL FROM tasks WHERE id = ?1",
                [&id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?
        {
            referenced_rows.push(RowPremise { id, status, deleted });
        }
    }
    let blocking_edges = query_relevant_blocking_edges(conn, &task.id, &referenced_rows)?;
    let pr = capture_pr_premise(conn, task, Some(&execution.id), stuck_classification, &referenced_rows)?;
    let prior_state = Some(crate::progression_ladder::capture_prior(conn, &task.id)?);
    Ok(ProgressionQuestionPremises {
        referenced_rows,
        blocking_edges,
        pr,
        prior_state,
    })
}

/// Capture the checkable premises of an escalation-ladder question.
pub(crate) fn capture_for_ladder_question(
    conn: &Connection,
    task: &Task,
    prior: &crate::progression_ladder::PriorState,
    stuck_classification: &str,
) -> Result<ProgressionQuestionPremises> {
    let blocking_edges = query_relevant_blocking_edges(conn, &task.id, &[])?;
    let pr = capture_pr_premise(conn, task, None, stuck_classification, &[])?;
    Ok(ProgressionQuestionPremises {
        referenced_rows: Vec::new(),
        blocking_edges,
        pr,
        prior_state: Some(prior.clone()),
    })
}

fn broken_premise_reason(
    conn: &Connection,
    work_item_id: &str,
    premises: &ProgressionQuestionPremises,
) -> rusqlite::Result<Option<String>> {
    for expected in &premises.referenced_rows {
        let current: Option<(String, bool)> = conn
            .query_row(
                "SELECT status, deleted_at IS NOT NULL FROM tasks WHERE id = ?1",
                [&expected.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((status, deleted)) = current else {
            return Ok(Some(format!(
                "withdrawn: the row it asked about ({}) was deleted",
                expected.id
            )));
        };
        if !expected.deleted && deleted {
            if status == "archived" && expected.status != "archived" {
                return Ok(Some(format!(
                    "withdrawn: the row it asked about ({}) was archived",
                    expected.id
                )));
            }
            return Ok(Some(format!(
                "withdrawn: the row it asked about ({}) was deleted",
                expected.id
            )));
        }
        if status != expected.status {
            if status == "archived" {
                return Ok(Some(format!(
                    "withdrawn: the row it asked about ({}) was archived",
                    expected.id
                )));
            }
            return Ok(Some(format!(
                "withdrawn: referenced row {} changed status ({} -> {})",
                expected.id, expected.status, status
            )));
        }
    }

    let current_edges = query_relevant_blocking_edges(conn, work_item_id, &premises.referenced_rows)?;
    for expected in &premises.blocking_edges {
        if !current_edges.contains(expected) {
            return Ok(Some(format!(
                "withdrawn: blocking edge {} -> {} was removed",
                expected.dependent_id, expected.prerequisite_id
            )));
        }
    }
    for actual in &current_edges {
        // Only a change to the stuck item's own prerequisites breaks the
        // premise; a new dependent queued behind a referenced row does not.
        if actual.dependent_id == work_item_id && !premises.blocking_edges.contains(actual) {
            return Ok(Some(format!(
                "withdrawn: blocking edge {} -> {} was added",
                actual.dependent_id, actual.prerequisite_id
            )));
        }
    }

    if let Some((root_id, pr_premise)) = &premises.pr {
        struct RootPrSnapshot {
            status: String,
            deleted: bool,
            head_sha: Option<String>,
            ci_state: Option<String>,
            mergeable_state: Option<String>,
        }
        let current_root: Option<RootPrSnapshot> = conn
            .query_row(
                "SELECT status, deleted_at IS NOT NULL, pr_head_sha, ci_required_state, pr_mergeable_state
                 FROM tasks WHERE id = ?1",
                [root_id],
                |row| {
                    Ok(RootPrSnapshot {
                        status: row.get(0)?,
                        deleted: row.get(1)?,
                        head_sha: row.get(2)?,
                        ci_state: row.get(3)?,
                        mergeable_state: row.get(4)?,
                    })
                },
            )
            .optional()?;
        let Some(RootPrSnapshot {
            status: root_status,
            deleted: root_deleted,
            head_sha: cur_sha,
            ci_state: cur_ci,
            mergeable_state: cur_mergeable,
        }) = current_root
        else {
            return Ok(Some(format!("withdrawn: pull request item {root_id} was deleted")));
        };
        if root_id != work_item_id && (root_deleted || matches!(root_status.as_str(), "done" | "archived")) {
            let state = if root_deleted && root_status != "archived" {
                "deleted"
            } else {
                root_status.as_str()
            };
            return Ok(Some(format!("withdrawn: pull request item {root_id} is now {state}")));
        }
        if let Some(expected_sha) = &pr_premise.head_sha
            && let Some(actual_sha) = cur_sha.as_deref().filter(|s| !s.is_empty())
            && actual_sha != expected_sha
        {
            return Ok(Some(format!(
                "withdrawn: pull request head moved ({expected_sha} -> {actual_sha})"
            )));
        }
        if let Some(expected_ci) = &pr_premise.expected_ci_state
            && let Some(actual_ci) = cur_ci.as_deref().filter(|s| !s.is_empty())
            && actual_ci != expected_ci
        {
            return Ok(Some(format!(
                "withdrawn: pull request checks changed ({expected_ci} -> {actual_ci})"
            )));
        }
        if let Some(expected_mergeable) = &pr_premise.expected_mergeable_state
            && let Some(actual_mergeable) = cur_mergeable.as_deref().filter(|s| !s.is_empty() && *s != "unknown")
            && actual_mergeable != expected_mergeable
        {
            return Ok(Some(format!(
                "withdrawn: pull request mergeability changed ({expected_mergeable} -> {actual_mergeable})"
            )));
        }
    }

    Ok(None)
}

fn restore_item_after_premise_withdrawn(
    conn: &Connection,
    pending: &mut PendingEvents,
    item_id: &str,
    prior: Option<&crate::progression_ladder::PriorState>,
) -> Result<()> {
    let still_parked_on_question: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND deleted_at IS NULL
                       AND status = 'blocked' AND blocked_reason = 'awaiting_operator_answer')",
        [item_id],
        |r| r.get(0),
    )?;
    if !still_parked_on_question {
        return Ok(());
    }
    let now = now_string();
    if crate::dispatch_admission::primary_pr_awaits_review(conn, item_id)? {
        let autostart = prior.is_some_and(|p| p.autostart);
        let actor = prior
            .map(|p| p.last_status_actor.as_str())
            .unwrap_or(boss_protocol::LAST_STATUS_ACTOR_ENGINE);
        crate::task_status_audit::execute(
            conn,
            "progression_question_premise_withdrawn",
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            "UPDATE tasks
             SET status = 'in_review', blocked_reason = NULL, blocked_detail = NULL,
                 blocked_attempt_id = NULL, autostart = ?2, last_status_actor = ?3, updated_at = ?4
             WHERE id = ?1 AND deleted_at IS NULL
               AND status = 'blocked' AND blocked_reason = 'awaiting_operator_answer'",
            params![item_id, autostart, actor, now],
        )?;
        return Ok(());
    }
    if prior.is_some() {
        crate::progression_ladder::restore_prior(
            conn,
            item_id,
            prior,
            true,
            crate::task_status_audit::WriteAttribution {
                actor: boss_protocol::LAST_STATUS_ACTOR_ENGINE,
                provenance: None,
            },
        )?;
        if prior.is_some_and(|p| p.status == "blocked" && p.blocked_reason.as_deref() == Some("dependency"))
            && deps::gating_prereqs_for(conn, item_id)?.is_empty()
        {
            maybe_engine_unblock_dependent(pending, conn, item_id, &now)?;
        }
    } else {
        crate::task_status_audit::execute(
            conn,
            "progression_question_premise_withdrawn",
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            "UPDATE tasks
             SET status = 'todo', blocked_reason = NULL, blocked_detail = NULL,
                 blocked_attempt_id = NULL, updated_at = ?2
             WHERE id = ?1 AND deleted_at IS NULL
               AND status = 'blocked' AND blocked_reason = 'awaiting_operator_answer'",
            params![item_id, now],
        )?;
    }
    Ok(())
}

fn sqlite_missing_premises_schema(err: &rusqlite::Error) -> bool {
    let msg = err.to_string();
    msg.contains("no such table: operator_questions")
        || msg.contains("no such table: metadata")
        || msg.contains("no such index: operator_questions_one_open_per_item_kind")
}

thread_local! {
    /// Set when this thread staged a withdrawal in `temp.pending_question_withdrawals`.
    /// The connection is a mutex guard held by one thread for the whole write, so
    /// the thread that stages is the thread that releases the connection.
    static WITHDRAWALS_STAGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Publish withdrawals staged by a status write that had no event queue of its
/// own. Called when the connection guard is released, after any transaction
/// opened on it has committed or rolled back.
pub(crate) fn publish_staged_question_withdrawals(conn: &Connection, bus: &boss_event_bus::EventBus) {
    if WITHDRAWALS_STAGED.with(|flag| flag.replace(false)) {
        drain_withdrawn_question_events_on_conn(conn, bus);
    }
}

fn drain_temp_withdrawals(conn: &Connection) -> Vec<(String, String)> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type = 'table' AND name = 'pending_question_withdrawals')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return Vec::new();
    }
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT product_id, task_id FROM temp.pending_question_withdrawals")
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();
    let _ = conn.execute("DELETE FROM temp.pending_question_withdrawals", []);
    rows
}

/// Publish any `WorkItemChanged` events staged in `temp.pending_question_withdrawals`
/// by [`recheck_open_progression_questions_on_conn`] once the caller's transaction commits.
pub(crate) fn drain_withdrawn_question_events_on_conn(conn: &Connection, bus: &boss_event_bus::EventBus) {
    for (product_id, task_id) in drain_temp_withdrawals(conn) {
        bus.publish(boss_event_bus::Event::WorkItemChanged { product_id, task_id });
    }
}

/// Re-evaluate every open progression question's recorded premises inside an
/// existing transaction and withdraw any whose premise no longer holds.
pub(crate) fn recheck_open_progression_questions(
    conn: &Connection,
    pending: &mut PendingEvents,
) -> Result<Vec<String>> {
    for (product_id, task_id) in drain_temp_withdrawals(conn) {
        pending.push(boss_event_bus::Event::WorkItemChanged { product_id, task_id });
    }
    recheck_open_progression_questions_inner(conn, Some(pending))
}

/// [`recheck_open_progression_questions`] for `task_status_audit::execute`,
/// which holds a SQLite savepoint on `conn` without a `&mut PendingEvents`.
/// Staged `WorkItemChanged` notifications live in a SQLite temp table so a
/// transaction rollback discards them automatically.
pub(crate) fn recheck_open_progression_questions_on_conn(conn: &Connection) -> rusqlite::Result<()> {
    match recheck_open_progression_questions_inner(conn, None) {
        Ok(_) => Ok(()),
        Err(error) => match error.downcast::<rusqlite::Error>() {
            Ok(sql_err) => Err(sql_err),
            Err(other) => Err(rusqlite::Error::ToSqlConversionFailure(other.into())),
        },
    }
}

fn recheck_open_progression_questions_inner(
    conn: &Connection,
    mut pending: Option<&mut PendingEvents>,
) -> Result<Vec<String>> {
    if !crate::connection_wait::premise_withdrawal_enabled_on_thread() {
        return Ok(Vec::new());
    }
    let open: Vec<(String, String, String)> = match conn.prepare(
        "SELECT q.id, q.work_item_id, m.value
         FROM operator_questions q INDEXED BY operator_questions_one_open_per_item_kind
         CROSS JOIN metadata m ON m.key = 'operator_question.premises.' || q.id
         WHERE q.status = 'open'
         ORDER BY q.work_item_id",
    ) {
        Ok(mut stmt) => match stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))) {
            Ok(mapped) => mapped.collect::<rusqlite::Result<Vec<_>>>()?,
            Err(err) if sqlite_missing_premises_schema(&err) => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        },
        Err(err) if sqlite_missing_premises_schema(&err) => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    // Premises live only while their question is open.
    match conn.execute(
        "DELETE FROM metadata
         WHERE key >= 'operator_question.premises.' AND key < 'operator_question.premises/'
           AND substr(key, length('operator_question.premises.') + 1) NOT IN
               (SELECT id FROM operator_questions WHERE status = 'open')",
        [],
    ) {
        Ok(_) => {}
        Err(err) if sqlite_missing_premises_schema(&err) => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    }
    if open.is_empty() {
        return Ok(Vec::new());
    }
    let mut withdrawn = Vec::new();
    for (question_id, work_item_id, premises_json) in open {
        let Ok(premises) = serde_json::from_str::<ProgressionQuestionPremises>(&premises_json) else {
            continue;
        };
        let Some(reason) = broken_premise_reason(conn, &work_item_id, &premises)? else {
            continue;
        };
        conn.execute_batch("SAVEPOINT withdraw_stale_progression_question")?;
        let mut local_pending = PendingEvents::new();
        let outcome = (|| -> Result<bool> {
            let changed = conn.execute(
                "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = ?2
                 WHERE id = ?1 AND status = 'open'",
                params![question_id, reason],
            )?;
            if changed == 0 {
                return Ok(false);
            }
            restore_item_after_premise_withdrawn(
                conn,
                &mut local_pending,
                &work_item_id,
                premises.prior_state.as_ref(),
            )?;
            stage_task_board_change(&mut local_pending, conn, &work_item_id)?;
            Ok(true)
        })();
        match outcome {
            Ok(true) => {
                conn.execute_batch("RELEASE withdraw_stale_progression_question")?;
                if let Some(caller_pending) = pending.as_deref_mut() {
                    caller_pending.append(local_pending);
                } else {
                    conn.execute_batch(
                        "CREATE TEMP TABLE IF NOT EXISTS pending_question_withdrawals (
                             product_id TEXT NOT NULL,
                             task_id TEXT NOT NULL
                         )",
                    )?;
                    WITHDRAWALS_STAGED.with(|flag| flag.set(true));
                    for event in local_pending.into_events() {
                        if let boss_event_bus::Event::WorkItemChanged { product_id, task_id } = event {
                            conn.execute(
                                "INSERT INTO temp.pending_question_withdrawals (product_id, task_id) VALUES (?1, ?2)",
                                params![product_id, task_id],
                            )?;
                        }
                    }
                }
                conn.execute(
                    "DELETE FROM metadata WHERE key = ?1",
                    [question_premises_metadata_key(&question_id)],
                )?;
                tracing::info!(
                    work_item_id = %work_item_id,
                    question_id = %question_id,
                    withdrawn_reason = %reason,
                    "progression question withdrawn because a premise no longer holds",
                );
                withdrawn.push(work_item_id);
            }
            Ok(false) => {
                conn.execute_batch("RELEASE withdraw_stale_progression_question")?;
            }
            Err(error) => {
                conn.execute_batch(
                    "ROLLBACK TO withdraw_stale_progression_question; RELEASE withdraw_stale_progression_question",
                )?;
                tracing::warn!(
                    work_item_id = %work_item_id,
                    question_id = %question_id,
                    ?error,
                    "failed to withdraw stale progression question",
                );
            }
        }
    }
    Ok(withdrawn)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Withdraw an open progression question on `work_item_id` when its pull
    /// request has merged or closed on GitHub, returning `true` if withdrawn.
    pub fn withdraw_progression_question_for_terminal_pr(
        &self,
        work_item_id: &str,
        terminal_state: &str,
    ) -> Result<bool> {
        if !self.feature_flag_enabled(crate::PROGRESSION_QUESTION_PREMISE_WITHDRAWAL_FLAG, true) {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT q.id, m.value
                 FROM operator_questions q INDEXED BY operator_questions_one_open_per_item_kind
                 CROSS JOIN metadata m ON m.key = 'operator_question.premises.' || q.id
                 WHERE q.work_item_id = ?1 AND q.status = 'open'",
                [work_item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((question_id, premises_json)) = row else {
            return Ok(false);
        };
        let premises: ProgressionQuestionPremises = serde_json::from_str(&premises_json)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reason = format!("withdrawn: pull request {terminal_state}");
        let changed = tx.execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = ?2
             WHERE id = ?1 AND status = 'open'",
            params![question_id, reason],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM metadata WHERE key = ?1",
            [question_premises_metadata_key(&question_id)],
        )?;
        let mut pending = PendingEvents::new();
        restore_item_after_premise_withdrawn(&tx, &mut pending, work_item_id, premises.prior_state.as_ref())?;
        stage_task_board_change(&mut pending, &tx, work_item_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        tracing::info!(
            work_item_id,
            %question_id,
            withdrawn_reason = %reason,
            "progression question withdrawn because pull request ended",
        );
        Ok(true)
    }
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
