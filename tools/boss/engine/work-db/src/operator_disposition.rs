//! Engine-side execution and creation-time validation of structured choice dispositions.
use super::*;
use crate::chain_helpers::{ARCHIVE_MECHANISM_MANUAL_STATUS_CHANGE, ArchiveProvenance, archive_revision_task_as_actor};
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{ChoiceDisposition, OperatorAnswerType, OperatorQuestion, OperatorQuestionView};
use rusqlite::Transaction;

/// Whether this work item can park on a question or an auto-applied split.
///
/// Active and Todo can. A task already blocked awaiting an operator answer
/// or the gatekeeper can too: the engine may re-raise a replacement
/// question while the task is still waiting on the human or on an in-flight
/// evaluation. A progression run is sent to an item that is already stuck,
/// so any non-terminal open item can park on its question; `progression_done`
/// moves the item when the run ends. Terminal rows, deleted rows, and domain
/// holds (`ci_failure`, `merge_conflict`, …) stay as they are.
pub(super) fn question_parkable(task: &Task, execution_kind: ExecutionKind) -> bool {
    if task.deleted_at.is_some() {
        return false;
    }
    let progression_ask = execution_kind == ExecutionKind::Progression && !task.status.is_terminal();
    progression_ask
        || matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
        || (task.status == TaskStatus::Blocked
            && matches!(
                task.blocked_reason.as_deref(),
                Some("awaiting_operator_answer" | boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
            ))
}

/// Validate a decision card at creation time so a stored card can never offer
/// an option whose disposition is missing or cannot be executed by the engine.
pub(crate) fn validate_question_for_creation(
    asking: Option<&Task>,
    question: &OperatorQuestion,
) -> std::result::Result<(), String> {
    question.answer_type.validate_for_creation()?;
    question.validate_no_cli_instructions()?;
    let offers_item_action = matches!(
        &question.answer_type,
        OperatorAnswerType::MultipleChoice { options, .. }
            if options.iter().any(|opt| matches!(
                opt.disposition,
                ChoiceDisposition::Archive
                    | ChoiceDisposition::Park
                    | ChoiceDisposition::RemoveDependency
                    | ChoiceDisposition::Restart
                    | ChoiceDisposition::ArchiveRevision
                    | ChoiceDisposition::RetryCi
            ))
    );
    if !offers_item_action {
        return Ok(());
    }
    // A run whose work item is not a task (a project or product design run)
    // has no item for these dispositions to act on; every other kind of
    // question is fine.
    let Some(task) = asking else {
        return Err("executable item options can only be offered on a task, chore, revision, or followup".into());
    };
    if task.deleted_at.is_some() || task.status.is_terminal() {
        let state = if task.deleted_at.is_some() {
            "deleted".to_owned()
        } else {
            task.status.to_string()
        };
        return Err(format!(
            "cannot offer executable item options on {} while it is {state}",
            task.id
        ));
    }
    Ok(())
}

/// Why a revision cannot be archived through a question or verb.
pub(crate) enum RevisionArchiveRefusal {
    NotAChainRevision,
    AlreadyFinished(String),
    LiveExecution { execution: String, status: String },
}

/// The open revision `target` of `asking`'s chain when it may be archived:
/// same chain, not terminal, and no live or pending execution. Shared by the
/// progression verb and the owner's answer so the two enforce the same rules.
pub(crate) fn archivable_chain_revision(
    conn: &Connection,
    asking_id: &str,
    target: &str,
) -> Result<std::result::Result<Task, RevisionArchiveRefusal>> {
    let Some(revision) = query_task(conn, target)?.filter(|task| task.kind == TaskKind::Revision) else {
        return Ok(Err(RevisionArchiveRefusal::NotAChainRevision));
    };
    if chain_root(conn, &revision.id)? != chain_root(conn, asking_id)? {
        return Ok(Err(RevisionArchiveRefusal::NotAChainRevision));
    }
    if revision.deleted_at.is_some() || revision.status.is_terminal() {
        return Ok(Err(RevisionArchiveRefusal::AlreadyFinished(
            revision.status.to_string(),
        )));
    }
    if let Some((execution, status)) =
        crate::progression_verbs::live_or_pending_execution_except(conn, &revision.id, None)?
    {
        return Ok(Err(RevisionArchiveRefusal::LiveExecution {
            execution,
            status: status.to_string(),
        }));
    }
    Ok(Ok(revision))
}

/// Validate the targets of a card's executable options against the asking
/// item: a `remove_dependency` target must be a current prerequisite of it and
/// an `archive_revision` target must be an open revision of its chain.
pub(crate) fn validate_question_targets(
    conn: &Connection,
    asking: Option<&Task>,
    question: &OperatorQuestion,
) -> Result<std::result::Result<(), String>> {
    let (OperatorAnswerType::MultipleChoice { options, .. }, Some(task)) = (&question.answer_type, asking) else {
        return Ok(Ok(()));
    };
    for option in options {
        let target = option.target.as_deref().unwrap_or_default();
        match option.disposition {
            ChoiceDisposition::RemoveDependency => {
                let waits = crate::work_dependencies::query_edge(
                    conn,
                    &task.id,
                    target,
                    crate::work_dependencies::RELATION_BLOCKS,
                )?
                .is_some();
                if !waits {
                    return Ok(Err(format!(
                        "`{}` removes a dependency on `{target}`, but {} does not wait on it; name a work item it currently waits on",
                        option.label, task.id
                    )));
                }
            }
            ChoiceDisposition::ArchiveRevision => match archivable_chain_revision(conn, &task.id, target)? {
                Err(RevisionArchiveRefusal::NotAChainRevision) => {
                    return Ok(Err(format!(
                        "`{}` archives `{target}`, which is not a revision of {}'s chain",
                        option.label, task.id
                    )));
                }
                Err(RevisionArchiveRefusal::AlreadyFinished(status)) => {
                    return Ok(Err(format!(
                        "`{}` archives `{target}`, which is already `{status}`",
                        option.label
                    )));
                }
                Ok(_) | Err(RevisionArchiveRefusal::LiveExecution { .. }) => {}
            },
            _ => {}
        }
    }
    Ok(Ok(()))
}

/// Resolve the owner-executable disposition of `choice` from the card's
/// structured option metadata — never from button label text. Non-owner
/// answerers always return `None` so worker/coordinator answers resume instead
/// of archiving or parking.
pub(crate) fn owner_choice_disposition(
    actor: &str,
    question: &OperatorQuestionView,
    choice: &str,
) -> Option<ChoiceDisposition> {
    if actor != LAST_STATUS_ACTOR_HUMAN {
        return None;
    }
    question.answer_type.choice_disposition(choice)
}

/// Park the item as the owner and settle the answered question.
///
/// The answer is first carried exactly as an ordinary choice would carry
/// it (`restart_after_answer_from` with the explicit start suppressed): the
/// brief gains the recorded answer, autostart is restored, an item still
/// gated by prerequisites settles into the normal dependency block, and
/// the continuation over the answered execution is queued. The park then
/// cancels that never-started continuation as a park cancellation, so
/// nothing launches while the hold is in force and un-parking re-mints
/// exactly one.
pub(crate) fn park_answer_in_tx(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    task: &Task,
    question: &OperatorQuestionView,
    block: &str,
    now: &str,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<Vec<String>> {
    anyhow::ensure!(
        attribution.actor == LAST_STATUS_ACTOR_HUMAN,
        "only the owner can choose to park an item"
    );
    crate::pr_flow::restart_after_answer_from(
        pending,
        tx,
        task,
        question,
        block,
        RestartOptions::new(now, true).with_resume_by_disposition(true),
        crate::task_status_audit::WriteAttribution {
            actor: attribution.actor,
            provenance: Some(attribution.provenance.unwrap_or("operator_question_park")),
        },
    )?;
    park_chain_root_in_tx(tx, pending, task, attribution.actor, now)
}

/// Park the item's chain root as the owner and return every work item the
/// park touched. Revisions share their parent's parking boundary, as in the
/// ladder. Shared by the answer handler and the attention path so the two
/// cannot drift in who may park or in the recorded reason.
pub(crate) fn park_chain_root_in_tx(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    task: &Task,
    actor: &str,
    now: &str,
) -> Result<Vec<String>> {
    anyhow::ensure!(
        actor == LAST_STATUS_ACTOR_HUMAN,
        "only the owner can choose to park an item"
    );
    let root = get_chain_root_task(tx, &task.id)?.unwrap_or_else(|| task.clone());
    crate::parking::set_task_parked(
        tx,
        pending,
        &root.id,
        true,
        Some("the owner chose to park this item in an operator question"),
        actor,
        now,
    )?;
    let mut touched = vec![root.id];
    if !touched.contains(&task.id) {
        touched.push(task.id.clone());
    }
    Ok(touched)
}

/// An owner's answer to a multiple-choice card, with everything needed to
/// perform the action its option names.
#[derive(Clone, Copy, bon::Builder)]
pub(crate) struct ExecutableChoice<'a> {
    pub task: &'a Task,
    pub question: &'a OperatorQuestionView,
    pub choice: &'a str,
    pub now: &'a str,
    pub answered_at: &'a chrono::DateTime<chrono::Utc>,
    pub suppress_start: bool,
    pub attribution: crate::task_status_audit::WriteAttribution<'a>,
}

impl<'a> ExecutableChoice<'a> {
    /// The same answer with `choice` filled in.
    pub(crate) fn with_choice<'b>(&self, choice: &'b str) -> ExecutableChoice<'b>
    where
        'a: 'b,
    {
        ExecutableChoice { choice, ..*self }
    }

    /// The recorded-answer block appended to the asking item's brief.
    fn block(&self) -> String {
        let timestamp = self.answered_at.format("%Y-%m-%d %H:%M UTC").to_string();
        crate::proposals::choice_block(self.question, self.choice, &timestamp)
    }

    /// Park the asking item's chain root, carrying the answer first.
    pub(crate) fn park_in_tx(&self, tx: &Transaction<'_>, pending: &mut PendingEvents) -> Result<Vec<String>> {
        park_answer_in_tx(
            tx,
            pending,
            self.task,
            self.question,
            &self.block(),
            self.now,
            self.attribution,
        )
    }
}

/// Result of an owner-executable choice that mutates work and then proceeds.
pub(crate) struct ExecutableChoiceEffect {
    pub minted: bool,
    pub dispatch: Option<String>,
    pub touched: Vec<String>,
}

impl ExecutableChoiceEffect {
    pub(crate) fn apply_to(self, minted: &mut bool, dispatch: &mut Option<String>, touched: &mut Vec<String>) {
        (*minted, *dispatch, *touched) = (self.minted, self.dispatch, self.touched);
    }
}

/// Owner-executable dispositions that the engine performs instead of asking.
pub(crate) fn is_executable_choice_disposition(disposition: Option<ChoiceDisposition>) -> bool {
    matches!(
        disposition,
        Some(
            ChoiceDisposition::RemoveDependency
                | ChoiceDisposition::Restart
                | ChoiceDisposition::ArchiveRevision
                | ChoiceDisposition::RetryCi
        )
    )
}

/// Perform the engine action named by an owner-executable disposition, then
/// resume/dispatch the asking item. Agent undepend repeat-refusal does not
/// apply: an explicit human answer is the authority that removes the edge.
pub(crate) fn apply_executable_choice_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    request: ExecutableChoice<'_>,
) -> Result<ExecutableChoiceEffect> {
    let block = request.block();
    let ExecutableChoice {
        task,
        question,
        choice,
        now,
        suppress_start,
        attribution,
        ..
    } = request;
    anyhow::ensure!(
        attribution.actor == LAST_STATUS_ACTOR_HUMAN,
        "only the owner can choose an executable item disposition"
    );
    let Some(option) = question.answer_type.choice_option(choice) else {
        anyhow::bail!("`{choice}` is not an offered answer for this question");
    };
    let restart = RestartOptions::new(now, suppress_start).with_ordinary_start();
    match option.disposition {
        ChoiceDisposition::RemoveDependency => {
            let target = option.target.as_deref().filter(|id| !id.is_empty()).ok_or_else(|| {
                anyhow::anyhow!("choice `{choice}` is remove_dependency and needs a target work-item id")
            })?;
            anyhow::ensure!(
                crate::work_dependencies::delete_edge(tx, &task.id, target, crate::work_dependencies::RELATION_BLOCKS)?,
                "{} does not wait on {target}, so there is no dependency to remove",
                task.id
            );
            crate::dep_helpers::maybe_engine_unblock_dependent_as_actor(pending, tx, &task.id, now, attribution.actor)?;
        }
        ChoiceDisposition::Restart => {
            tx.execute(
                "UPDATE tasks SET dispatch_failed_reason = NULL, dispatch_failed_error = NULL,
                 dispatch_failed_at = NULL WHERE id = ?1",
                params![task.id],
            )?;
        }
        ChoiceDisposition::ArchiveRevision => {
            let target = option.target.as_deref().filter(|id| !id.is_empty()).ok_or_else(|| {
                anyhow::anyhow!("choice `{choice}` is archive_revision and needs a target revision id")
            })?;
            anyhow::ensure!(
                target != task.id,
                "archive_revision cannot target the asking item; use archive to retire it"
            );
            match archivable_chain_revision(tx, &task.id, target)? {
                Ok(_) => {}
                Err(RevisionArchiveRefusal::NotAChainRevision) => {
                    anyhow::bail!("{target} is not a revision of {}'s chain", task.id)
                }
                Err(RevisionArchiveRefusal::AlreadyFinished(status)) => {
                    anyhow::bail!("{target} is already `{status}` and cannot be archived")
                }
                Err(RevisionArchiveRefusal::LiveExecution { execution, status }) => {
                    anyhow::bail!("{target} still has a running or queued execution {execution} ({status})")
                }
            }
            let archived = archive_revision_task_as_actor(
                tx,
                target,
                now,
                ArchiveProvenance::new(
                    ARCHIVE_MECHANISM_MANUAL_STATUS_CHANGE,
                    "the owner chose to archive this revision in an operator question",
                ),
                attribution.actor,
            )?;
            anyhow::ensure!(archived > 0, "{target} is not an open revision that can be archived");
            cascade_dependents_after_prereq_status_change(pending, tx, target, "archived", now)?;
        }
        ChoiceDisposition::RetryCi => {
            let ci_target = if task.kind == TaskKind::Revision {
                get_chain_root_task(tx, &task.id)?.unwrap_or_else(|| task.clone())
            } else {
                task.clone()
            };
            crate::blocking::retry_ci_remediation_in_tx(tx, &ci_target.id, now, attribution.actor)?
                .ok_or_else(|| anyhow::anyhow!("{} is not an open work item that can retry CI", ci_target.id))?;
        }
        other => anyhow::bail!("disposition `{other}` is not an executable item action"),
    }
    let restarted =
        crate::pr_flow::restart_after_answer_from(pending, tx, task, question, &block, restart, attribution)?;
    let mut touched = vec![task.id.clone()];
    if let ChoiceDisposition::ArchiveRevision = option.disposition
        && let Some(target) = option.target.as_deref()
        && !touched.iter().any(|id| id == target)
    {
        touched.push(target.to_owned());
    }
    Ok(ExecutableChoiceEffect {
        minted: restarted.minted,
        dispatch: restarted.dispatch_work_item_id,
        touched,
    })
}

pub(super) const MIGRATION_ID: &str = "20261128_0230_operator_question_dispositions";

/// Give every open multiple-choice card stored before dispositions existed
/// structured `options`, so answering it executes the action its button names.
///
/// This is the one place label wording is interpreted: a one-time repair of
/// rows written when the engine matched labels. Labels that carried an engine
/// effect before (archive/park an item, the progression ladder's three
/// buttons, the merge-conflict mismatch's two buttons) map to that
/// effect's disposition; every other label becomes `resume`. Rows that already
/// carry `options`, and answered or withdrawn rows, are left untouched.
pub(super) fn migrate(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, question_json,
                EXISTS(SELECT 1 FROM progression_ladder l WHERE l.question_id = operator_questions.id),
                conflict_resolution_id IS NOT NULL
         FROM operator_questions WHERE status = 'open'",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for (id, json, is_ladder, is_mismatch) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&json) else {
            continue;
        };
        let Some(answer_type) = value.get_mut("answer_type").and_then(|v| v.as_object_mut()) else {
            continue;
        };
        if answer_type.get("kind").and_then(|v| v.as_str()) != Some("multiple_choice")
            || answer_type
                .get("options")
                .and_then(|v| v.as_array())
                .is_some_and(|options| !options.is_empty())
        {
            continue;
        }
        let Some(choices) = answer_type.get("choices").and_then(|v| v.as_array()) else {
            continue;
        };
        let options: Vec<serde_json::Value> = choices
            .iter()
            .filter_map(|choice| choice.as_str())
            .map(|label| {
                serde_json::json!({
                    "disposition": legacy_label_disposition(label, is_ladder, is_mismatch).as_str(),
                    "label": label,
                })
            })
            .collect();
        if options.len() != choices.len() {
            continue;
        }
        answer_type.insert("options".to_owned(), serde_json::Value::Array(options));
        conn.execute(
            "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(&value)?],
        )?;
    }
    Ok(())
}

/// The effect a legacy label had, for [`migrate`] only.
fn legacy_label_disposition(label: &str, is_ladder: bool, is_mismatch: bool) -> ChoiceDisposition {
    if is_ladder {
        match label {
            crate::progression_ladder::PARK_IT => return ChoiceDisposition::Park,
            crate::progression_ladder::ARCHIVE_IT => return ChoiceDisposition::Archive,
            _ => return ChoiceDisposition::Resume,
        }
    }
    if is_mismatch {
        match label {
            boss_protocol::CONFLICT_MISMATCH_CHOICE_REWRITE => return ChoiceDisposition::RewriteOntoBase,
            boss_protocol::CONFLICT_MISMATCH_CHOICE_FORCE_MERGE => return ChoiceDisposition::ForceMerge,
            _ => return ChoiceDisposition::Resume,
        }
    }
    match label.trim().to_ascii_lowercase().as_str() {
        "archive this item"
        | "archive this chore"
        | "archive this task"
        | "archive this revision"
        | "archive this followup" => ChoiceDisposition::Archive,
        "park this item" | "park this chore" | "park this task" | "park this revision" | "park this followup" => {
            ChoiceDisposition::Park
        }
        _ => ChoiceDisposition::Resume,
    }
}
