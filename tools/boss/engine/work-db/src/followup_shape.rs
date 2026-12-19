//! Shape normalization and project materialization shared by follow-up triage.
use super::*;
use boss_protocol::{FOLLOWUP_SINGLE_PR_FILE_TARGET, FollowupMemberOverride, FollowupShapeAssessment};

pub(crate) struct NormalizedShape {
    pub summary: String,
    pub pr_count: u32,
    pub work_kind: String,
}

/// Estimates come from the coordinator's source inspection, not keyword matching
/// on untrusted proposal prose. Enforce the resulting container at the write boundary.
pub(crate) fn normalize(
    member: &Attention,
    origin: &Task,
    overrides: &mut FollowupMemberOverride,
    shape: &FollowupShapeAssessment,
) -> Result<NormalizedShape> {
    if shape.estimated_pr_count == 0
        || shape.estimated_file_count == 0
        || !(1..=FOLLOWUP_SINGLE_PR_FILE_TARGET).contains(&shape.single_pr_file_target)
        || shape.rationale.trim().is_empty()
    {
        bail!(
            "Follow-up shape assessment requires positive PR/file estimates, a file target from 1 to {FOLLOWUP_SINGLE_PR_FILE_TARGET}, and source evidence"
        );
    }
    let proposed = overrides
        .work_kind
        .as_deref()
        .or(member.proposed_work_kind.as_deref())
        .unwrap_or(if overrides.project_id.is_some() || origin.project_id.is_some() {
            "task"
        } else {
            "chore"
        });
    if !matches!(proposed, "task" | "chore" | "project") {
        bail!("Follow-up work kind must be task, chore, or project");
    }
    let prs = shape
        .estimated_pr_count
        .max(shape.estimated_file_count.div_ceil(shape.single_pr_file_target));
    let corrected = if prs > 1 {
        "project"
    } else if proposed == "project"
        || (proposed == "task" && overrides.project_id.is_none() && origin.project_id.is_none())
    {
        "chore"
    } else {
        proposed
    };
    let summary = format!(
        "Shape check: estimated {} PR(s), {} changed files, target {} files/PR; {} -> {} (at least {} PR(s)). {}",
        shape.estimated_pr_count,
        shape.estimated_file_count,
        shape.single_pr_file_target,
        member.proposed_work_kind.as_deref().unwrap_or("inherited placement"),
        corrected,
        prs,
        shape.rationale.trim(),
    );
    let changed = corrected != proposed;
    let work_kind = corrected.to_owned();
    if changed {
        overrides.work_kind = Some(work_kind.clone());
    }
    Ok(NormalizedShape {
        summary,
        pr_count: prs,
        work_kind,
    })
}

/// Use the ordinary project factory so a project follow-up has a real design
/// seed, while retaining follow-up attribution and unfinished-source gating.
pub(crate) fn create_project_seed(
    conn: &Connection,
    input: CreateChoreInput,
    actor: &str,
    provenance: Option<&str>,
    trigger: boss_protocol::CreationTrigger,
) -> Result<Task> {
    let project = crate::create_entities::create_project_in_tx(
        conn,
        CreateProjectInput::builder()
            .product_id(&input.product_id)
            .name(&input.name)
            .maybe_description(input.description.clone())
            .autostart(input.autostart)
            .build(),
        input.description.as_deref().unwrap_or(""),
        actor,
        provenance,
        trigger.clone(),
    )?;
    let seed_id: String = conn.query_row(
        "SELECT id FROM tasks WHERE project_id = ?1 AND kind = 'design' AND ordinal = 0",
        [&project.id],
        |row| row.get(0),
    )?;
    conn.execute(
        "UPDATE tasks SET created_via = ?2, origin_task_short_id = ?3, origin_pr_number = ?4, effort_level = COALESCE(?5, effort_level) WHERE id = ?1",
        params![
            seed_id,
            input.created_via,
            input.origin_task_short_id,
            input.origin_pr_number,
            input.effort_level.map(|effort| effort.to_string())
        ],
    )?;
    // The seed is the work item the follow-up accept returns, so it records the
    // follow-up rather than the generic "design seed for this project".
    crate::creation_triggers::replace_in_tx(conn, &seed_id, &trigger)?;
    for prerequisite in input.depends_on {
        crate::dep_helpers::insert_validated_dependency_edge(conn, &seed_id, &prerequisite, "blocks", &now_string())?;
    }
    let mut task = query_task(conn, &seed_id)?.context("Missing follow-up project design seed")?;
    crate::work_provenance::attach_single(conn, &mut task, "finalize_creation");
    Ok(task)
}
