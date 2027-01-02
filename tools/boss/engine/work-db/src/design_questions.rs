//! Design-doc questions filed through `boss propose design-question`.
//!
//! Proposals and the legacy JSON manifest share the
//! `question|{project_id}|doc:{path}` attention group. A group's stable
//! identity is the design task at the root of its revision chain, so moving
//! the project's `design_doc_path` pointer does not strand an open group.
//!
//! A proposal-backed group also has a durable collection boundary:
//! `collection_required` is set when the first proposal is applied and
//! `collection_complete_at` is set when the submitting execution finishes
//! with an open design PR. Recovery only actions a group after that
//! boundary, so answering the first question while the worker is still
//! sending the rest cannot produce a premature revision.

use super::*;
use crate::proposal_apply::{ApplyDecision, ApplyOutcome};
use boss_protocol::{CreateAttentionInput, DesignQuestionProposalPayload, TaskKind};
use rusqlite::{Connection, params};
use std::collections::HashSet;

const SOURCE_KIND_DESIGN_DOC: &str = "design_doc";

/// Walk a design or a revision chain to its design task. Returns `None` for
/// every other work kind.
pub(crate) fn design_chain_root_task_id(tx: &Connection, task_id: &str) -> Result<Option<String>> {
    let Some(task) = query_task(tx, task_id)? else {
        return Ok(None);
    };
    match task.kind {
        TaskKind::Design => Ok(Some(task.id)),
        TaskKind::Revision => {
            let Some(parent_id) = task.parent_task_id.as_deref().filter(|id| !id.is_empty()) else {
                return Ok(None);
            };
            design_chain_root_task_id(tx, parent_id)
        }
        _ => Ok(None),
    }
}

/// The canonical doc path for a project, falling back to the conventional
/// `docs/designs/<slug>.md` path while the pointer is unset.
pub(crate) fn design_doc_path(project: &boss_protocol::Project) -> String {
    project
        .design_doc_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let slug = if project.slug.trim().is_empty() {
                "design"
            } else {
                project.slug.trim()
            };
            format!("docs/designs/{slug}.md")
        })
}

fn grouping_key_for(project_id: &str, doc_path: &str) -> String {
    format!("question|{project_id}|doc:{doc_path}")
}

fn input_grouping_key(input: &CreateAttentionInput) -> Option<String> {
    if let Some(key) = input.group_key.as_deref().filter(|key| !key.is_empty()) {
        return Some(key.to_owned());
    }
    let project_id = input.association_project_id.as_deref().filter(|id| !id.is_empty())?;
    let doc_path = input.source_doc_path.as_deref().filter(|path| !path.is_empty())?;
    Some(grouping_key_for(project_id, doc_path))
}

/// Find the open design-question group by stable design identity, not by the
/// project's current doc pointer.
pub(crate) fn open_design_group_id(tx: &Connection, project_id: &str, design_task_id: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT id FROM attention_groups
             WHERE kind = 'question'
               AND source_kind = ?1
               AND association_project_id = ?2
               AND source_task_id = ?3
               AND state IN ('open', 'partially_answered')
             ORDER BY generation DESC LIMIT 1",
            params![SOURCE_KIND_DESIGN_DOC, project_id, design_task_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn design_group_ids_for_input(tx: &Connection, input: &CreateAttentionInput) -> Result<Vec<String>> {
    let Some(project_id) = input.association_project_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(Vec::new());
    };
    let source_task_id = input.source_task_id.as_deref().unwrap_or_default();
    let grouping_key = input_grouping_key(input).unwrap_or_default();
    let mut stmt = tx.prepare(
        "SELECT id FROM attention_groups
         WHERE kind = 'question'
           AND source_kind = ?1
           AND association_project_id = ?2
           AND (source_task_id = ?3 OR grouping_key = ?4)",
    )?;
    let rows = stmt.query_map(
        params![SOURCE_KIND_DESIGN_DOC, project_id, source_task_id, grouping_key],
        |row| row.get::<_, String>(0),
    )?;
    collect_rows(rows)
}

/// Drop design-question inputs that were already settled in any generation
/// of the same design. Re-detecting an answered manifest after a revision
/// must not ask the same question again.
pub(crate) fn filter_settled_design_inputs(
    tx: &Connection,
    inputs: Vec<CreateAttentionInput>,
) -> Result<Vec<CreateAttentionInput>> {
    let mut kept = Vec::with_capacity(inputs.len());
    for input in inputs {
        if input.kind != "question" || input.source_kind.as_deref() != Some(SOURCE_KIND_DESIGN_DOC) {
            kept.push(input);
            continue;
        }
        let key = crate::attentions::content_key(
            "question",
            input.question_type.as_deref(),
            input.prompt_text.as_deref(),
            input.source_anchor.as_deref(),
            None,
        );
        let mut settled = false;
        for group_id in design_group_ids_for_input(tx, &input)? {
            for member in crate::attentions::members_in_tx(tx, &group_id)? {
                if member.answer_state == "open" {
                    continue;
                }
                let member_key = crate::attentions::content_key(
                    "question",
                    member.question_type.as_deref(),
                    member.prompt_text.as_deref(),
                    member.source_anchor.as_deref(),
                    None,
                );
                if member_key == key {
                    settled = true;
                    break;
                }
            }
            if settled {
                break;
            }
        }
        if !settled {
            kept.push(input);
        }
    }
    Ok(kept)
}

fn existing_member_id(tx: &Connection, group_id: &str, key: &str) -> Result<Option<String>> {
    for member in crate::attentions::members_in_tx(tx, group_id)? {
        let member_key = crate::attentions::content_key(
            "question",
            member.question_type.as_deref(),
            member.prompt_text.as_deref(),
            member.source_anchor.as_deref(),
            None,
        );
        if member_key == key {
            return Ok(Some(member.id));
        }
    }
    Ok(None)
}

fn stamp_source_proposal_if_missing(
    tx: &Connection,
    group_id: &str,
    key: &str,
    proposal_id: &str,
) -> Result<Option<String>> {
    let Some(id) = existing_member_id(tx, group_id, key)? else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE attentions SET source_proposal_id = COALESCE(source_proposal_id, ?2) WHERE id = ?1",
        params![id, proposal_id],
    )?;
    Ok(Some(id))
}

fn note_proposal_group_in_tx(tx: &Connection, group_id: &str, execution_id: &str, added_member: bool) -> Result<()> {
    let was_required: bool = tx.query_row(
        "SELECT collection_required != 0 FROM attention_groups WHERE id = ?1",
        [group_id],
        |row| row.get(0),
    )?;
    let reset_boundary = added_member || !was_required;
    tx.execute(
        "UPDATE attention_groups
         SET collection_required = 1,
             collection_execution_id = CASE WHEN ?2 THEN ?3 ELSE collection_execution_id END,
             collection_complete_at = CASE WHEN ?2 THEN NULL ELSE collection_complete_at END
         WHERE id = ?1",
        params![group_id, reset_boundary, execution_id],
    )?;
    Ok(())
}

pub(crate) fn apply_design_question(
    tx: &Connection,
    execution_id: &str,
    payload_json: &str,
    proposal_id: &str,
) -> Result<ApplyDecision> {
    let payload: DesignQuestionProposalPayload =
        serde_json::from_str(payload_json).context("design_question proposal payload_json did not deserialize")?;
    let Some(execution) = query_execution(tx, execution_id)? else {
        return Ok(ApplyDecision::Rejected(format!(
            "execution {execution_id} was not found"
        )));
    };
    let Some(task) = query_task(tx, &execution.work_item_id)? else {
        return Ok(ApplyDecision::Rejected(format!(
            "work item {} was not found",
            execution.work_item_id
        )));
    };
    let Some(project_id) = task.project_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(ApplyDecision::Rejected(
            "design questions can only be asked from a design in a project".into(),
        ));
    };
    let Some(project) = query_project(tx, project_id)? else {
        return Ok(ApplyDecision::Rejected(format!("project {project_id} was not found")));
    };
    let Some(source_task_id) = design_chain_root_task_id(tx, &task.id)? else {
        return Ok(ApplyDecision::Rejected(
            "design questions can only be asked from a design task or a revision of a design".into(),
        ));
    };

    let doc_path = design_doc_path(&project);
    let choice_options = if payload.question_type == "multiple_choice" {
        Some(serde_json::to_string(&payload.choices)?)
    } else {
        None
    };
    let key = crate::attentions::content_key(
        "question",
        Some(&payload.question_type),
        Some(&payload.prompt),
        Some(&payload.heading),
        None,
    );
    let group_id = open_design_group_id(tx, project_id, &source_task_id)?;
    let builder = CreateAttentionInput::builder()
        .kind("question")
        .maybe_group_id(group_id)
        .association_project_id(project_id)
        .source_kind(SOURCE_KIND_DESIGN_DOC)
        .source_task_id(&source_task_id)
        .source_doc_path(&doc_path)
        .question_type(&payload.question_type)
        .prompt_text(&payload.prompt)
        .source_anchor(&payload.heading)
        .rationale(&payload.recommendation)
        .source_proposal_id(proposal_id)
        .maybe_choice_options(choice_options)
        .confidence_source("structured");
    let input = builder.build();
    let Some((group, created)) = crate::attentions::reconcile_attentions_in_tx(tx, vec![input])? else {
        return Ok(ApplyDecision::Applied(ApplyOutcome::default()));
    };
    let attention_id = if let Some(created) = created.first() {
        created.id.clone()
    } else {
        stamp_source_proposal_if_missing(tx, &group.id, &key, proposal_id)?.unwrap_or_default()
    };
    if attention_id.is_empty() {
        return Ok(ApplyDecision::Applied(ApplyOutcome::default()));
    }
    note_proposal_group_in_tx(tx, &group.id, execution_id, !created.is_empty())?;
    Ok(ApplyDecision::Applied(ApplyOutcome {
        applied_ref: Some(attention_id),
        ..Default::default()
    }))
}

fn open_proposal_keys_in_execution(tx: &Connection, execution_id: &str) -> Result<Option<HashSet<String>>> {
    let mut stmt = tx.prepare(
        "SELECT payload_json FROM worker_proposals
         WHERE execution_id = ?1 AND kind = 'design_question'
           AND state IN ('applied', 'proposed')",
    )?;
    let payloads = stmt.query_map([execution_id], |row| row.get::<_, String>(0))?;
    let mut keys = HashSet::new();
    let mut any = false;
    for payload in payloads {
        let payload: DesignQuestionProposalPayload = serde_json::from_str(&payload?)?;
        any = true;
        keys.insert(crate::attentions::content_key(
            "question",
            Some(&payload.question_type),
            Some(&payload.prompt),
            Some(&payload.heading),
            None,
        ));
    }
    Ok(any.then_some(keys))
}

fn json_member_key(member: &boss_protocol::Attention) -> String {
    crate::attentions::content_key(
        "question",
        member.question_type.as_deref(),
        member.prompt_text.as_deref(),
        member.source_anchor.as_deref(),
        None,
    )
}

impl WorkDb {
    /// Withdraw open questions using only positive evidence from this
    /// execution: a successfully read JSON manifest and/or a nonempty
    /// proposal snapshot. Missing/failed reads pass `None` and leave every
    /// member untouched.
    pub fn withdraw_dropped_design_questions(
        &self,
        task_id: &str,
        execution_id: &str,
        manifest: Option<&[CreateAttentionInput]>,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(task) = query_task(&tx, task_id)? else {
            return Ok(());
        };
        let Some(project_id) = task.project_id.as_deref().filter(|id| !id.is_empty()) else {
            return Ok(());
        };
        let Some(source_task_id) = design_chain_root_task_id(&tx, task_id)? else {
            return Ok(());
        };
        let Some(group_id) = open_design_group_id(&tx, project_id, &source_task_id)? else {
            tx.commit()?;
            return Ok(());
        };

        let proposal_keys = open_proposal_keys_in_execution(&tx, execution_id)?;
        let manifest_keys: Option<HashSet<String>> = manifest.map(|inputs| {
            inputs
                .iter()
                .map(|input| {
                    crate::attentions::content_key(
                        "question",
                        input.question_type.as_deref(),
                        input.prompt_text.as_deref(),
                        input.source_anchor.as_deref(),
                        None,
                    )
                })
                .collect()
        });

        for member in crate::attentions::members_in_tx(&tx, &group_id)? {
            if member.answer_state != "open" {
                continue;
            }
            let key = json_member_key(&member);
            let drop = if member.source_proposal_id.is_some() {
                proposal_keys.as_ref().is_some_and(|keys| !keys.contains(&key))
            } else {
                manifest_keys.as_ref().is_some_and(|keys| !keys.contains(&key))
            };
            if drop {
                crate::attentions::set_member_answer_state_in_tx(
                    &tx,
                    &member.id,
                    "withdrawn",
                    None,
                    boss_protocol::LAST_STATUS_ACTOR_ENGINE,
                    Some("dropped from the current design questions"),
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark the collection boundary for groups whose latest proposal came
    /// from `execution_id`. The caller supplies the open design PR.
    pub fn complete_design_question_collection(&self, task_id: &str, execution_id: &str, pr_url: &str) -> Result<bool> {
        if pr_url.trim().is_empty() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(source_task_id) = design_chain_root_task_id(&tx, task_id)? else {
            return Ok(false);
        };
        let changed = tx.execute(
            "UPDATE attention_groups
             SET collection_complete_at = ?3
             WHERE kind = 'question'
               AND source_kind = ?1
               AND source_task_id = ?2
               AND collection_required = 1
               AND collection_execution_id = ?4
               AND collection_complete_at IS NULL
               AND state IN ('open', 'partially_answered')",
            params![SOURCE_KIND_DESIGN_DOC, source_task_id, now_string(), execution_id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// True only for a revision whose chain root is a design and while
    /// `design_question_cards` is on. Callers must check this before any
    /// external PR scan.
    pub fn design_question_revision_scan_allowed(&self, task_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let Some(task) = query_task(&conn, task_id)? else {
            return Ok(false);
        };
        if task.kind != TaskKind::Revision {
            return Ok(false);
        }
        if design_chain_root_task_id(&conn, task_id)?.is_none() {
            return Ok(false);
        }
        crate::placement_switch::enabled(&conn, crate::flags::DESIGN_QUESTION_CARDS.name)
    }

    /// Stable design root for a task, exposed for completion callers.
    /// Design postmortems read the same project doc and keep their own task
    /// id as the source; revisions resolve to the design chain root.
    pub fn design_question_source_task_id(&self, task_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let Some(task) = query_task(&conn, task_id)? else {
            return Ok(None);
        };
        if matches!(task.kind, TaskKind::Design | TaskKind::DesignPostmortem) {
            return Ok(Some(task.id));
        }
        design_chain_root_task_id(&conn, task_id)
    }
}

pub(crate) fn collection_required(tx: &Connection, group_id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT collection_required FROM attention_groups WHERE id = ?1",
        [group_id],
        |row| row.get::<_, i64>(0),
    )? != 0)
}

pub(crate) fn collection_ready(tx: &Connection, group_id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT collection_complete_at IS NOT NULL OR EXISTS (
             SELECT 1 FROM work_executions we
             WHERE we.id = attention_groups.collection_execution_id
               AND we.status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
         )
         FROM attention_groups WHERE id = ?1",
        [group_id],
        |row| row.get::<_, i64>(0),
    )? != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr_state::{FakePrStateChecker, PrOpenState};
    use crate::test_support::{create_test_product, open_db};
    use boss_protocol::{
        CreateExecutionInput, CreateProjectInput, ExecutionKind, ExecutionStatus, ProposalKind, ProposalState,
        TaskStatus, WorkItemPatch, WorkerProposal,
    };

    const PR_URL: &str = "https://github.com/spinyfin/mono/pull/6029";

    fn fixture(db: &WorkDb) -> (Task, String) {
        let product = create_test_product(db);
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Design questions")
                    .build(),
            )
            .unwrap();
        db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
            project_id: project.id.clone(),
            design_doc_path: Some("docs/designs/design-questions.md".into()),
            ..Default::default()
        })
        .unwrap();
        let design = db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|task| task.kind == TaskKind::Design)
            .expect("project seeds a design task");
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR_URL.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&design.id)
                    .kind(ExecutionKind::ProjectDesign)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        (design, execution.id)
    }

    fn submit(
        db: &WorkDb,
        design: &Task,
        execution_id: &str,
        key: &str,
        payload: DesignQuestionProposalPayload,
    ) -> WorkerProposal {
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &design.id,
            kind: ProposalKind::DesignQuestion,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: key,
        })
        .unwrap()
        .unwrap()
        .proposal
    }

    fn yes_no(heading: &str, prompt: &str) -> DesignQuestionProposalPayload {
        DesignQuestionProposalPayload {
            question_type: "yes_no".into(),
            prompt: prompt.into(),
            heading: heading.into(),
            recommendation: format!("Recommend a decision for {heading}."),
            choices: Vec::new(),
        }
    }

    fn group(db: &WorkDb, design: &Task) -> boss_protocol::AttentionGroup {
        let groups = db
            .list_attention_groups(
                &design.product_id,
                design.project_id.as_deref(),
                None,
                Some("question"),
                None,
            )
            .unwrap();
        assert_eq!(groups.len(), 1, "one stable design question group");
        groups.into_iter().next().unwrap()
    }

    fn members(db: &WorkDb, design: &Task) -> Vec<boss_protocol::Attention> {
        db.list_attentions_for_group(&group(db, design).id).unwrap()
    }

    #[test]
    fn each_question_kind_is_stored_on_the_design_group() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        for (key, payload) in [
            ("yes", yes_no("rollout", "Gate behind a flag?")),
            (
                "mc",
                DesignQuestionProposalPayload {
                    question_type: "multiple_choice".into(),
                    prompt: "One table or two?".into(),
                    heading: "data-model".into(),
                    recommendation: "One table.".into(),
                    choices: vec!["one".into(), "two".into()],
                },
            ),
            (
                "prompt",
                DesignQuestionProposalPayload {
                    question_type: "prompt".into(),
                    prompt: "What timeout?".into(),
                    heading: "timeouts".into(),
                    recommendation: "30s.".into(),
                    choices: Vec::new(),
                },
            ),
        ] {
            let proposal = submit(&db, &design, &execution_id, key, payload);
            assert_eq!(proposal.state, ProposalState::Applied);
            assert!(proposal.applied_ref.is_some());
        }
        let members = members(&db, &design);
        assert_eq!(members.len(), 3);
        assert_eq!(members[0].source_anchor.as_deref(), Some("rollout"));
        assert!(
            members
                .iter()
                .any(|member| member.question_type.as_deref() == Some("prompt"))
        );
    }

    #[test]
    fn chore_submission_is_rejected() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = crate::test_support::create_active_chore(&db, &product.id, "Not a design");
        let execution = crate::test_support::create_ready_chore_execution(&db, &chore);
        let proposal = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore,
                kind: ProposalKind::DesignQuestion,
                payload_json: &serde_json::to_string(&yes_no("rollout", "Gate behind a flag?")).unwrap(),
                idempotency_key: "chore-q",
            })
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(proposal.state, ProposalState::Rejected);
        assert!(proposal.decision_reason.unwrap_or_default().contains("design"));
    }

    #[test]
    fn pointer_change_keeps_one_open_group() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        submit(&db, &design, &execution_id, "a", yes_no("rollout", "Use a flag?"));
        let project_id = design.project_id.clone().unwrap();
        db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
            project_id,
            design_doc_path: Some("docs/designs/new-home.md".into()),
            ..Default::default()
        })
        .unwrap();
        submit(&db, &design, &execution_id, "b", yes_no("storage", "Split the table?"));
        let members = members(&db, &design);
        assert_eq!(members.len(), 2);
        assert_eq!(group(&db, &design).source_task_id.as_deref(), Some(design.id.as_str()));
        let first = members
            .iter()
            .find(|member| member.prompt_text.as_deref() == Some("Use a flag?"))
            .unwrap();
        let second = members
            .iter()
            .find(|member| member.prompt_text.as_deref() == Some("Split the table?"))
            .unwrap();
        db.answer_attention(&first.id, Some("yes".into()), false, false)
            .unwrap();
        let group = db
            .answer_attention(&second.id, Some("no".into()), false, false)
            .unwrap();
        assert_eq!(group.state, "partially_answered");
    }

    #[test]
    fn flag_off_still_stores_the_member() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        crate::placement_switch::set(&db, crate::flags::DESIGN_QUESTION_CARDS.name, false).unwrap();
        let proposal = submit(&db, &design, &execution_id, "off", yes_no("rollout", "Use a flag?"));
        assert_eq!(proposal.state, ProposalState::Applied);
        assert_eq!(members(&db, &design).len(), 1);
        assert!(!db.design_question_revision_scan_allowed(&design.id).unwrap());
    }

    #[test]
    fn json_then_propose_uses_the_same_member() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        let project_id = design.project_id.clone().unwrap();
        let doc_path = db.get_project(&project_id).unwrap().design_doc_path.unwrap();
        db.reconcile_attentions(vec![
            CreateAttentionInput::builder()
                .kind("question")
                .association_project_id(&project_id)
                .source_kind("design_doc")
                .source_task_id(&design.id)
                .source_doc_path(&doc_path)
                .question_type("yes_no")
                .prompt_text("Use a flag?")
                .source_anchor("rollout")
                .build(),
        ])
        .unwrap();
        db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
            project_id,
            design_doc_path: Some("docs/designs/moved.md".into()),
            ..Default::default()
        })
        .unwrap();
        submit(&db, &design, &execution_id, "same", yes_no("rollout", "Use a flag?"));
        let members = members(&db, &design);
        assert_eq!(members.len(), 1);
        assert!(members[0].source_proposal_id.is_some());
    }

    #[test]
    fn settled_question_is_not_asked_again() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        submit(&db, &design, &execution_id, "a", yes_no("rollout", "Use a flag?"));
        let member = members(&db, &design).into_iter().next().unwrap();
        db.answer_attention(&member.id, Some("yes".into()), false, false)
            .unwrap();
        assert!(
            db.complete_design_question_collection(&design.id, &execution_id, PR_URL)
                .unwrap()
        );
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let outcomes = db.submit_resolved_question_groups(&checker).unwrap();
        assert_eq!(outcomes.len(), 1);
        let actioned = db
            .list_attention_groups(
                &design.product_id,
                design.project_id.as_deref(),
                None,
                Some("question"),
                Some("actioned"),
            )
            .unwrap();
        assert_eq!(actioned.len(), 1);
        assert_eq!(actioned[0].state, "actioned");

        let project_id = design.project_id.clone().unwrap();
        let doc_path = db.get_project(&project_id).unwrap().design_doc_path.unwrap();
        let before = db
            .list_attention_groups(
                &design.product_id,
                Some(&project_id),
                None,
                Some("question"),
                Some("actioned"),
            )
            .unwrap()
            .len();
        let reconciled = db
            .reconcile_attentions(vec![
                CreateAttentionInput::builder()
                    .kind("question")
                    .association_project_id(&project_id)
                    .source_kind("design_doc")
                    .source_task_id(&design.id)
                    .source_doc_path(&doc_path)
                    .question_type("yes_no")
                    .prompt_text("Use a flag?")
                    .source_anchor("rollout")
                    .build(),
            ])
            .unwrap();
        assert!(reconciled.is_none());
        let after = db
            .list_attention_groups(
                &design.product_id,
                Some(&project_id),
                None,
                Some("question"),
                Some("actioned"),
            )
            .unwrap()
            .len();
        assert_eq!(before, after, "a settled question must not start a new generation");
    }

    #[test]
    fn incremental_answers_wait_for_collection_boundary_and_recover_once() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        submit(&db, &design, &execution_id, "a", yes_no("rollout", "Use a flag?"));
        let first = members(&db, &design).into_iter().next().unwrap();
        db.answer_attention(&first.id, Some("yes".into()), false, false)
            .unwrap();

        let checker = FakePrStateChecker::always(PrOpenState::Open);
        assert!(db.submit_resolved_question_groups(&checker).unwrap().is_empty());
        assert!(
            db.list_tasks(&design.product_id, design.project_id.as_deref(), None, false)
                .unwrap()
                .iter()
                .all(|task| task.kind != TaskKind::Revision)
        );

        submit(&db, &design, &execution_id, "b", yes_no("storage", "Keep the reader?"));
        let second = members(&db, &design)
            .into_iter()
            .find(|member| member.prompt_text.as_deref() == Some("Keep the reader?"))
            .unwrap();
        db.answer_attention(&second.id, Some("no".into()), false, false)
            .unwrap();
        assert!(db.submit_resolved_question_groups(&checker).unwrap().is_empty());

        assert!(
            db.complete_design_question_collection(&design.id, &execution_id, PR_URL)
                .unwrap()
        );
        let outcomes = db.submit_resolved_question_groups(&checker).unwrap();
        assert_eq!(outcomes.len(), 1);
        let produced = outcomes.into_iter().next().unwrap().unwrap();
        assert_eq!(produced.produced_work_item_ids.len(), 1);
        let revision = query_task(&db.connect().unwrap(), &produced.produced_work_item_ids[0])
            .unwrap()
            .unwrap();
        assert_eq!(revision.kind, TaskKind::Revision);
        assert_eq!(revision.parent_task_id.as_deref(), Some(design.id.as_str()));
        assert!(revision.description.contains("Use a flag?"));
        assert!(revision.description.contains("Keep the reader?"));
        let still_review = query_task(&db.connect().unwrap(), &design.id).unwrap().unwrap();
        assert_eq!(still_review.status, TaskStatus::InReview);

        assert!(db.submit_resolved_question_groups(&checker).unwrap().is_empty());
        assert_eq!(
            db.list_tasks(&design.product_id, design.project_id.as_deref(), None, false)
                .unwrap()
                .into_iter()
                .filter(|task| task.kind == TaskKind::Revision)
                .count(),
            1
        );
    }

    #[test]
    fn failed_manifest_read_preserves_members_and_successful_snapshot_withdraws() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        let project_id = design.project_id.clone().unwrap();
        let doc_path = db.get_project(&project_id).unwrap().design_doc_path.unwrap();
        let json_input = |prompt: &str| {
            CreateAttentionInput::builder()
                .kind("question")
                .association_project_id(&project_id)
                .source_kind("design_doc")
                .source_task_id(&design.id)
                .source_doc_path(&doc_path)
                .question_type("yes_no")
                .prompt_text(prompt)
                .source_anchor("rollout")
                .build()
        };
        db.reconcile_attentions(vec![json_input("Keep the JSON reader?"), json_input("Drop me?")])
            .unwrap();
        db.withdraw_dropped_design_questions(&design.id, &execution_id, None)
            .unwrap();
        assert_eq!(members(&db, &design).len(), 2);
        assert!(members(&db, &design).iter().all(|member| member.answer_state == "open"));

        db.withdraw_dropped_design_questions(&design.id, &execution_id, Some(&[json_input("Keep the JSON reader?")]))
            .unwrap();
        let members = members(&db, &design);
        let dropped = members
            .iter()
            .find(|member| member.prompt_text.as_deref() == Some("Drop me?"))
            .unwrap();
        assert_eq!(dropped.answer_state, "withdrawn");
    }

    #[test]
    fn revision_without_a_new_proposal_does_not_withdraw_open_questions() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        submit(&db, &design, &execution_id, "keep", yes_no("rollout", "Use a flag?"));
        let revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&design.id)
                    .description("revise")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let revision_execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.withdraw_dropped_design_questions(&revision.id, &revision_execution.id, None)
            .unwrap();
        assert_eq!(members(&db, &design)[0].answer_state, "open");
    }

    #[test]
    fn design_revision_scan_requires_design_chain_and_flag() {
        let (_dir, db) = open_db();
        let (design, _execution_id) = fixture(&db);
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let design_revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&design.id)
                    .description("design revision")
                    .build(),
                &checker,
            )
            .unwrap();
        assert!(db.design_question_revision_scan_allowed(&design_revision.id).unwrap());
        crate::placement_switch::set(&db, crate::flags::DESIGN_QUESTION_CARDS.name, false).unwrap();
        assert!(!db.design_question_revision_scan_allowed(&design_revision.id).unwrap());
        crate::placement_switch::set(&db, crate::flags::DESIGN_QUESTION_CARDS.name, true).unwrap();

        let chore = crate::test_support::create_active_chore(&db, &design.product_id, "Implementation");
        db.update_work_item(
            &chore,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR_URL.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let implementation_revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&chore)
                    .description("implementation revision")
                    .build(),
                &checker,
            )
            .unwrap();
        assert!(
            !db.design_question_revision_scan_allowed(&implementation_revision.id)
                .unwrap()
        );
        assert!(!db.design_question_revision_scan_allowed(&design.id).unwrap());
    }
}
