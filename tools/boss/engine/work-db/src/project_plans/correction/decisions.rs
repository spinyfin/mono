//! Owner decisions about work a merged correction could not touch.
//!
//! One card per affected task, raised on the design task: it is already done,
//! so no later status change of the correcting work withdraws the card. Only
//! one is open at a time; the rest wait in a queue.

use anyhow::{Context, Result};
use boss_engine_planner_validation::plan_projection::ProjectedEntry;
use boss_protocol::{
    ChoiceDisposition, CreateChoreInput, CreateRevisionInput, CreateTaskInput, CreationTrigger, OperatorAnswerType,
    OperatorChoiceOption, OperatorQuestion, Task, TaskStatus,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{CREATED_VIA_ENGINE_AUTO, live_execution_exists, pr_label};
use crate::add_dependency_edge_in_tx;
use crate::event_publish::PendingEvents;
use crate::project_plans::cards::PlanOwnerCard;
use crate::project_plans::{query_task, raise_plan_owner_card_in_tx};
use crate::work_dependencies::{RELATION_BLOCKS, delete_edge};

const TELL: &str = "Tell the agent";
const REVISE: &str = "Revise the PR";
const FOLLOW_UP: &str = "Add a follow-up";
const NOTHING: &str = "Nothing";

#[derive(Debug, Clone, Default, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct Proposal {
    pub task_id: String,
    #[serde(default)]
    pub dropped: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub depends_on: Option<Vec<String>>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub dropped_prerequisites: Vec<String>,
}

impl Proposal {
    fn for_task(task: &Task) -> Self {
        Self {
            task_id: task.id.clone(),
            ..Self::default()
        }
    }

    pub(super) fn dropped(task: &Task) -> Self {
        Self {
            dropped: true,
            ..Self::for_task(task)
        }
    }

    pub(super) fn changed(task: &Task, entry: &ProjectedEntry) -> Self {
        Self {
            title: Some(entry.name.clone()),
            description: Some(entry.description.clone()),
            ..Self::for_task(task)
        }
    }

    pub(super) fn note(task: &Task, note: String) -> Self {
        Self {
            notes: vec![note],
            ..Self::for_task(task)
        }
    }

    pub(super) fn waits_on_dropped(task: &Task, dropped_task_id: String, note: String) -> Self {
        Self {
            notes: vec![note],
            dropped_prerequisites: vec![dropped_task_id],
            ..Self::for_task(task)
        }
    }

    pub(super) fn merge_dependencies(all: &mut Vec<Self>, task: &Task, depends_on: Vec<String>) {
        match all.iter_mut().find(|proposal| proposal.task_id == task.id) {
            Some(proposal) => proposal.depends_on = Some(depends_on),
            None => all.push(Self {
                depends_on: Some(depends_on),
                ..Self::for_task(task)
            }),
        }
    }

    fn absorb(&mut self, other: Self) {
        self.dropped |= other.dropped;
        self.title = other.title.or(self.title.take());
        self.description = other.description.or(self.description.take());
        self.depends_on = other.depends_on.or(self.depends_on.take());
        self.notes.extend(other.notes);
        self.dropped_prerequisites.extend(other.dropped_prerequisites);
    }
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_plan_correction_decisions (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             design_task_id TEXT NOT NULL,
             task_id TEXT NOT NULL,
             pr_url TEXT NOT NULL,
             proposal_json TEXT NOT NULL,
             question_id TEXT,
             resolved_at TEXT,
             choice TEXT
         );",
    )?;
    Ok(())
}

pub(super) fn queue(tx: &Transaction<'_>, design_task_id: &str, pr_url: &str, proposals: Vec<Proposal>) -> Result<()> {
    let mut merged: Vec<Proposal> = Vec::new();
    for proposal in proposals {
        match merged.iter_mut().find(|other| other.task_id == proposal.task_id) {
            Some(other) => other.absorb(proposal),
            None => merged.push(proposal),
        }
    }
    for proposal in merged {
        tx.execute(
            "INSERT INTO project_plan_correction_decisions (design_task_id, task_id, pr_url, proposal_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                design_task_id,
                proposal.task_id,
                pr_url,
                serde_json::to_string(&proposal)?
            ],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Finished,
    Running,
    OpenPr,
    Parked,
    Waiting,
}

impl State {
    fn of(conn: &Connection, task: &Task) -> Result<Self> {
        Ok(
            if task.status == TaskStatus::Done || task.status == TaskStatus::Archived {
                Self::Finished
            } else if live_execution_exists(conn, &task.id)? {
                Self::Running
            } else if task.pr_url.as_deref().is_some_and(|url| !url.trim().is_empty()) {
                Self::OpenPr
            } else if task.is_parked() {
                Self::Parked
            } else {
                Self::Waiting
            },
        )
    }

    fn label(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Running => "running",
            Self::OpenPr => "has an open pull request",
            Self::Parked => "parked",
            Self::Waiting => "not started, and kept as a person left it",
        }
    }

    fn choices(self) -> &'static [&'static str] {
        match self {
            Self::Running => &[TELL, FOLLOW_UP, NOTHING],
            Self::OpenPr => &[REVISE, FOLLOW_UP, NOTHING],
            Self::Finished | Self::Parked | Self::Waiting => &[FOLLOW_UP, NOTHING],
        }
    }
}

fn prerequisite_names(conn: &Connection, task_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT t.name FROM work_item_dependencies d JOIN tasks t ON t.id = d.prerequisite_id
         WHERE d.dependent_id = ?1 AND d.relation = 'blocks' ORDER BY t.name",
    )?;
    let names = stmt
        .query_map([task_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(names)
}

fn list(names: &[String]) -> String {
    if names.is_empty() {
        "nothing".to_owned()
    } else {
        names.join("; ")
    }
}

/// Current and proposed values, field by field.
fn comparison(conn: &Connection, task: &Task, proposal: &Proposal) -> Result<String> {
    let mut out = String::new();
    if proposal.dropped {
        out.push_str("The corrected plan no longer contains this task.\n");
    }
    let proposed_title = match (&proposal.title, proposal.dropped) {
        (_, true) => "(removed)".to_owned(),
        (Some(title), false) => title.clone(),
        (None, false) => "(unchanged)".to_owned(),
    };
    out.push_str(&format!(
        "Title now: {}\nTitle proposed: {proposed_title}\n",
        task.name.trim()
    ));
    out.push_str(&format!(
        "Description now:\n{}\nDescription proposed:\n{}\n",
        task.description.trim(),
        proposal.description.as_deref().map_or("(unchanged)", str::trim)
    ));
    out.push_str(&format!(
        "Priority now: {}\nPriority proposed: (unchanged)\n",
        task.priority
    ));
    out.push_str(&format!(
        "Waits on now: {}\nWaits on proposed: {}\n",
        list(&prerequisite_names(conn, &task.id)?),
        proposal
            .depends_on
            .as_ref()
            .map_or_else(|| "(unchanged)".to_owned(), |names| list(names))
    ));
    for note in &proposal.notes {
        out.push_str(note);
        out.push('\n');
    }
    Ok(out)
}

fn build_card(conn: &Connection, task: &Task, pr_url: &str, proposal: &Proposal) -> Result<PlanOwnerCard> {
    let state = State::of(conn, task)?;
    let choices = state.choices();
    let dropped_wait = !proposal.dropped_prerequisites.is_empty();
    // The card validator wants one section per button, naming its consequence.
    let effects: String = choices
        .iter()
        .map(|choice| {
            let effect = match *choice {
                TELL => "Sends the running worker a note with the corrected plan.",
                REVISE => "Opens a revision on the existing pull request to match the corrected plan.",
                FOLLOW_UP if dropped_wait => {
                    "Files a new task, not started, for the remaining plan change, \
                     and makes this task wait on it instead of the dropped prerequisite."
                }
                FOLLOW_UP => "Files a new task, not started, for the remaining plan change.",
                _ if dropped_wait => {
                    "Leaves the work as it is. The dropped prerequisite stays held and this task keeps waiting on it."
                }
                _ => "Leaves the work as it is.",
            };
            format!("{choice}:\n{effect}\n")
        })
        .collect();
    let recommended = choices[0];
    let text = format!(
        "A plan correction on {} affects work that was left unchanged. What should happen to it?",
        pr_label(Some(pr_url))
    );
    let explanation = |subject: &str| {
        format!(
            "Context:\n{subject} It is {} and was not changed.\n{effects}Recommendation:\nI recommend {recommended} so the work matches the merged plan.",
            state.label()
        )
    };
    let question = |explanation: String| OperatorQuestion {
        text: text.clone(),
        explanation,
        answer_type: OperatorAnswerType::MultipleChoice {
            choices: choices.iter().map(|label| (*label).to_owned()).collect(),
            options: choices
                .iter()
                .map(|label| OperatorChoiceOption::new(*label, ChoiceDisposition::Resume))
                .collect(),
            scope_deferral: None,
        },
    };
    let frame = question(explanation("One planned task is affected."));
    let quoted = question(format!(
        "{}\nDetails:\n{}",
        explanation(&format!("The plan changes the task \"{}\".", task.name.trim())),
        comparison(conn, task, proposal)?
    ));
    Ok(PlanOwnerCard::framed(quoted, frame))
}

/// Id, task, PR URL, proposal JSON, question id and question status of the
/// oldest unresolved decision.
type OpenDecision = (i64, String, String, String, Option<String>, Option<String>);

/// Raise the next queued card for a design, unless one is already open.
/// A card withdrawn without an answer is queued again; a dismissed one is the
/// owner saying to leave the work alone.
pub(crate) fn raise_next(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    now: &str,
) -> Result<()> {
    loop {
        let row: Option<OpenDecision> = tx
            .query_row(
                "SELECT d.id, d.task_id, d.pr_url, d.proposal_json, d.question_id, q.status
                 FROM project_plan_correction_decisions d
                 LEFT JOIN operator_questions q ON q.id = d.question_id
                 WHERE d.design_task_id = ?1 AND d.resolved_at IS NULL
                 ORDER BY (d.question_id IS NULL), d.id LIMIT 1",
                [design_task_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, task_id, pr_url, json, question_id, status)) = row else {
            return Ok(());
        };
        if question_id.is_some() {
            match status.as_deref() {
                Some("open") => return Ok(()),
                Some("dismissed" | "answered") => {
                    resolve(tx, id, NOTHING, now)?;
                    continue;
                }
                _ => {}
            }
        }
        let Some(task) = query_task(tx, &task_id)?.filter(|task| task.deleted_at.is_none()) else {
            resolve(tx, id, NOTHING, now)?;
            continue;
        };
        let proposal: Proposal = serde_json::from_str(&json)?;
        let card = build_card(tx, &task, &pr_url, &proposal)?;
        let raised = raise_plan_owner_card_in_tx(tx, pending, design_task_id, &card, now)?;
        tx.execute(
            "UPDATE project_plan_correction_decisions SET question_id = ?2 WHERE id = ?1",
            params![id, raised],
        )?;
        return Ok(());
    }
}

/// Designs with a decision still to raise or answer.
pub(super) fn pending_designs(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT design_task_id FROM project_plan_correction_decisions WHERE resolved_at IS NULL")?;
    let ids = stmt.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

fn resolve(tx: &Transaction<'_>, id: i64, choice: &str, now: &str) -> Result<()> {
    tx.execute(
        "UPDATE project_plan_correction_decisions SET resolved_at = ?2, choice = ?3 WHERE id = ?1",
        params![id, now, choice],
    )?;
    Ok(())
}

pub(crate) fn is_open_question(conn: &Connection, question_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_plan_correction_decisions
                       WHERE question_id = ?1 AND resolved_at IS NULL)",
        [question_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// A note for a running worker, delivered after the answer commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrectionAgentNote {
    pub work_item_id: String,
    pub text: String,
}

#[derive(Default)]
pub(crate) struct AnswerEffect {
    pub agent_note: Option<CorrectionAgentNote>,
    pub touched: Vec<String>,
}

/// Do what the chosen option says. Returns `None` for any other question.
pub(crate) fn answer_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    question_id: &str,
    choice: &str,
    now: &str,
) -> Result<Option<AnswerEffect>> {
    let row: Option<(i64, String, String, String, String)> = tx
        .query_row(
            "SELECT id, design_task_id, task_id, pr_url, proposal_json FROM project_plan_correction_decisions
             WHERE question_id = ?1 AND resolved_at IS NULL",
            [question_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    let Some((id, design_task_id, task_id, pr_url, json)) = row else {
        return Ok(None);
    };
    let mut effect = AnswerEffect::default();
    let task = query_task(tx, &task_id)?.context("corrected task disappeared")?;
    let proposal: Proposal = serde_json::from_str(&json)?;
    let brief = format!(
        "The implementation plan was corrected on {pr_url}. Bring this work in line with it.\n\n{}",
        comparison(tx, &task, &proposal)?
    );
    let mut created_follow_up = None;
    match choice {
        TELL if live_execution_exists(tx, &task.id)? => {
            effect.agent_note = Some(CorrectionAgentNote {
                work_item_id: task.id.clone(),
                text: brief,
            });
        }
        REVISE => match revise(tx, &task, &brief) {
            Ok(revision) => effect.touched.push(revision.id),
            // The pull request merged or closed since the card was raised.
            Err(err) => {
                tracing::warn!(?err, task_id = %task.id, "plan correction revision unavailable; filing a follow-up");
                let created = follow_up(tx, &design_task_id, &task, &brief, now)?;
                effect.touched.push(created.id.clone());
                created_follow_up = Some(created.id);
            }
        },
        // A worker that stopped before the answer gets the change as a task.
        TELL | FOLLOW_UP => {
            let created = follow_up(tx, &design_task_id, &task, &brief, now)?;
            effect.touched.push(created.id.clone());
            created_follow_up = Some(created.id);
        }
        _ => {}
    }
    resolve(tx, id, choice, now)?;
    if let Some(follow_up_id) = created_follow_up.as_deref()
        && !proposal.dropped_prerequisites.is_empty()
    {
        add_dependency_edge_in_tx(pending, tx, &task.id, follow_up_id, RELATION_BLOCKS, now)?;
        for dropped_id in &proposal.dropped_prerequisites {
            delete_edge(tx, &task.id, dropped_id, RELATION_BLOCKS)?;
        }
        for dropped_id in &proposal.dropped_prerequisites {
            super::apply::settle_keep_gating_holds_in_tx(
                tx,
                pending,
                now,
                Some(&design_task_id),
                Some(dropped_id),
                Some(&task_id),
            )?;
        }
    }
    raise_next(tx, pending, &design_task_id, now)?;
    Ok(Some(effect))
}

fn revise(tx: &Transaction<'_>, task: &Task, brief: &str) -> Result<Task> {
    let mut root = task.clone();
    while let Some(parent) = root.parent_task_id.clone().filter(|_| root.kind.as_str() == "revision") {
        root = query_task(tx, &parent)?.context("revision parent disappeared")?;
    }
    anyhow::ensure!(
        root.status != TaskStatus::Done && root.status != TaskStatus::Archived,
        "the pull request is no longer open"
    );
    crate::revision_helpers::insert_revision_in_tx(
        tx,
        CreateRevisionInput::builder()
            .parent_task_id(root.id.clone())
            .description(brief)
            .build(),
        &root.id,
        &root,
        "engine",
        None,
        CreationTrigger::DirectRequest {
            actor: "engine".to_owned(),
            created_via: CREATED_VIA_ENGINE_AUTO.to_owned(),
        },
    )
}

fn follow_up(tx: &Transaction<'_>, design_task_id: &str, task: &Task, brief: &str, now: &str) -> Result<Task> {
    let trigger = CreationTrigger::ApprovedDesignPlan {
        design_task_id: design_task_id.to_owned(),
        plan_proposal_id: None,
        approved_by: None,
        approved_at: Some(now.to_owned()),
        design_doc: None,
        planner_run_id: None,
    };
    let name = format!("Apply plan correction: {}", task.name.trim());
    match task.project_id.clone() {
        Some(project_id) => crate::insert_helpers::insert_task_in_tx(
            tx,
            CreateTaskInput::builder()
                .product_id(task.product_id.clone())
                .project_id(project_id)
                .name(name)
                .description(brief)
                .autostart(false)
                .force_duplicate(true)
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            trigger,
        ),
        None => crate::insert_helpers::insert_chore_in_tx(
            tx,
            CreateChoreInput::builder()
                .product_id(task.product_id.clone())
                .name(name)
                .description(brief)
                .autostart(false)
                .force_duplicate(true)
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            trigger,
        ),
    }
}
