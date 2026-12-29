use super::*;

/// A revision shares its root design; project tasks share their project's
/// design. Never let the resolver's requested design choose this association.
fn design_for_item(conn: &Connection, item_id: &str) -> Result<Option<String>> {
    let Some(task) = query_task(conn, item_id)? else {
        return Ok(None);
    };
    let root_id = chain_root(conn, &task.id)?;
    let Some(root) = query_task(conn, &root_id)? else {
        return Ok(None);
    };
    if root.kind == TaskKind::Design {
        return Ok(Some(root.id));
    }
    if let Some(project_id) = root.project_id {
        return design_for_project(conn, &project_id);
    }
    Ok(None)
}

fn design_for_project(conn: &Connection, project_id: &str) -> Result<Option<String>> {
    let mut stmt =
        conn.prepare("SELECT id FROM tasks WHERE project_id = ?1 AND kind = 'design' AND deleted_at IS NULL LIMIT 2")?;
    let ids = stmt
        .query_map([project_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(if ids.len() == 1 { ids.into_iter().next() } else { None })
}

pub(super) fn comment(conn: &Connection, id: &str, author: InstructionAuthor) -> Result<Option<InstructionSnapshot>> {
    let Some(comment) = crate::comments::query_comment(conn, id)? else {
        return Ok(None);
    };
    let owner = crate::products_design::resolve_doc_owner_on(conn, &comment.artifact_kind, &comment.artifact_id)?;
    let design_id = match owner {
        Some(owner) => query_task(conn, &owner.chain_root_id)?
            .filter(|task| task.kind == TaskKind::Design)
            .map(|task| task.id),
        None if comment.artifact_kind == "work_item" => design_for_item(conn, &comment.artifact_id)?,
        None => None,
    };
    Ok(Some(
        InstructionSnapshot::builder()
            .reference(InstructionRef::DesignComment {
                comment_id: id.to_owned(),
            })
            .maybe_design_id(design_id)
            .text(comment.body)
            .written_at(comment.created_at.parse()?)
            .author(author)
            .build(),
    ))
}

pub(super) fn answer(conn: &Connection, id: &str, author: InstructionAuthor) -> Result<Option<InstructionSnapshot>> {
    if id.starts_with("atn_") {
        return attention_answer(conn, id, author);
    }
    let row: Option<(String, String, String, String)> = conn.query_row(
        "SELECT work_item_id, question_json, answer_json, answered_at FROM operator_questions WHERE id = ?1 AND status = 'answered' AND answer_json IS NOT NULL",
        [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).optional()?;
    let Some((item_id, question, answer, at)) = row else {
        return Ok(None);
    };
    // Keep the exact serialized answer alongside the exact question/choices.
    // A Yes/No answer without the question is not sufficient evidence.
    Ok(Some(
        InstructionSnapshot::builder()
            .reference(InstructionRef::QuestionAnswer {
                question_id: id.to_owned(),
                answer_id: Some(next_id("ans")),
            })
            .maybe_design_id(design_for_item(conn, &item_id)?)
            .text(answer)
            .context(question)
            .written_at(at.parse()?)
            .author(author)
            .build(),
    ))
}

fn attention_answer(conn: &Connection, id: &str, author: InstructionAuthor) -> Result<Option<InstructionSnapshot>> {
    let row = conn
        .query_row(
            "SELECT COALESCE(g.source_task_id, g.association_task_id), g.association_project_id,
                a.prompt_text, a.choice_options, a.answer, a.answered_at
         FROM attentions a JOIN attention_groups g ON g.id = a.group_id
         WHERE a.id = ?1 AND g.kind = 'question' AND a.answer_state = 'answered' AND a.answer IS NOT NULL",
            [id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((item, project, prompt, options, answer, at)) = row else {
        return Ok(None);
    };
    let design = match (item, project) {
        (Some(item), _) => design_for_item(conn, &item)?,
        (None, Some(project)) => design_for_project(conn, &project)?,
        _ => None,
    };
    Ok(Some(
        InstructionSnapshot::builder()
            .reference(InstructionRef::QuestionAnswer {
                question_id: id.to_owned(),
                answer_id: Some(next_id("ans")),
            })
            .maybe_design_id(design)
            .text(answer)
            .context(serde_json::to_string(
                &serde_json::json!({"prompt": prompt, "choices": options}),
            )?)
            .written_at(at.parse()?)
            .author(author)
            .build(),
    ))
}

pub(super) fn work_item(
    conn: &Connection,
    reference: &InstructionRef,
    author: InstructionAuthor,
    written_at: i64,
) -> Result<Option<InstructionSnapshot>> {
    let InstructionRef::WorkItemInstruction { work_item_id, .. } = reference else {
        bail!("expected work item instruction");
    };
    let Some(task) = query_task(conn, work_item_id)? else {
        return Ok(None);
    };
    Ok(Some(
        InstructionSnapshot::builder()
            .reference(reference.clone())
            .maybe_design_id(design_for_item(conn, work_item_id)?)
            .text(task.description)
            .written_at(written_at)
            .author(author)
            .build(),
    ))
}

pub(super) fn local(conn: &Connection, reference: &InstructionRef) -> Result<Option<InstructionSnapshot>> {
    match reference {
        InstructionRef::DesignComment { comment_id } => comment(conn, comment_id, InstructionAuthor::Unverifiable),
        InstructionRef::QuestionAnswer { question_id, answer_id } => {
            if answer_id.is_some() {
                let current = answer(conn, question_id, InstructionAuthor::Unverifiable)?;
                // Event snapshots retain their own text; source triggers mark replacements.
                Ok(current.and(evidence::read(conn, reference)?.map(|record| record.snapshot)))
            } else {
                // An omitted answer_id is the latest captured event, never a new snapshot.
                match evidence::answer_references_for_question(conn, question_id)?.pop() {
                    Some(captured) => Ok(evidence::read(conn, &captured)?.map(|record| record.snapshot)),
                    None => Ok(None),
                }
            }
        }
        InstructionRef::WorkItemInstruction { .. } => match evidence::read(conn, reference)? {
            Some(record) => work_item(
                conn,
                reference,
                InstructionAuthor::Unverifiable,
                record.snapshot.written_at,
            ),
            None => Ok(None),
        },
        InstructionRef::PullRequestConversationComment { .. } => bail!("PR comments require a provider read"),
    }
}

pub(super) fn bind_pull_request(conn: &Connection, snapshot: &mut InstructionSnapshot) -> Result<()> {
    let InstructionRef::PullRequestConversationComment {
        repository, pr_number, ..
    } = &snapshot.reference
    else {
        return Ok(());
    };
    if snapshot.context.is_empty() {
        return Ok(());
    }
    let url = format!("https://github.com/{repository}/pull/{pr_number}");
    let id: Option<String> = conn
        .query_row(
            "SELECT id FROM tasks WHERE pr_url = ?1 AND kind = 'design' ORDER BY created_at, id LIMIT 1",
            [url],
            |r| r.get(0),
        )
        .optional()?;
    snapshot.design_id = id;
    Ok(())
}
