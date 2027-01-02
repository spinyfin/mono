//! Questions from workers whose parent lifecycle cannot be parked.
use super::*;
use boss_protocol::{
    FileCountBypassSpec, OperatorAnswerType, OperatorQuestion, OperatorQuestionRecord, OperatorQuestionView,
};

/// A new declaration replaces this execution's earlier fallback decision.
pub(crate) fn dismiss_superseded_in_tx(conn: &Connection, execution_id: &str) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT g.id FROM attention_groups g JOIN operator_questions q
         ON g.grouping_key = 'worker_question|' || q.execution_id || '|' || q.id
         WHERE q.execution_id = ?1 AND g.state NOT IN ('actioned', 'dismissed')",
    )?;
    let ids = stmt
        .query_map([execution_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        super::lifecycle::dismiss_group_in_tx(conn, &id, "declaration_superseded", &now_string())?;
    }
    Ok(())
}

/// Whether a successor continues the PR covered by the original question.
pub(super) enum QuestionSuccessor {
    Revision,
    NoPr,
    FinishedPr,
}

pub fn create_in_tx(
    conn: &Connection,
    task: &Task,
    execution_id: &str,
    question: &OperatorQuestion,
) -> Result<(Attention, AttentionGroup)> {
    create_with_key(conn, task, question, format!("worker_question|{execution_id}"))
}

/// Bind retained questions to their row, so later declarations cannot replace the answer contract.
pub(crate) fn create_for_question_in_tx(
    conn: &Connection,
    task: &Task,
    execution_id: &str,
    question_id: &str,
    question: &OperatorQuestion,
) -> Result<(Attention, AttentionGroup)> {
    create_with_key(
        conn,
        task,
        question,
        format!("worker_question|{execution_id}|{question_id}"),
    )
}

fn create_with_key(
    conn: &Connection,
    task: &Task,
    question: &OperatorQuestion,
    grouping_key: String,
) -> Result<(Attention, AttentionGroup)> {
    let mut prompt = format!(
        "Question from {} {}\n\n{}\n\n{}",
        task.short_label(),
        task.name,
        question.text,
        question.explanation
    );
    let (question_type, choices) = match &question.answer_type {
        OperatorAnswerType::YesNo => ("yes_no", None),
        OperatorAnswerType::YesNoWait { name, brief } => {
            prompt.push_str(&format!("\n\nNo creates a human-driven prerequisite: {name}\n\n{brief}\n\nThe original waits until a person completes it. Yes proceeds now."));
            ("yes_no", None)
        }
        OperatorAnswerType::MultipleChoice { choices, .. } => {
            ("multiple_choice", Some(serde_json::to_string(choices)?))
        }
        OperatorAnswerType::PerItemChoice { items, choices, .. } => (
            "per_item_choice",
            Some(serde_json::to_string(&serde_json::json!({
                "items": items,
                "choices": choices,
            }))?),
        ),
        OperatorAnswerType::CreatePrerequisiteTask { name, brief, .. } => {
            let (yes, no) = question
                .answer_type
                .option_labels()
                .map_or(("Yes", "No"), |labels| (labels.yes.as_str(), labels.no.as_str()));
            if question.answer_type.no_coherent_split().is_none() {
                prompt.push_str(&format!("\n\nPrerequisite: {name}\n\n{brief}\n\n{yes} creates or links this prerequisite for the work that handles this answer."));
            }
            if let Some(spec) = question.answer_type.file_count_bypass() {
                if question.answer_type.no_coherent_split().is_some() {
                    prompt.push_str(&format!(
                        " Yes authorizes a change/file-count exception for this PR only, up to {} files (limit {}), and the work continues in one PR. No continues the work to find a split without authorizing an exception.",
                        spec.files, spec.limit
                    ));
                } else if spec.asks_bypass() {
                    prompt.push_str(&format!(
                        " {no} authorizes a change/file-count exception for this PR only, up to {} files (limit {}), and the work continues in one PR.",
                        spec.files, spec.limit
                    ));
                }
            }
            (
                "yes_no",
                question
                    .answer_type
                    .option_labels()
                    .map(serde_json::to_string)
                    .transpose()?,
            )
        }
        OperatorAnswerType::LinkPrerequisiteTask {
            name,
            pr_url,
            work_item_id,
            ..
        } => {
            let mut existing = format!("\n\nExisting prerequisite: {name}");
            if let Some(pr_url) = pr_url.as_deref().filter(|url| !url.is_empty()) {
                existing.push_str(&format!("\n\nPull request: {pr_url}"));
            }
            if !work_item_id.is_empty() {
                existing.push_str(&format!("\n\nTask id: {work_item_id}"));
            }
            existing
                .push_str("\n\nYes links this task as a prerequisite and waits for it. It does not create a new task.");
            prompt.push_str(&existing);
            ("yes_no", None)
        }
        OperatorAnswerType::Prompt => ("prompt", None),
    };
    create_attention_in_tx(
        conn,
        CreateAttentionInput::builder()
            .kind("question")
            .group_key(grouping_key)
            .maybe_association_project_id(task.project_id.clone())
            .maybe_association_task_id(task.project_id.is_none().then(|| task.id.clone()))
            .source_task_id(&task.id)
            .source_kind("task_transcript")
            .question_type(question_type)
            .maybe_choice_options(choices)
            .prompt_text(prompt)
            .build(),
    )
}

/// Insert the answer consumer immediately before the blocked asking revision.
/// The consumer inherits its prerequisites, while later revisions retain their
/// existing order behind the source. The source's domain blocker is untouched.
/// Creation uses autostart=false so no execution observes the temporary tail gate.
pub(super) fn order_recovery_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    source: &Task,
    recovery: &Task,
    actor: &str,
    provenance: Option<&str>,
) -> Result<()> {
    let now = now_string();
    let prefix = boss_protocol::CREATED_VIA_CONFLICT_RECOVERY_PREFIX;
    if source.created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX) || source.created_via.starts_with(prefix) {
        let source_id = source.created_via.strip_prefix(prefix).unwrap_or(&source.id);
        conn.execute(
            "UPDATE tasks SET created_via = ?2 WHERE id = ?1",
            params![recovery.id, format!("{prefix}{source_id}")],
        )?;
    }
    for edge in deps::prerequisites_of(conn, &recovery.id, Some(RELATION_BLOCKS))? {
        deps::delete_edge(conn, &recovery.id, &edge.prerequisite_id, RELATION_BLOCKS)?;
    }
    for edge in deps::prerequisites_of(conn, &source.id, Some(RELATION_BLOCKS))? {
        deps::insert_edge(conn, &recovery.id, &edge.prerequisite_id, RELATION_BLOCKS, &now)?;
    }
    deps::insert_edge(conn, &source.id, &recovery.id, RELATION_BLOCKS, &now)?;
    crate::task_status_audit::execute(
        conn,
        &crate::task_status_audit::compose_basis("order_recovery_in_tx", provenance),
        actor,
        "UPDATE tasks SET autostart = 1 WHERE id = ?1",
        [&recovery.id],
    )?;
    maybe_engine_unblock_dependent(pending, conn, &recovery.id, &now)?;
    let task = query_task(conn, &recovery.id).require("task", &recovery.id)?;
    reconcile_revision_execution(pending, conn, &mut ExecutionReconcileResult::default(), &task)?;
    Ok(())
}

/// Stored question for a `worker_question|` group, when the asking run
/// recorded one.
pub(super) fn stored_question(conn: &Connection, group: &AttentionGroup) -> Result<Option<OperatorQuestionRecord>> {
    let Some(execution_id) = group.grouping_key.strip_prefix("worker_question|") else {
        return Ok(None);
    };
    let (column, id) = execution_id
        .split_once('|')
        .map_or(("execution_id", execution_id), |(_, question_id)| ("id", question_id));
    conn.query_row(
        &format!(
            "{} WHERE {column} = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
            super::super::pr_flow::OPERATOR_QUESTION_RECORD_SELECT
        ),
        [id],
        super::super::pr_flow::map_question,
    )
    .optional()
    .map_err(Into::into)
}

/// Optional per-option addendum stored on a `worker_question|` group's question.
pub(super) fn choice_addendum(conn: &Connection, group: &AttentionGroup, choice: &str) -> Result<Option<String>> {
    let Some(record) = stored_question(conn, group)? else {
        return Ok(None);
    };
    Ok(record
        .question
        .answer_type
        .choice_option(choice)
        .and_then(|opt| opt.addendum.clone()))
}

/// When the repo owner actions a `worker_question|` group whose answered choice
/// carries an `archive`, `park` or executable (`remove_dependency`, `restart`,
/// `archive_revision`, `retry_ci`) disposition, execute it on the source item in
/// `tx` instead of minting a follow-up revision or chore. Non-owner actors
/// return `Ok(None)` so only the repo owner can archive or park.
pub(super) fn apply_owner_disposition_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    group: &AttentionGroup,
    members: &[Attention],
    actor: &str,
    provenance: Option<&str>,
) -> Result<Option<(String, String, Vec<String>)>> {
    if !group.grouping_key.starts_with("worker_question|") {
        return Ok(None);
    }
    let Some(choice) = members
        .iter()
        .find(|m| m.answer_state == "answered")
        .and_then(|m| m.answer.as_deref())
    else {
        return Ok(None);
    };
    let Some(record) = stored_question(tx, group)? else {
        return Ok(None);
    };
    let Some(disposition) = crate::operator_disposition::owner_choice_disposition(actor, &record.question, choice)
    else {
        return Ok(None);
    };
    if disposition == boss_protocol::ChoiceDisposition::Resume {
        return Ok(None);
    }
    let Some(source_id) = group.source_task_id.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(task) = query_task(tx, source_id)?.filter(|t| t.deleted_at.is_none()) else {
        return Ok(None);
    };
    let reference = serde_json::json!({
        "task_id": task.id,
        "short_id": task.short_id,
        "kind": task.kind,
    })
    .to_string();
    match disposition {
        boss_protocol::ChoiceDisposition::Archive => {
            db.update_task_in_tx(
                tx,
                pending,
                &task.id,
                WorkItemPatch::builder()
                    .status("archived")
                    .archived_reason(choice)
                    .build(),
                crate::task_status_audit::WriteAttribution {
                    actor,
                    provenance: Some(provenance.unwrap_or("operator_question_archive")),
                },
            )?;
            Ok(Some(("archived".to_owned(), reference, vec![task.id])))
        }
        boss_protocol::ChoiceDisposition::Park => {
            let now = now_string();
            let answered_at = chrono::DateTime::from_timestamp(now.parse::<i64>()?, 0)
                .context("answer timestamp is outside the supported range")?;
            let timestamp = boss_engine_utils::iso8601::format_epoch_iso8601(answered_at.timestamp());
            let block = super::super::proposals::choice_block(&record.question, choice, &timestamp, actor);
            // Audited update path: a rejected description guard surfaces as an
            // error instead of silently dropping the recorded answer.
            db.update_task_in_tx(
                tx,
                pending,
                &task.id,
                WorkItemPatch::builder()
                    .description(format!("{}{block}", task.description))
                    .build(),
                crate::task_status_audit::WriteAttribution {
                    actor,
                    provenance: Some(provenance.unwrap_or("operator_question_park")),
                },
            )?;
            let touched = crate::operator_disposition::park_chain_root_in_tx(tx, pending, &task, actor, &now)?;
            Ok(Some(("parked".to_owned(), reference, touched)))
        }
        boss_protocol::ChoiceDisposition::RemoveDependency
        | boss_protocol::ChoiceDisposition::Restart
        | boss_protocol::ChoiceDisposition::ArchiveRevision
        | boss_protocol::ChoiceDisposition::RetryCi => {
            let now = now_string();
            let answered_at = chrono::DateTime::from_timestamp(now.parse::<i64>()?, 0)
                .context("answer timestamp is outside the supported range")?;
            let effect = crate::operator_disposition::apply_executable_choice_in_tx(
                tx,
                pending,
                crate::operator_disposition::ExecutableChoice {
                    task: &task,
                    question: &record.question,
                    choice,
                    now: &now,
                    answered_at: &answered_at,
                    suppress_start: false,
                    background_admission: false,
                    attribution: crate::task_status_audit::WriteAttribution {
                        actor,
                        provenance: Some(provenance.unwrap_or("operator_question")),
                    },
                },
            )?;
            Ok(Some((disposition.as_str().to_owned(), reference, effect.touched)))
        }
        // Engine-reserved dispositions only appear on engine-built cards
        // answered through their own handler, never on a worker question.
        boss_protocol::ChoiceDisposition::Resume
        | boss_protocol::ChoiceDisposition::ForceMerge
        | boss_protocol::ChoiceDisposition::RewriteOntoBase => Ok(None),
    }
}

/// File-count bypass spec when this group was answered No on a split-vs-bypass
/// question. The successor that continues the same PR needs the scoped
/// authorization block, not the generic No disclaimer.
pub(super) fn file_count_bypass_no_spec(
    conn: &Connection,
    group: &AttentionGroup,
    members: &[Attention],
) -> Result<Option<(OperatorQuestionView, FileCountBypassSpec)>> {
    if !members
        .iter()
        .any(|m| m.answer_state == "answered" && m.answer.as_deref() == Some("no"))
    {
        return Ok(None);
    }
    let Some(record) = stored_question(conn, group)? else {
        return Ok(None);
    };
    if !record.question.answer_type.no_authorizes_file_count_bypass() {
        return Ok(None);
    }
    let spec = record.question.answer_type.file_count_bypass().cloned();
    Ok(spec.map(|spec| (record.question, spec)))
}

/// Apply a typed answer to the successor: Yes creates or links a prerequisite;
/// file-count answers record authorization only for a revision of the asking PR.
/// Fresh work retains the answer as history and requires fresh approval.
/// Preserve the source parent's merge/block/terminal lifecycle.
pub(super) fn apply_typed_answer_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    group: &AttentionGroup,
    members: &[Attention],
    produced_ids: &[String],
    successor: QuestionSuccessor,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<()> {
    let answered_yes = members
        .iter()
        .any(|m| m.answer_state == "answered" && m.answer.as_deref() == Some("yes"));
    if answered_yes {
        let Some(record) = stored_question(conn, group)? else {
            return Ok(());
        };
        let now = now_string();
        let answered_at = chrono::DateTime::from_timestamp(now.parse::<i64>()?, 0)
            .context("answer timestamp is outside the supported range")?;
        for id in produced_ids {
            let task = query_task(conn, id).require("task", id)?;
            match &record.question.answer_type {
                OperatorAnswerType::CreatePrerequisiteTask { .. }
                    if record.question.answer_type.no_coherent_split().is_some() =>
                {
                    record_file_count_answer(
                        conn,
                        group,
                        &record.question,
                        record.question.answer_type.no_coherent_split().expect("guarded"),
                        std::slice::from_ref(id),
                        &successor,
                        &now,
                    )?;
                }
                OperatorAnswerType::CreatePrerequisiteTask { name, brief, .. } => {
                    super::super::prerequisite_question::approve_in_tx(
                        pending,
                        conn,
                        &task,
                        super::super::prerequisite_question::Approval::builder()
                            .question(&record.question)
                            .proposed((name, brief))
                            .answered_at(answered_at)
                            .now(&now)
                            .build(),
                        attribution,
                    )?;
                }
                OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. } => {
                    super::super::prerequisite_question::approve_existing_in_tx(
                        pending,
                        conn,
                        &task,
                        super::super::prerequisite_question::ExistingApproval {
                            question: &record.question,
                            existing_id: work_item_id,
                            answered_at,
                            now: &now,
                        },
                        attribution,
                    )?;
                }
                _ => return Ok(()),
            }
            if task.kind == TaskKind::Revision {
                let task = query_task(conn, id).require("task", id)?;
                reconcile_revision_execution(pending, conn, &mut ExecutionReconcileResult::default(), &task)?;
            }
        }
        return Ok(());
    }
    if members
        .iter()
        .any(|m| m.answer_state == "answered" && m.answer.as_deref() == Some("no"))
        && let Some(record) = stored_question(conn, group)?
        && let OperatorAnswerType::YesNoWait { name, brief } = &record.question.answer_type
        && crate::human_prerequisite::enabled(conn)?
    {
        let now = now_string();
        let answered_at = chrono::DateTime::from_timestamp(now.parse::<i64>()?, 0)
            .context("answer timestamp is outside the supported range")?;
        let mut gate_id = None;
        for id in produced_ids {
            let task = query_task(conn, id).require("task", id)?;
            let linked = if let Some(existing_id) = gate_id.as_deref() {
                super::super::prerequisite_question::approve_existing_in_tx(
                    pending,
                    conn,
                    &task,
                    super::super::prerequisite_question::ExistingApproval {
                        question: &record.question,
                        existing_id,
                        answered_at,
                        now: &now,
                    },
                    attribution,
                )?
            } else {
                super::super::prerequisite_question::approve_in_tx(
                    pending,
                    conn,
                    &task,
                    super::super::prerequisite_question::Approval::builder()
                        .question(&record.question)
                        .proposed((name, brief))
                        .human_driven(true)
                        .answered_at(answered_at)
                        .now(&now)
                        .build(),
                    attribution,
                )?
            };
            gate_id = Some(linked.id);
            if task.kind == TaskKind::Revision {
                let task = query_task(conn, id).require("task", id)?;
                reconcile_revision_execution(pending, conn, &mut ExecutionReconcileResult::default(), &task)?;
            }
        }
        return Ok(());
    }
    let Some((question, spec)) = file_count_bypass_no_spec(conn, group, members)? else {
        return Ok(());
    };
    record_file_count_answer(conn, group, &question, &spec, produced_ids, &successor, &now_string())
}

fn answered_by_human_in_group(conn: &Connection, group_id: &str) -> Result<bool> {
    let any_answered: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM attentions WHERE group_id = ?1 AND answer_state = 'answered')",
        [group_id],
        |row| row.get(0),
    )?;
    Ok(any_answered && super::non_human_answer_in_group(conn, group_id)?.is_none())
}

fn record_file_count_answer(
    conn: &Connection,
    group: &AttentionGroup,
    question: &OperatorQuestionView,
    spec: &FileCountBypassSpec,
    produced_ids: &[String],
    successor: &QuestionSuccessor,
    now: &str,
) -> Result<()> {
    let answered_at = chrono::DateTime::from_timestamp(now.parse::<i64>()?, 0)
        .context("answer timestamp is outside the supported range")?;
    let timestamp = boss_engine_utils::iso8601::format_epoch_iso8601(answered_at.timestamp());
    let actor = super::question_answer_actor(conn, question)?.unwrap_or_else(|| LAST_STATUS_ACTOR_HUMAN.into());
    let author = crate::answer_blocks::AnswerAuthor::from_actor(&actor);
    let block = match successor {
        QuestionSuccessor::Revision => {
            anyhow::ensure!(
                !crate::answer_blocks::human_answer_guards_enabled(conn)?
                    || answered_by_human_in_group(conn, &group.id)?,
                "File-count exceptions require the repo owner."
            );
            if author.is_human() {
                super::super::pr_flow::file_count_bypass_authorization_block(question, spec, &timestamp)
            } else {
                crate::answer_blocks::authorization_block(question, &timestamp, &actor)
            }
        }
        QuestionSuccessor::FinishedPr | QuestionSuccessor::NoPr => format!(
            "\n\n## Recorded answer ({timestamp})\n\n{} (`{actor}`) answered {} to: {}\n\nThis successor does not continue an open PR from the original work. This answer is context only and grants no authorization for a new PR; exceeding the file-count limit requires fresh approval.\n",
            author.display_actor_capitalized(),
            question.answer_type.option_labels().map_or(
                if question.answer_type.no_coherent_split().is_some() {
                    "Yes"
                } else {
                    "No"
                },
                |labels| labels.no.as_str()
            ),
            question.text
        ),
    };
    for id in produced_ids {
        let task = query_task(conn, id).require("task", id)?;
        let description = format!("{}{block}", task.description);
        super::super::description_guard::validate_description_update(&task.description, &description, false)?;
        conn.execute(
            "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1",
            params![task.id, description, now],
        )?;
    }
    Ok(())
}
