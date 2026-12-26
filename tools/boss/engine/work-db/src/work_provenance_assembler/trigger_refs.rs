//! Collects the ids a recorded [`CreationTrigger`] refers to and batch-loads
//! the rows its summary names. Each table is read only when some trigger in
//! the batch points at it.

use std::collections::{HashMap, HashSet};

use boss_protocol::CreationTrigger;
use rusqlite::{Connection, Row};

use crate::Result;
use crate::query_ensure::id_array;
use crate::schema_init::table_exists;

pub(super) struct ProjectRef {
    pub(super) name: String,
    pub(super) product_id: String,
}

pub(super) struct QuestionGroupRef {
    pub(super) short_id: Option<i64>,
    pub(super) item_id: Option<String>,
    pub(super) project_id: Option<String>,
}

pub(super) struct CandidateRef {
    pub(super) name: String,
    pub(super) item_id: Option<String>,
    pub(super) project_id: Option<String>,
}

#[derive(Default)]
pub(super) struct TriggerRefs {
    pub(super) projects: HashMap<String, ProjectRef>,
    pub(super) question_groups: HashMap<String, QuestionGroupRef>,
    pub(super) candidates: HashMap<String, CandidateRef>,
    /// Review-guide series id to the work item whose PR the guide describes.
    pub(super) guide_roots: HashMap<String, String>,
}

/// The review-guide series a comment trigger points at, if it points at one.
pub(super) fn guide_series_id<'a>(
    artifact_kind: Option<&str>,
    artifact_id: Option<&'a str>,
    comment_series_id: Option<&'a str>,
) -> Option<&'a str> {
    match artifact_kind {
        Some("pr_review_guide") => artifact_id.or(comment_series_id),
        None => comment_series_id,
        Some(_) => None,
    }
}

/// Add the ids the other loaders need to their sets, then load the rest.
pub(super) fn load<'a>(
    conn: &Connection,
    triggers: impl Iterator<Item = &'a CreationTrigger>,
    items: &mut HashSet<String>,
    automations: &mut HashSet<String>,
    ideas: &mut HashSet<String>,
    gatekeeper_events: &mut HashSet<String>,
) -> Result<TriggerRefs> {
    use CreationTrigger as T;
    let mut projects = HashSet::new();
    let mut groups = HashSet::new();
    let mut candidates = HashSet::new();
    let mut series = HashSet::new();
    for trigger in triggers {
        match trigger {
            T::ApprovedDesignPlan { design_task_id, .. } | T::StoredDesignPlan { design_task_id, .. } => {
                items.insert(design_task_id.clone());
            }
            T::DesignPlanner { design_task_id, .. } => items.extend(design_task_id.clone()),
            T::ProjectDesignSeed { project_id }
            | T::ProjectPlanRecovery { project_id }
            | T::DesignPostmortem { project_id } => {
                projects.insert(project_id.clone());
            }
            T::PostmortemFollowup { postmortem_task_id, .. } => {
                items.insert(postmortem_task_id.clone());
            }
            T::AutomationRun { automation_id } => {
                automations.insert(automation_id.clone());
            }
            T::WorkerFollowupProposal {
                origin_work_item_id, ..
            } => items.extend(origin_work_item_id.clone()),
            T::AnsweredQuestionGroup { attention_group_id } => {
                groups.insert(attention_group_id.clone());
            }
            T::CoordinatorCandidate { candidate_id } => {
                candidates.insert(candidate_id.clone());
            }
            T::GatekeeperAction { gatekeeper_event_id } => {
                gatekeeper_events.insert(gatekeeper_event_id.clone());
            }
            T::PreservedRevision {
                revision_id,
                chain_root_id,
            } => {
                items.extend([revision_id.clone(), chain_root_id.clone()]);
            }
            T::DeferredScope {
                origin_work_item_id, ..
            }
            | T::PrerequisiteSplit {
                origin_work_item_id, ..
            } => {
                items.insert(origin_work_item_id.clone());
            }
            T::CommentFeedback {
                comment_series_id,
                artifact_kind,
                artifact_id,
            } => {
                if artifact_kind.as_deref() == Some("work_item") {
                    items.extend(artifact_id.clone());
                }
                series.extend(
                    guide_series_id(
                        artifact_kind.as_deref(),
                        artifact_id.as_deref(),
                        comment_series_id.as_deref(),
                    )
                    .map(str::to_owned),
                );
            }
            T::Progression {
                source_work_item_id, ..
            } => {
                items.insert(source_work_item_id.clone());
            }
            T::IdeaGraduation { idea_id } => {
                ideas.insert(idea_id.clone());
            }
            T::DirectRequest { .. }
            | T::MergeConflict { .. }
            | T::CiFailure { .. }
            | T::ReviewFindings { .. }
            | T::ReviewScopeGate { .. }
            | T::StandingMergeRequest { .. }
            | T::FlagCleanup { .. }
            | T::ExternalTrackerImport { .. } => {}
        }
    }

    let mut refs = TriggerRefs {
        question_groups: by_id(
            conn,
            "attention_groups",
            "SELECT id, short_id, COALESCE(source_task_id, association_task_id), association_project_id
             FROM attention_groups WHERE id IN (SELECT value FROM json_each(?1))",
            &groups,
            |row| {
                Ok(QuestionGroupRef {
                    short_id: row.get(1)?,
                    item_id: row.get(2)?,
                    project_id: row.get(3)?,
                })
            },
        )?,
        candidates: by_id(
            conn,
            "candidate_tasks",
            "SELECT c.id, c.name,
                    (SELECT o.work_item_id FROM candidate_origins o
                     WHERE o.candidate_id = c.id ORDER BY o.created_at LIMIT 1),
                    c.project_id
             FROM candidate_tasks c WHERE c.id IN (SELECT value FROM json_each(?1))",
            &candidates,
            |row| {
                Ok(CandidateRef {
                    name: row.get(1)?,
                    item_id: row.get(2)?,
                    project_id: row.get(3)?,
                })
            },
        )?,
        guide_roots: by_id(
            conn,
            "pr_review_guide_source_series",
            "SELECT id, root_task_id FROM pr_review_guide_source_series
             WHERE id IN (SELECT value FROM json_each(?1))",
            &series,
            |row| row.get(1),
        )?,
        projects: HashMap::new(),
    };

    for group in refs.question_groups.values() {
        items.extend(group.item_id.clone());
        projects.extend(group.project_id.clone());
    }
    for candidate in refs.candidates.values() {
        items.extend(candidate.item_id.clone());
        projects.extend(candidate.project_id.clone());
    }
    items.extend(refs.guide_roots.values().cloned());
    refs.projects = by_id(
        conn,
        "projects",
        "SELECT id, name, product_id FROM projects WHERE id IN (SELECT value FROM json_each(?1))",
        &projects,
        |row| {
            Ok(ProjectRef {
                name: row.get(1)?,
                product_id: row.get(2)?,
            })
        },
    )?;
    Ok(refs)
}

/// Run `sql`, whose first column is the id, over `ids` when there are any.
fn by_id<T>(
    conn: &Connection,
    table: &str,
    sql: &str,
    ids: &HashSet<String>,
    map: impl Fn(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<HashMap<String, T>> {
    let mut out = HashMap::new();
    if ids.is_empty() || !table_exists(conn, table)? {
        return Ok(out);
    }
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut stmt = conn.prepare_cached(sql)?;
    for row in stmt.query_map([id_array(&ids)], |row| Ok((row.get::<_, String>(0)?, map(row)?)))? {
        let (id, value) = row?;
        out.insert(id, value);
    }
    Ok(out)
}
