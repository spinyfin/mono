//! Latest validated project plan for a design task and its background
//! coordinator editorial review lifecycle.
//!
//! The indexed, replaceable current plan for a design task and its durable
//! proposal envelope are written in the same submission transaction. When the
//! background coordinator is active, each valid submission also enqueues an
//! editorial review turn (`GatekeeperTriggerKind::ProjectPlanReview`) whose
//! verdict and findings are recorded directly alongside the stored plan.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::*;

mod cards;
mod convergence;
mod keep_approved;
pub(crate) mod merge_signoff;
mod owner_decision;
pub(crate) mod repositories;
mod review_rounds;
mod submission_gate;

use self::cards::{
    DisclosuresCard, PlanOwnerCard, RoundLimit, build_merged_design_plan_question, build_recovered_escalation_question,
    build_stalled_review_question, stopped_at_round_limit,
};
pub use self::merge_signoff::DesignPlanMergePreflight;
pub(crate) use self::merge_signoff::{
    MERGE_SIGNOFF_MIGRATION_ID, attach_signoff, finalize_merge_approved_design_plan_in_tx, migrate_merge_signoff,
    project_plan_merge_approval_enabled,
};
use crate::event_publish::PendingEvents;
use crate::gatekeeper_guard::{ACTOR, refuse};
use crate::review_retry::{MAX_REVIEW_ATTEMPTS, QUESTION_KIND_WORKER, insert_open_yes_no_question, retry_allowed};
use boss_protocol::{
    DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS, GatekeeperActionKind, GatekeeperEvent, GatekeeperEventState,
    GatekeeperOutcome, GatekeeperRefusal, GatekeeperResolution, GatekeeperTriggerKind, OperatorAnswerType,
    OperatorQuestion, ProjectPlan, ProjectPlanEditorialReview, ProjectPlanExistingTask, ProjectPlanMergeApproval,
    ProjectPlanMergeDisclosures, ProjectPlanProposalPayload, ProjectPlanRecord, ProjectPlanReviewRound,
    ProjectPlanReviewStatus, ProjectPlanReviewVerdict, ProjectPlanValidationContext,
};

pub(super) const REVIEW_SERIES_WORK_ITEM_MIGRATION_ID: &str = "20261229_1800_project_plan_review_series_work_item";
pub(crate) const PROJECT_PLAN_REVIEW_DELIVERY_METADATA_KEY: &str = "project_plan_review_delivery";
pub(crate) const PROJECT_PLAN_HUMAN_REVISION_REVIEW_ROUNDS_METADATA_KEY: &str =
    review_rounds::PROJECT_PLAN_HUMAN_REVISION_REVIEW_ROUNDS_METADATA_KEY;

pub(crate) use self::owner_decision::{
    PlanCardAnswer, bound_pr_owes_a_run, enabled as design_plan_answer_restart_enabled, has_live_revision_writer,
};

pub(crate) fn project_plan_review_delivery_enabled(conn: &Connection) -> Result<bool> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [PROJECT_PLAN_REVIEW_DELIVERY_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match raw.as_deref() {
        Some("false" | "0" | "off") => false,
        Some(_) | None => true,
    })
}

pub(crate) const PROJECT_PLAN_VALUE_REVIEW_METADATA_KEY: &str = "project_plan_value_review";
pub(crate) const PROJECT_PLAN_SCOPE_REVIEW_METADATA_KEY: &str = "project_plan_scope_review";
pub(crate) const PROJECT_PLAN_UNREQUESTED_SCOPE_REVIEW_METADATA_KEY: &str = "project_plan_unrequested_scope_review";

pub use boss_plan_review::guidance::*;

/// Create the current-plan projection. `proposal_id` intentionally has no FK:
/// the apply pipeline runs before it inserts the corresponding
/// `worker_proposals` row in the same transaction, and the transaction itself
/// is the integrity boundary.
pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_plan_proposals (
             design_task_id TEXT PRIMARY KEY NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             proposal_id TEXT NOT NULL,
             submitted_execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
             pr_url TEXT,
             pr_head_sha TEXT,
             plan_json TEXT NOT NULL,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS project_plan_proposals_pr_head_idx
             ON project_plan_proposals(pr_url, pr_head_sha);",
    )?;
    Ok(())
}

/// Add durable editorial review tracking columns to `project_plan_proposals`
/// and index active `project_plan_review` gatekeeper events.
pub(super) fn migrate_editorial_review(conn: &Connection) -> Result<()> {
    migrate(conn)?;
    let columns = [
        ("review_status", "review_status TEXT NOT NULL DEFAULT 'pending'"),
        ("review_round", "review_round INTEGER NOT NULL DEFAULT 0"),
        ("review_event_id", "review_event_id TEXT"),
        ("review_verdict", "review_verdict TEXT"),
        (
            "review_findings_json",
            "review_findings_json TEXT NOT NULL DEFAULT '[]'",
        ),
        ("review_summary", "review_summary TEXT"),
        ("reviewed_at", "reviewed_at TEXT"),
        ("reviewed_by", "reviewed_by TEXT"),
        ("escalation_question_id", "escalation_question_id TEXT"),
        ("review_history_json", "review_history_json TEXT NOT NULL DEFAULT '[]'"),
    ];
    for (name, ddl) in columns {
        if !crate::schema_init::table_has_column(conn, "project_plan_proposals", name)? {
            conn.execute_batch(&format!("ALTER TABLE project_plan_proposals ADD COLUMN {ddl}"))?;
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS gatekeeper_project_plan_review_active
             ON gatekeeper_events(state) WHERE trigger_kind = 'project_plan_review';",
    )?;
    Ok(())
}

/// Bound automatic editorial-review retries. Without this, a plan whose
/// coordinator review keeps timing out is re-enqueued by every sweep forever:
/// `review_event_id` is cleared on passthrough, the plan stays `pending`, and
/// the round cap never advances.
pub(super) fn migrate_review_attempts(conn: &Connection) -> Result<()> {
    migrate_editorial_review(conn)?;
    let columns = [
        ("review_attempts", "review_attempts INTEGER NOT NULL DEFAULT 0"),
        ("review_last_attempt_at", "review_last_attempt_at TEXT"),
    ];
    for (name, ddl) in columns {
        if !crate::schema_init::table_has_column(conn, "project_plan_proposals", name)? {
            conn.execute_batch(&format!("ALTER TABLE project_plan_proposals ADD COLUMN {ddl}"))?;
        }
    }
    Ok(())
}

/// Persist which work item opened the current editorial-review series, and
/// every work item that has opened a series on this design, so an unchanged
/// resubmission can rebind `submitted_execution_id` without spending that
/// revision's fresh round count, and a later person-requested revision that
/// already opened a series continues the count.
pub(super) fn migrate_review_series_work_item(conn: &Connection) -> Result<()> {
    migrate_review_attempts(conn)?;
    if !crate::schema_init::table_has_column(conn, "project_plan_proposals", "review_series_work_item_id")? {
        conn.execute_batch(
            "ALTER TABLE project_plan_proposals ADD COLUMN review_series_work_item_id TEXT
             REFERENCES tasks(id) ON DELETE SET NULL",
        )?;
    }
    if !crate::schema_init::table_has_column(conn, "project_plan_proposals", "review_series_opener_ids")? {
        conn.execute_batch(
            "ALTER TABLE project_plan_proposals ADD COLUMN review_series_opener_ids TEXT NOT NULL DEFAULT '[]'",
        )?;
    }
    conn.execute_batch(
        "UPDATE project_plan_proposals
         SET review_series_work_item_id = (
             SELECT we.work_item_id FROM work_executions we
             WHERE we.id = project_plan_proposals.submitted_execution_id
         )
         WHERE review_series_work_item_id IS NULL
           AND review_status IN ('pending', 'changes_requested');
         UPDATE project_plan_proposals
         SET review_series_opener_ids = json_array(review_series_work_item_id)
         WHERE review_series_work_item_id IS NOT NULL
           AND (review_series_opener_ids IS NULL OR review_series_opener_ids = '[]')",
    )?;
    Ok(())
}

/// A successful design cannot finish until its implementation plan is accepted.
#[derive(Debug)]
pub struct ProjectPlanMissing(pub String);

impl std::fmt::Display for ProjectPlanMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProjectPlanMissing {}

pub(super) fn require_complete(conn: &Connection, execution_id: &str) -> Result<()> {
    if let Some(reason) = refuse_completion_without_plan(conn, execution_id, boss_protocol::RunDoneOutcome::Delivered)?
    {
        return Err(ProjectPlanMissing(reason).into());
    }
    Ok(())
}

/// Refuse successful design completion until a validated plan is stored.
/// Revisions share their parent design's plan; postmortems and other work
/// have no implementation-plan requirement. Failed/waiting runs remain free
/// to report their actual outcome without manufacturing a plan.
pub(super) fn refuse_completion_without_plan(
    conn: &Connection,
    execution_id: &str,
    outcome: boss_protocol::RunDoneOutcome,
) -> Result<Option<String>> {
    if !matches!(
        outcome,
        boss_protocol::RunDoneOutcome::Delivered | boss_protocol::RunDoneOutcome::NoChangesNeeded
    ) {
        return Ok(None);
    }
    let missing: bool = conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM work_executions we
             JOIN tasks owner ON owner.id = we.work_item_id
             JOIN tasks design ON design.id = CASE
                 WHEN owner.kind = 'revision' THEN owner.parent_task_id ELSE owner.id END
             WHERE we.id = ?1 AND design.kind = 'design'
             AND we.kind IN ('project_design', 'revision_implementation')
             AND NOT EXISTS (SELECT 1 FROM project_plan_proposals plan
                             WHERE plan.design_task_id = design.id)
         )",
        [execution_id],
        |row| row.get(0),
    )?;
    Ok(missing.then(|| {
        format!(
            "Design completion requires a stored project plan. Run `{boss} propose project-plan --file <plan.json>`, \
         fix any validation errors, then render the same JSON with \
         `{boss} propose project-plan --file <plan.json> --render-markdown <breakdown.md>` and use that \
         output as the design document's final implementation breakdown. Publish the document and retry completion.",
            boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION
        )
    }))
}

/// Resolve a design execution or a revision of a design task.
pub(super) fn validation_context_for_execution(
    conn: &Connection,
    execution_id: &str,
) -> Result<ProjectPlanValidationContext> {
    let row = conn
        .query_row(
            "SELECT t.id, t.kind, t.project_id, t.pr_url, t.pr_head_sha
             FROM work_executions we
             JOIN tasks owner ON owner.id = we.work_item_id
             JOIN tasks t ON t.id = CASE WHEN owner.kind = 'revision' THEN owner.parent_task_id ELSE owner.id END
             WHERE we.id = ?1",
            [execution_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((design_task_id, kind, project_id, pr_url, pr_head_sha)) = row else {
        anyhow::bail!("execution `{execution_id}` is not attached to a design task");
    };
    if kind != boss_protocol::TaskKind::Design.as_str() {
        anyhow::bail!("project-plan proposals require a design task execution, got `{kind}`");
    }
    let Some(project_id) = project_id else {
        anyhow::bail!("design task `{design_task_id}` is not attached to a project");
    };

    let existing_tasks = existing_tasks_for_project(conn, &project_id)?;

    Ok(ProjectPlanValidationContext {
        design_task_id,
        pr_url: non_blank(pr_url),
        pr_head_sha: non_blank(pr_head_sha),
        existing_tasks,
    })
}

sql_table_mapper! {
    const PROJECT_PLAN_EXISTING_TASK_COLUMNS columns;
    fn map_project_plan_existing_task -> ProjectPlanExistingTask { id, name }
    else { prerequisite_task_ids: Vec::new() }
}

fn existing_tasks_for_project(conn: &Connection, project_id: &str) -> Result<Vec<ProjectPlanExistingTask>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {PROJECT_PLAN_EXISTING_TASK_COLUMNS} FROM tasks
         WHERE project_id = ?1 AND deleted_at IS NULL
         ORDER BY ordinal, created_at, id"
    ))?;
    let mut existing_tasks = stmt
        .query_map([project_id], map_project_plan_existing_task)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let existing_ids: std::collections::HashSet<&str> = existing_tasks.iter().map(|task| task.id.as_str()).collect();
    let mut prerequisites: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    let mut stmt = conn.prepare(
        "WITH RECURSIVE reachable(dependent_id, prerequisite_id) AS (
             SELECT t.id, d.prerequisite_id FROM tasks t
             JOIN work_item_dependencies d ON d.dependent_id = t.id
             WHERE t.project_id = ?1 AND t.deleted_at IS NULL AND d.relation = 'blocks'
             UNION
             SELECT r.dependent_id, d.prerequisite_id FROM reachable r
             JOIN work_item_dependencies d ON d.dependent_id = r.prerequisite_id
             WHERE d.relation = 'blocks'
         ) SELECT dependent_id, prerequisite_id FROM reachable",
    )?;
    let rows = stmt.query_map([project_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (dependent, prerequisite) = row?;
        if existing_ids.contains(prerequisite.as_str()) {
            prerequisites.entry(dependent).or_default().push(prerequisite);
        }
    }
    for task in &mut existing_tasks {
        if let Some(task_prerequisites) = prerequisites.remove(&task.id) {
            task.prerequisite_task_ids = task_prerequisites;
        }
    }
    Ok(existing_tasks)
}

fn non_blank(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn map_project_plan_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectPlanRecord> {
    let plan_json: String = row.get(4)?;
    let plan = serde_json::from_str(&plan_json)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err)))?;
    let status_raw: String = row.get(8)?;
    let status: ProjectPlanReviewStatus = status_raw
        .parse()
        .map_err(|err: String| rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, err.into()))?;
    let round_raw: i64 = row.get(9)?;
    let verdict = row
        .get::<_, Option<String>>(11)?
        .map(|raw| {
            raw.parse::<ProjectPlanReviewVerdict>().map_err(|err: String| {
                rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Text, err.into())
            })
        })
        .transpose()?;
    let findings_json: String = row.get(12)?;
    let findings: Vec<String> = serde_json::from_str(&findings_json)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(12, rusqlite::types::Type::Text, Box::new(err)))?;
    let history_json: String = row.get(17)?;
    let history: Vec<ProjectPlanReviewRound> = serde_json::from_str(&history_json)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(err)))?;
    let merge_disclosures = row
        .get::<_, Option<String>>(18)?
        .map(|raw| {
            serde_json::from_str::<ProjectPlanMergeDisclosures>(&raw).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(18, rusqlite::types::Type::Text, Box::new(err))
            })
        })
        .transpose()?;
    let merge_approval = row
        .get::<_, Option<String>>(19)?
        .map(|raw| {
            serde_json::from_str::<ProjectPlanMergeApproval>(&raw).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(19, rusqlite::types::Type::Text, Box::new(err))
            })
        })
        .transpose()?;
    let review = ProjectPlanEditorialReview {
        status,
        round: u32::try_from(round_raw.max(0)).unwrap_or(u32::MAX),
        verdict,
        findings,
        summary: row.get(13)?,
        reviewed_at: row.get(14)?,
        reviewed_by: row.get(15)?,
        review_event_id: row.get(10)?,
        escalation_question_id: row.get(16)?,
        merge_disclosures,
        merge_approval,
        history,
    };
    Ok(ProjectPlanRecord {
        design_task_id: row.get(0)?,
        submitted_execution_id: row.get(1)?,
        pr_url: row.get(2)?,
        pr_head_sha: row.get(3)?,
        plan,
        review,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

const SELECT_PROJECT_PLAN: &str = "SELECT design_task_id, submitted_execution_id, pr_url,
        pr_head_sha, plan_json, created_at, updated_at, proposal_id,
        review_status, review_round, review_event_id, review_verdict,
        review_findings_json, review_summary, reviewed_at, reviewed_by,
        escalation_question_id, review_history_json,
        merge_disclosures_json, merge_approval_json
     FROM project_plan_proposals";

fn load_project_plan_in_tx(conn: &Connection, design_task_id: &str) -> Result<Option<ProjectPlanRecord>> {
    let sql = format!("{SELECT_PROJECT_PLAN} WHERE design_task_id = ?1");
    conn.query_row(&sql, [design_task_id], map_project_plan_record)
        .optional()
        .map_err(Into::into)
}

pub(super) fn active_project_plan_review_event_in_tx(
    conn: &Connection,
    design_task_id: &str,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT id
         FROM gatekeeper_events
         WHERE work_item_id = ?1
           AND trigger_kind = 'project_plan_review'
           AND state IN ('queued', 'evaluating')
         ORDER BY created_at DESC, id DESC
         LIMIT 1",
        [design_task_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn format_project_plan_decision_reason(stored: &ProjectPlanRecord, prefix_note: Option<&str>) -> String {
    let entries = stored.plan.entries.len();
    let edges = stored.plan.edges.len();
    let max_rounds = DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS;
    let round = stored.review.round;
    let summary_clause = stored
        .review
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" — {s}"))
        .unwrap_or_default();
    let findings_clause = if stored.review.findings.is_empty() {
        String::new()
    } else {
        format!("; findings: {}", stored.review.findings.join(" | "))
    };
    let note_clause = prefix_note.map(|n| format!("; {n}")).unwrap_or_default();
    let status_clause = match stored.review.status {
        ProjectPlanReviewStatus::Approved => format!(
            "; editorial review approved (round {}/{max_rounds}){summary_clause}; you may proceed with declaring delivery",
            round.max(1)
        ),
        ProjectPlanReviewStatus::AwaitingMergeApproval => format!(
            "; editorial review cleared plan for owner size/scope signoff via Merge in Review (round {}/{max_rounds}){summary_clause}; you may proceed with declaring delivery",
            round.max(1)
        ),
        ProjectPlanReviewStatus::ChangesRequested => {
            if round == 0 {
                format!(
                    "; editorial review returned findings for revision (round budget reset to 0/{max_rounds}){summary_clause}{findings_clause}; revise and resubmit via boss propose project-plan"
                )
            } else {
                format!(
                    "; editorial review requested changes (round {round}/{max_rounds}){summary_clause}{findings_clause}; revise and resubmit via boss propose project-plan"
                )
            }
        }
        ProjectPlanReviewStatus::Escalated => format!(
            "; editorial review escalated for owner decision (round {}/{max_rounds}){summary_clause}{findings_clause}; wait for owner decision before declaring delivery or resubmitting",
            round.max(1)
        ),
        ProjectPlanReviewStatus::Pending => match stored.review.review_event_id.as_deref() {
            Some(event_id) => format!(
                "; queued background coordinator editorial review (round {}/{max_rounds}, event {event_id})",
                round.max(1)
            ),
            None => format!(
                "; pending background coordinator editorial review (round {}/{max_rounds})",
                round.max(1)
            ),
        },
    };
    format!("stored project plan ({entries} entries, {edges} edges){note_clause}{status_clause}")
}

fn sync_project_plan_proposal_decision_reason_in_tx(tx: &Connection, design_task_id: &str) -> Result<()> {
    if !project_plan_review_delivery_enabled(tx)? {
        return Ok(());
    }
    let proposal_id: Option<String> = tx
        .query_row(
            "SELECT proposal_id FROM project_plan_proposals WHERE design_task_id = ?1",
            [design_task_id],
            |row| row.get(0),
        )
        .optional()?;
    let (Some(proposal_id), Some(stored)) = (proposal_id, load_project_plan_in_tx(tx, design_task_id)?) else {
        return Ok(());
    };
    let decision_reason = format_project_plan_decision_reason(&stored, None);
    tx.execute(
        "UPDATE worker_proposals
         SET decision_reason = ?2
         WHERE id = ?1 AND kind = 'project_plan'",
        params![proposal_id, decision_reason],
    )?;
    Ok(())
}

#[derive(bon::Builder)]
struct ReviewEventInput<'a> {
    design_task_id: &'a str,
    proposal_id: &'a str,
    execution_id: &'a str,
    plan: &'a ProjectPlan,
    review_round: u32,
    max_rounds: u32,
    history: &'a [ProjectPlanReviewRound],
    #[builder(default)]
    review_series: u32,
    series_note: Option<&'a str>,
}

fn build_review_event_payload(conn: &Connection, input: &ReviewEventInput<'_>) -> Result<String> {
    let task = query_task(conn, input.design_task_id)?.context("design task missing for project plan review")?;
    let project = task
        .project_id
        .as_deref()
        .and_then(|project_id| query_project(conn, project_id).ok().flatten());
    let product_repo = conn
        .query_row(
            "SELECT repo_remote_url FROM products WHERE id = ?1",
            [&task.product_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let pr_head_sha = conn
        .query_row(
            "SELECT pr_head_sha FROM tasks WHERE id = ?1",
            [input.design_task_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let mut payload = serde_json::json!({
        "design_task_id": input.design_task_id,
        "project_id": task.project_id,
        "project_name": project.as_ref().map(|p| &p.name),
        "project_description": project.as_ref().map(|p| &p.description),
        "project_goal": project.as_ref().map(|p| &p.goal),
        "design_doc_path": project.as_ref().and_then(|p| p.design_doc_path.as_deref()),
        "repo_remote_url": product_repo,
        "proposal_id": input.proposal_id,
        "submitted_execution_id": input.execution_id,
        "pr_url": task.pr_url,
        "pr_head_sha": pr_head_sha,
        "review_round": input.review_round,
        "max_rounds": input.max_rounds,
        "review_series": input.review_series.max(1),
        "plan": input.plan,
        "rendered_markdown": input.plan.render_markdown(),
        "prior_rounds": if convergence::enabled(conn)? {
            convergence::history_with_sizes(conn, input.history)?
        } else {
            input.history.to_vec()
        },
        "current_plan_size": boss_plan_review::plan_size(input.plan),
    });
    if let Some(note) = input.series_note {
        payload["review_series_note"] = serde_json::Value::String(note.to_owned());
    }
    Ok(payload.to_string())
}

fn enqueue_review_event_in_tx(tx: &Transaction<'_>, input: &ReviewEventInput<'_>, now: &str) -> Result<Option<String>> {
    if crate::bg_coordinator::unavailable(tx)? {
        return Ok(None);
    }
    let Some(task) = query_task(tx, input.design_task_id)?.filter(|task| task.deleted_at.is_none()) else {
        return Ok(None);
    };
    let active_other: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM gatekeeper_events
             WHERE work_item_id = ?1 AND state IN ('queued', 'evaluating')
         )",
        [input.design_task_id],
        |row| row.get(0),
    )?;
    if active_other {
        return Ok(None);
    }
    let payload = build_review_event_payload(tx, input)?;
    let event = GatekeeperEvent::builder()
        .id(next_id("gk"))
        .work_item_id(input.design_task_id)
        .product_id(&task.product_id)
        .execution_id(input.execution_id)
        .proposal_id(input.proposal_id)
        .trigger_kind(GatekeeperTriggerKind::ProjectPlanReview)
        .original_payload_json(payload)
        .task_snapshot_updated_at(&task.updated_at)
        .task_description_sha256(crate::gatekeeper::task_description_sha256(&task.description))
        .state(GatekeeperEventState::Queued)
        .created_at(now)
        .build();
    crate::gatekeeper::insert_gatekeeper_event_row(tx, &event)?;
    tx.execute(
        "UPDATE project_plan_proposals SET review_event_id = ?2 WHERE design_task_id = ?1",
        params![input.design_task_id, event.id],
    )?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET review_attempts = review_attempts + 1,
             review_last_attempt_at = ?2
         WHERE design_task_id = ?1",
        params![input.design_task_id, now],
    )?;
    Ok(Some(event.id))
}

/// Insert an owner decision card that is not tied to a gatekeeper event.
/// Used by the engine sweeps that raise a plan card after a merge or after
/// repeated review timeouts, when no specific event owns the card.
fn insert_plan_escalation_question_in_tx(
    tx: &Connection,
    work_item_id: &str,
    question: &OperatorQuestion,
    now: &str,
) -> Result<String> {
    let id = next_id("oq");
    tx.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, question_json, status, created_at, gatekeeper_event_id, question_kind)
         VALUES (?1, ?2, ?3, 'open', ?4, NULL, ?5)",
        params![
            id,
            work_item_id,
            serde_json::to_string(question)?,
            now,
            QUESTION_KIND_WORKER
        ],
    )?;
    Ok(id)
}

/// Raise (or reuse) an owner decision card for a stored plan. Returns
/// `Ok(None)` when another worker card is already open on the target; the
/// caller must then leave the plan untouched so the in-flight card keeps
/// ownership of the item.
fn raise_plan_owner_card_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    target_work_item_id: &str,
    card: &PlanOwnerCard,
    now: &str,
) -> Result<Option<String>> {
    if crate::gatekeeper::has_open_worker_card(tx, target_work_item_id)? {
        return Ok(None);
    }
    card.validate().map_err(anyhow::Error::msg)?;
    let card = &card.question;
    let question_id = insert_plan_escalation_question_in_tx(tx, target_work_item_id, card, now)?;
    let target_is_closed = query_task(tx, target_work_item_id)?
        .is_some_and(|task| matches!(task.status, TaskStatus::Done | TaskStatus::Archived));
    if !target_is_closed {
        crate::gatekeeper_resolution::publish_card(tx, target_work_item_id, &card.text, now)?;
    }
    stage_task_board_change(pending, tx, target_work_item_id)?;
    Ok(Some(question_id))
}

/// Pick the work item that should own a plan escalation card. A submitting
/// revision may have been archived by the parent PR's merge; in that case the
/// design task is the only durable place the owner can act on the plan.
fn plan_escalation_target_in_tx(tx: &Connection, stored: &ProjectPlanRecord) -> Result<String> {
    let submitting = submitting_work_item_id_in_tx(tx, stored)?;
    let usable = query_task(tx, &submitting)?.is_some_and(|task| {
        task.deleted_at.is_none() && !matches!(task.status, TaskStatus::Done | TaskStatus::Archived)
    });
    Ok(if usable {
        submitting
    } else {
        stored.design_task_id.clone()
    })
}

/// Append a review-history entry and mark the stored plan escalated to the
/// supplied owner question (or `None` when another worker card currently owns
/// the target and the sweep will raise the card once that card closes). Used
/// by the merge-driven route-forward, the retry-cap escalation, and sweep
/// recovery.
fn mark_plan_escalated_in_tx(
    tx: &Connection,
    stored: &ProjectPlanRecord,
    question_id: Option<&str>,
    summary: &str,
    now: &str,
) -> Result<()> {
    let mut history = stored.review.history.clone();
    history.push(
        ProjectPlanReviewRound::builder()
            .round(stored.review.round.max(1))
            .verdict(ProjectPlanReviewVerdict::Escalate)
            .findings(stored.review.findings.clone())
            .summary(summary)
            .reviewed_at(now)
            .reviewed_by(ACTOR)
            .escalated(true)
            .maybe_series(Some(review_rounds::review_series_of_history(&stored.review.history)))
            .build(),
    );
    let history_json = serde_json::to_string(&history)?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET review_status = 'escalated',
             review_verdict = 'escalate',
             review_summary = ?2,
             reviewed_at = ?3,
             reviewed_by = ?4,
             escalation_question_id = ?5,
             review_event_id = NULL,
             review_history_json = ?6,
             updated_at = ?3
         WHERE design_task_id = ?1",
        params![stored.design_task_id, summary, now, ACTOR, question_id, history_json],
    )?;
    sync_project_plan_proposal_decision_reason_in_tx(tx, &stored.design_task_id)?;
    Ok(())
}

fn reattach_plan_escalation_question_in_tx(
    tx: &Connection,
    design_task_id: &str,
    question_id: &str,
    now: &str,
) -> Result<()> {
    tx.execute(
        "UPDATE project_plan_proposals
         SET escalation_question_id = ?2,
             updated_at = ?3
         WHERE design_task_id = ?1 AND review_status = 'escalated'",
        params![design_task_id, question_id, now],
    )?;
    Ok(())
}

fn supersede_active_plan_reviews_after_merge_in_tx(tx: &Connection, design_task_id: &str, now: &str) -> Result<()> {
    tx.execute(
        "UPDATE gatekeeper_events
         SET state = 'resolved',
             disposition = 'superseded_by_newer_event',
             decision_summary = 'superseded by owner decision after design PR merged',
             resolved_at = ?2
         WHERE work_item_id = ?1
           AND trigger_kind = 'project_plan_review'
           AND state IN ('queued', 'evaluating')",
        params![design_task_id, now],
    )?;
    Ok(())
}

fn escalated_plan_has_live_owner_card(tx: &Connection, stored: &ProjectPlanRecord) -> Result<bool> {
    let Some(question_id) = stored.review.escalation_question_id.as_deref() else {
        return Ok(false);
    };
    is_open_plan_escalation_question(tx, question_id)
}

/// Re-raise an owner card for an escalated plan whose previous card was
/// withdrawn (status edit, delete, or parent-close archival) without an
/// answer, or whose card was queued behind another open worker card. Also
/// recovers `changes_requested` plans on already-closed (`done`/`archived`)
/// designs unless the owner explicitly answered No on the merged-design card.
/// Called from the editorial-review catch-up sweep so no plan is stranded
/// without a worker or an open owner decision.
fn recover_stranded_escalated_plans_in_tx(tx: &Connection, pending: &mut PendingEvents, now: &str) -> Result<()> {
    if !project_plan_merge_approval_enabled(tx)? {
        merge_signoff::rollback_in_flight_merge_signoffs_in_tx(tx, pending, now)?;
    }
    let design_task_ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT p.design_task_id
             FROM project_plan_proposals p
             JOIN tasks t ON t.id = p.design_task_id
             LEFT JOIN operator_questions q ON q.id = p.escalation_question_id
             WHERE t.deleted_at IS NULL
               AND (
                   (p.review_status = 'escalated'
                    AND (
                        p.escalation_question_id IS NULL
                        OR q.id IS NULL
                        OR q.status NOT IN ('open', 'answered')
                    ))
                   OR (p.review_status IN ('changes_requested', 'awaiting_merge_approval')
                       AND t.status IN ('done', 'archived')
                       AND NOT EXISTS (
                           SELECT 1 FROM operator_questions aq
                           WHERE aq.work_item_id = p.design_task_id
                             AND aq.status = 'answered'
                             AND aq.answered_at IS NOT NULL
                             AND p.reviewed_at IS NOT NULL
                             AND CAST(aq.answered_at AS INTEGER) >= CAST(p.reviewed_at AS INTEGER)
                       ))
               )
             ORDER BY p.updated_at, p.design_task_id",
        )?;
        stmt.query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for design_task_id in design_task_ids {
        let Some(stored) = load_project_plan_in_tx(tx, &design_task_id)? else {
            continue;
        };
        let Some(design) = query_task(tx, &design_task_id)?.filter(|task| task.deleted_at.is_none()) else {
            continue;
        };
        let design_is_closed = matches!(design.status, TaskStatus::Done | TaskStatus::Archived);
        match stored.review.status {
            ProjectPlanReviewStatus::Escalated => {
                if escalated_plan_has_live_owner_card(tx, &stored)? {
                    continue;
                }
            }
            ProjectPlanReviewStatus::ChangesRequested | ProjectPlanReviewStatus::AwaitingMergeApproval
                if design_is_closed => {}
            _ => continue,
        }
        let target = if design_is_closed {
            design_task_id.clone()
        } else {
            plan_escalation_target_in_tx(tx, &stored)?
        };
        let card = if let Some(disclosures) = stored.review.merge_disclosures.as_ref() {
            DisclosuresCard::from_stored(&design.name, &stored, disclosures, design_is_closed).card()
        } else if let Some(card) = convergence::recovered_card(tx, &stored, design_is_closed)? {
            card
        } else if stopped_at_round_limit(&stored.review) {
            RoundLimit::from_stored(&design.name, &stored, design_is_closed).card()
        } else if design_is_closed {
            build_merged_design_plan_question(&design.name).into()
        } else {
            build_recovered_escalation_question(&design.name).into()
        };
        let Some(question_id) = raise_plan_owner_card_in_tx(tx, pending, &target, &card, now)? else {
            continue;
        };
        if stored.review.status == ProjectPlanReviewStatus::Escalated {
            reattach_plan_escalation_question_in_tx(tx, &design_task_id, &question_id, now)?;
        } else {
            tx.execute(
                "UPDATE project_plan_proposals SET merge_approval_json = NULL WHERE design_task_id = ?1",
                [&design_task_id],
            )?;
            let summary = "Design PR is closed with an unapproved stored plan; escalated for an owner decision.";
            mark_plan_escalated_in_tx(tx, &stored, Some(&question_id), summary, now)?;
        }
        if target != design_task_id {
            stage_task_board_change(pending, tx, &design_task_id)?;
        }
    }
    Ok(())
}

/// Ensure a design that just merged with an unapproved stored plan has a
/// route forward. The merge poller cannot probe a worker after the PR is
/// merged and `block_pending_revisions_on_parent_close` retires any revision
/// that could have revised the plan, so raise the same owner decision card
/// the round-cap path raises. The card is status-neutral for the now-`done`
/// design; approval later re-triggers deterministic population.
///
/// An already-escalated plan whose card was withdrawn by that parent-close
/// archival (or by the design itself moving to `done`) is treated as having
/// no card: the stale `escalation_question_id` is not enough to skip.
/// When another worker card is already open on the design, active reviews are
/// still superseded and the plan is marked `escalated` with no card so the
/// catch-up sweep raises the merged-design card as soon as the blocking card
/// closes.
pub(crate) fn ensure_merged_design_plan_route_forward_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    background_coordinator_enabled: bool,
    now: &str,
) -> Result<()> {
    let Some(task) = query_task(tx, design_task_id)? else {
        return Ok(());
    };
    if task.kind != TaskKind::Design || task.deleted_at.is_some() {
        return Ok(());
    }
    let Some(stored) = load_project_plan_in_tx(tx, design_task_id)? else {
        return Ok(());
    };
    if !project_plan_requires_editorial_approval_in_tx(tx, &stored, background_coordinator_enabled)? {
        return Ok(());
    }
    if stored.review.status == ProjectPlanReviewStatus::Escalated && escalated_plan_has_live_owner_card(tx, &stored)? {
        return Ok(());
    }
    // The coordinator must not resolve a review against a merged design's
    // unapproved plan; route forward through the owner decision card instead.
    supersede_active_plan_reviews_after_merge_in_tx(tx, design_task_id, now)?;
    let card = if let Some(disclosures) = stored.review.merge_disclosures.as_ref() {
        DisclosuresCard::from_stored(&task.name, &stored, disclosures, true).card()
    } else if let Some(card) = convergence::recovered_card(tx, &stored, true)? {
        card
    } else if stopped_at_round_limit(&stored.review) {
        RoundLimit::from_stored(&task.name, &stored, true).card()
    } else {
        build_merged_design_plan_question(&task.name).into()
    };
    let question_id = raise_plan_owner_card_in_tx(tx, pending, design_task_id, &card, now)?;
    if stored.review.status == ProjectPlanReviewStatus::Escalated {
        if let Some(question_id) = question_id.as_deref() {
            reattach_plan_escalation_question_in_tx(tx, design_task_id, question_id, now)?;
        }
    } else {
        tx.execute(
            "UPDATE project_plan_proposals SET merge_approval_json = NULL WHERE design_task_id = ?1",
            [design_task_id],
        )?;
        let summary = if stored.review.merge_disclosures.is_some() {
            "Design PR merged without recorded Merge approval for its plan size/scope disclosures."
        } else {
            "Design PR merged while the stored plan was still awaiting editorial approval."
        };
        mark_plan_escalated_in_tx(tx, &stored, question_id.as_deref(), summary, now)?;
    }
    stage_task_board_change(pending, tx, design_task_id)?;
    Ok(())
}

/// Retry-cap escalation for a plan whose coordinator reviews keep timing
/// out. Always transitions the plan out of `pending` to `escalated` so
/// coordinator turns stop looping; when another worker card is already open
/// on the target, `escalation_question_id` stays `None` and the catch-up
/// sweep raises the card once the blocking card closes.
fn escalate_stalled_project_plan_review_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    attempts: i64,
    now: &str,
) -> Result<bool> {
    let Some(stored) = load_project_plan_in_tx(tx, design_task_id)? else {
        return Ok(false);
    };
    if stored.review.status != ProjectPlanReviewStatus::Pending {
        return Ok(false);
    }
    let design = query_task(tx, design_task_id)?;
    let design_is_closed = design
        .as_ref()
        .is_some_and(|task| matches!(task.status, TaskStatus::Done | TaskStatus::Archived));
    let design_name = design.map(|task| task.name).unwrap_or_else(|| "this design".to_owned());
    let target = if design_is_closed {
        design_task_id.to_owned()
    } else {
        plan_escalation_target_in_tx(tx, &stored)?
    };
    let card = build_stalled_review_question(&design_name, attempts, design_is_closed).into();
    let question_id = raise_plan_owner_card_in_tx(tx, pending, &target, &card, now)?;
    let summary =
        format!("Background coordinator editorial review failed {attempts} times; automatic retries stopped.");
    mark_plan_escalated_in_tx(tx, &stored, question_id.as_deref(), &summary, now)?;
    if target != design_task_id {
        stage_task_board_change(pending, tx, design_task_id)?;
    }
    Ok(question_id.is_some())
}

fn last_project_plan_review_resolved_at(tx: &Connection, design_task_id: &str) -> Result<Option<i64>> {
    let resolved: Option<i64> = tx
        .query_row(
            "SELECT MAX(CAST(resolved_at AS INTEGER)) FROM gatekeeper_events
             WHERE work_item_id = ?1
               AND trigger_kind = 'project_plan_review'
               AND state IN ('passthrough', 'resolved')",
            [design_task_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(resolved)
}

/// On owner Yes (or a No handled without queueing a design run) with no live
/// run, restore the item from its PR state rather than queueing a worker that
/// could submit a replacement plan and override the owner's decision.
fn restore_plan_approval_from_pr_state_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    target_work_item_id: &str,
    approved: bool,
    actor: &str,
    now: &str,
) -> Result<()> {
    let Some(task) = query_task(tx, target_work_item_id)? else {
        return Ok(());
    };
    if task.deleted_at.is_some() || matches!(task.status, TaskStatus::Done | TaskStatus::Archived) {
        return Ok(());
    }
    let held_by_card =
        task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("awaiting_operator_answer");
    if !held_by_card {
        return Ok(());
    }
    let root_id = crate::chain_helpers::chain_root(tx, &task.id)?;
    let root = query_task(tx, &root_id)?;
    let pr_url = task
        .pr_url
        .clone()
        .filter(|url| !url.trim().is_empty())
        .or_else(|| root.and_then(|root| root.pr_url).filter(|url| !url.trim().is_empty()));
    let merged = crate::merge_evidence::read_current(tx, &task.id)?.is_some();
    let (status, no_pr_state) = if merged {
        ("done", false)
    } else if pr_url.is_some() {
        ("in_review", false)
    } else {
        // No PR state to restore: leave the item visible in backlog without
        // autostarting a worker.
        ("todo", true)
    };
    let completed_at_sql = if status == "done" {
        ", completed_at = COALESCE(completed_at, ?4)"
    } else {
        ""
    };
    let autostart_sql = if no_pr_state { ", autostart = 0" } else { "" };
    let sql = format!(
        "UPDATE tasks
         SET status = ?2,
             blocked_reason = NULL,
             blocked_detail = NULL,
             blocked_attempt_id = NULL,
             updated_at = ?3,
             last_status_actor = ?5
             {completed_at_sql}
             {autostart_sql}
         WHERE id = ?1 AND status NOT IN ('done', 'archived')"
    );
    let basis = if approved {
        "project_plan_escalation_owner_approved_restore"
    } else {
        "project_plan_escalation_owner_rejected_restore"
    };
    crate::task_status_audit::execute(
        tx,
        basis,
        actor,
        &sql,
        params![target_work_item_id, status, now, now, actor],
    )?;
    stage_task_board_change(pending, tx, target_work_item_id)?;
    Ok(())
}

/// Snapshot of an open escalated project-plan card, used by the RPC answer
/// handler to notify a still-live worker or trigger population once the owner
/// answers.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct OpenProjectPlanEscalation {
    pub design_task_id: String,
    pub work_item_id: String,
    pub submitted_execution_id: String,
    pub findings: Vec<String>,
    pub summary: Option<String>,
    pub simpler_direction: Option<String>,
}

/// Owner decision mapped from an answer to an escalated project-plan card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectPlanEscalationDecision {
    Approve,
    SendBack,
    UseSimplerApproach(String),
}

impl OpenProjectPlanEscalation {
    pub fn decision_for_answer(&self, answer: &boss_protocol::OperatorAnswer) -> Option<ProjectPlanEscalationDecision> {
        match answer {
            boss_protocol::OperatorAnswer::YesNo { value: true } => Some(ProjectPlanEscalationDecision::Approve),
            boss_protocol::OperatorAnswer::YesNo { value: false } => Some(ProjectPlanEscalationDecision::SendBack),
            boss_protocol::OperatorAnswer::MultipleChoice { value } if value == boss_plan_review::APPROVE => {
                Some(ProjectPlanEscalationDecision::Approve)
            }
            boss_protocol::OperatorAnswer::MultipleChoice { value } if value == boss_plan_review::SEND_BACK => {
                Some(ProjectPlanEscalationDecision::SendBack)
            }
            boss_protocol::OperatorAnswer::MultipleChoice { value } if value == boss_plan_review::SIMPLIFY => self
                .simpler_direction
                .clone()
                .map(ProjectPlanEscalationDecision::UseSimplerApproach),
            _ => None,
        }
    }
}

fn submitting_work_item_id_in_tx(tx: &Connection, stored: &ProjectPlanRecord) -> Result<String> {
    let owner: Option<String> = tx
        .query_row(
            "SELECT work_item_id FROM work_executions WHERE id = ?1",
            [&stored.submitted_execution_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(owner.unwrap_or_else(|| stored.design_task_id.clone()))
}

fn has_active_review_event_in_tx(tx: &Connection, design_task_id: &str) -> Result<bool> {
    tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM gatekeeper_events
             WHERE work_item_id = ?1
               AND trigger_kind = 'project_plan_review'
               AND state IN ('queued', 'evaluating')
         )",
        [design_task_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Shared rollout policy for editorial approval across submission, completion,
/// and materialisation:
/// - When `background_coordinator_enabled` is `false`, editorial approval is
///   never required (`false`) for any status so turning the kill switch off
///   immediately restores completion and deterministic materialisation with no
///   database edit.
/// - `Approved`: already satisfied (`false`).
/// - `ChangesRequested` / `Escalated`: editorial review already produced
///   findings or an open owner decision (`true`).
/// - `Pending`: requires approval when an active (`queued`/`evaluating`)
///   review event exists, OR for any non-completed design, OR for a completed
///   design that already entered editorial review; pre-existing/flag-off rows
///   on already-completed designs (`done`/`archived` with `round == 0`, no
///   event, no verdict, no history) do not require approval.
pub(crate) fn project_plan_requires_editorial_approval_in_tx(
    tx: &Connection,
    stored: &ProjectPlanRecord,
    background_coordinator_enabled: bool,
) -> Result<bool> {
    if !background_coordinator_enabled {
        return Ok(false);
    }
    match stored.review.status {
        ProjectPlanReviewStatus::Approved => Ok(false),
        ProjectPlanReviewStatus::AwaitingMergeApproval
        | ProjectPlanReviewStatus::ChangesRequested
        | ProjectPlanReviewStatus::Escalated => Ok(true),
        ProjectPlanReviewStatus::Pending => {
            if has_active_review_event_in_tx(tx, &stored.design_task_id)? {
                return Ok(true);
            }
            let design_completed: bool = tx
                .query_row(
                    "SELECT status IN ('done', 'archived') FROM tasks WHERE id = ?1",
                    [&stored.design_task_id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(false);
            let never_entered_review = stored.review.round == 0
                && stored.review.review_event_id.is_none()
                && stored.review.verdict.is_none()
                && stored.review.history.is_empty();
            Ok(!(design_completed && never_entered_review))
        }
    }
}

/// Row shape selected by [`WorkDb::enqueue_project_plan_reviews`]: design
/// task, proposal, submitting execution, plan JSON, round, history JSON,
/// recorded attempts, and the last attempt timestamp.
type PendingPlanReviewRow = (String, String, String, String, i64, String, i64, Option<String>);

impl WorkDb {
    /// Snapshot the runtime completion gate for this database handle's operation.
    /// Clones share storage, but retain their own gate setting.
    pub fn with_design_plan_completion_gate(mut self, enabled: bool) -> Self {
        self.design_plan_completion_gate = enabled;
        self
    }

    /// Read-only admission check; terminal writes repeat it transactionally.
    pub fn require_project_plan_for_completion(&self, execution_id: &str) -> Result<()> {
        if self.design_plan_completion_gate {
            let conn = self.connect()?;
            require_complete(&conn, execution_id)?;
        }
        Ok(())
    }

    /// Whether `stored` must be approved by editorial review before it may
    /// complete or materialise under the current `background_coordinator` flag.
    pub fn project_plan_requires_editorial_approval(
        &self,
        stored: &ProjectPlanRecord,
        background_coordinator_enabled: bool,
    ) -> Result<bool> {
        let conn = self.connect()?;
        project_plan_requires_editorial_approval_in_tx(&conn, stored, background_coordinator_enabled)
    }

    /// Return a human-readable refusal reason if `execution_id` belongs to a
    /// design task (or design revision) whose stored project plan still
    /// requires editorial approval.
    pub fn unapproved_project_plan_blocker_for_execution(
        &self,
        execution_id: &str,
        background_coordinator_enabled: bool,
    ) -> Result<Option<String>> {
        let conn = self.connect()?;
        refuse_unapproved_design_delivery_in_tx(&conn, execution_id, background_coordinator_enabled)
    }

    /// Return a human-readable wait reason if `execution_id` is a run that
    /// will receive the pending project-plan decision (the submitting
    /// execution, or another live run on the submitting work item) and that
    /// plan is waiting on editorial review or an owner decision (`pending`,
    /// `escalated`, or `awaiting_merge_approval` with Merge plan signoff
    /// turned off). Revisions that did not submit the plan return `Ok(None)`.
    pub fn awaiting_project_plan_decision_for_execution(
        &self,
        execution_id: &str,
        background_coordinator_enabled: bool,
    ) -> Result<Option<String>> {
        let conn = self.connect()?;
        awaiting_project_plan_decision_in_tx(&conn, execution_id, background_coordinator_enabled)
    }

    /// Look up an open escalated project-plan card by question id or owning
    /// work item id, if one exists.
    pub fn open_project_plan_escalation_for_target(&self, id: &str) -> Result<Option<OpenProjectPlanEscalation>> {
        let conn = self.connect()?;
        open_project_plan_escalation_for_target_in_tx(&conn, id)
    }

    /// When editorial review returns findings and no live worker can take
    /// probes, record the findings on the owning work item and return it to
    /// `todo` (`autostart = 1`) so a worker is re-dispatched to revise and
    /// resubmit.
    pub fn requeue_work_item_for_project_plan_findings(
        &self,
        work_item_id: &str,
        summary: &str,
        findings: &[String],
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(task) = query_task(&tx, work_item_id)?.filter(|task| task.deleted_at.is_none()) else {
            tx.commit()?;
            return Ok(false);
        };
        if matches!(task.status, TaskStatus::Done | TaskStatus::Archived) {
            tx.commit()?;
            return Ok(false);
        }
        let now = now_string();
        let bullets = findings
            .iter()
            .map(|finding| format!("- {finding}"))
            .collect::<Vec<_>>()
            .join("\n");
        let summary_trimmed = summary.trim();
        let note = if !bullets.is_empty() {
            format!(
                "\n\nEditorial review findings returned:\n{bullets}\nRevise the implementation plan and resubmit via `boss propose project-plan`."
            )
        } else if !summary_trimmed.is_empty() {
            format!(
                "\n\nEditorial review feedback returned:\n{summary_trimmed}\nRevise the implementation plan and resubmit via `boss propose project-plan`."
            )
        } else {
            "\n\nEditorial review requested changes. Revise the implementation plan and resubmit via `boss propose project-plan`."
                .to_owned()
        };
        tx.execute(
            "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1",
            params![work_item_id, note, now],
        )?;
        let blocked_by_other = task.status == TaskStatus::Blocked
            || task.blocked_reason.is_some()
            || crate::gatekeeper::has_open_worker_card(&tx, work_item_id)?
            || !deps::gating_prereqs_for(&tx, work_item_id)?.is_empty();
        let requeued = if blocked_by_other {
            false
        } else {
            crate::task_status_audit::execute(
                &tx,
                "project_plan_review_findings_requeue",
                ACTOR,
                "UPDATE tasks
                 SET status = 'todo',
                     blocked_reason = NULL,
                     blocked_detail = NULL,
                     autostart = 1,
                     updated_at = ?2,
                     last_status_actor = ?3
                 WHERE id = ?1
                   AND status NOT IN ('done', 'archived', 'blocked')
                   AND blocked_reason IS NULL",
                params![work_item_id, now, ACTOR],
            )? > 0
        };
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(requeued)
    }

    /// Fallback when an escalation answer left the owning work item `active`
    /// for an execution whose pane is no longer live: move it to `todo` with
    /// `autostart = 1` so the scheduler cleanly re-dispatches.
    pub fn requeue_active_work_item_after_project_plan_escalation(&self, work_item_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let changed = crate::task_status_audit::execute(
            &tx,
            "project_plan_escalation_requeue_no_live_run",
            "engine",
            "UPDATE tasks
             SET status = 'todo',
                 blocked_reason = NULL,
                 blocked_detail = NULL,
                 autostart = 1,
                 updated_at = ?2,
                 last_status_actor = 'engine'
             WHERE id = ?1 AND status = 'active' AND deleted_at IS NULL",
            params![work_item_id, now],
        )?;
        let mut pending = PendingEvents::new();
        if changed > 0 {
            stage_task_board_change(&mut pending, &tx, work_item_id)?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(changed > 0)
    }

    /// Latest valid project plan stored for `design_task_id`, if any.
    pub fn project_plan_for_design_task(&self, design_task_id: &str) -> Result<Option<ProjectPlanRecord>> {
        let conn = self.connect()?;
        load_project_plan_in_tx(&conn, design_task_id)
    }

    /// Latest valid project plan for the project's design task.
    pub fn project_plan_for_project(&self, project_id: &str) -> Result<Option<ProjectPlanRecord>> {
        let sql = format!(
            "{SELECT_PROJECT_PLAN}
             WHERE design_task_id IN (
                 SELECT id FROM tasks
                 WHERE project_id = ?1 AND kind = 'design' AND deleted_at IS NULL
             )
             ORDER BY updated_at DESC, design_task_id DESC
             LIMIT 1"
        );
        self.query_opt(&sql, [project_id], map_project_plan_record)
    }

    /// Engine-derived context used when validating a new project plan.
    pub fn project_plan_validation_context(&self, execution_id: &str) -> Result<ProjectPlanValidationContext> {
        let conn = self.connect()?;
        validation_context_for_execution(&conn, execution_id)
    }

    /// Sweep catch-up: enqueue `project_plan_review` events for pending stored
    /// plans that do not currently have an active gatekeeper event (for
    /// example when the background coordinator was restarting or an earlier
    /// evaluation timed out / failed open). Also re-raises owner cards for
    /// escalated plans whose previous card was withdrawn without an answer.
    pub fn enqueue_project_plan_reviews(&self) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let now = now_string();
        recover_stranded_escalated_plans_in_tx(&tx, &mut pending, &now)?;
        merge_signoff::reconcile_stale_head_merge_signoffs_in_tx(&tx, &mut pending, &now)?;
        if crate::bg_coordinator::unavailable(&tx)? {
            commit_and_publish(tx, pending, &self.event_bus)?;
            return Ok(Vec::new());
        }
        let pending_rows: Vec<PendingPlanReviewRow> = {
            let mut stmt = tx.prepare(
                "SELECT p.design_task_id, p.proposal_id, p.submitted_execution_id,
                        p.plan_json, p.review_round, p.review_history_json,
                        COALESCE(p.review_attempts, 0), p.review_last_attempt_at
                 FROM project_plan_proposals p
                 JOIN tasks t ON t.id = p.design_task_id
                 WHERE p.review_status = 'pending'
                   AND t.deleted_at IS NULL
                   AND (t.status NOT IN ('done', 'archived') OR p.review_round > 0)
                   AND NOT EXISTS (
                       SELECT 1 FROM gatekeeper_events e
                       WHERE e.work_item_id = p.design_task_id
                         AND e.state IN ('queued', 'evaluating')
                   )
                 ORDER BY p.updated_at, p.design_task_id",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let now_epoch = now.parse::<i64>().unwrap_or(0);
        let mut enqueued = Vec::new();
        for (
            design_task_id,
            proposal_id,
            execution_id,
            plan_json,
            round_raw,
            history_json,
            attempts_raw,
            last_attempt_at,
        ) in pending_rows
        {
            let attempts = attempts_raw.max(0);
            if attempts >= MAX_REVIEW_ATTEMPTS {
                escalate_stalled_project_plan_review_in_tx(&tx, &mut pending, &design_task_id, attempts, &now)?;
                continue;
            }
            let last_attempt = if attempts == 0 {
                None
            } else {
                last_project_plan_review_resolved_at(&tx, &design_task_id)?
                    .or_else(|| last_attempt_at.as_deref().and_then(|value| value.parse::<i64>().ok()))
            };
            if !retry_allowed(attempts, last_attempt, now_epoch) {
                continue;
            }
            let plan: ProjectPlan = serde_json::from_str(&plan_json)?;
            let history: Vec<ProjectPlanReviewRound> = serde_json::from_str(&history_json)?;
            let round = u32::try_from(round_raw.max(1)).unwrap_or(1);
            if round_raw == 0 {
                tx.execute(
                    "UPDATE project_plan_proposals SET review_round = ?2 WHERE design_task_id = ?1",
                    params![design_task_id, i64::from(round)],
                )?;
            }
            let series = review_rounds::review_series_for_round(&history, round);
            let input = ReviewEventInput::builder()
                .design_task_id(&design_task_id)
                .proposal_id(&proposal_id)
                .execution_id(&execution_id)
                .plan(&plan)
                .review_round(round)
                .max_rounds(DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS)
                .history(&history)
                .review_series(series)
                .maybe_series_note(review_rounds::review_series_note(series, false))
                .build();
            if let Some(event_id) = enqueue_review_event_in_tx(&tx, &input, &now)? {
                sync_project_plan_proposal_decision_reason_in_tx(&tx, &design_task_id)?;
                enqueued.push(event_id);
            }
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(enqueued)
    }

    /// Mirror `project_plan_review_delivery` into the transactional read model.
    /// Missing metadata defaults to `true` (matching the default-on kill switch).
    pub fn set_project_plan_review_delivery(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![PROJECT_PLAN_REVIEW_DELIVERY_METADATA_KEY, enabled.to_string()],
        )?;
        Ok(())
    }

    /// Read the mirrored `project_plan_review_delivery` kill switch from the
    /// transactional read model (defaults to `true` when absent).
    pub fn project_plan_review_delivery_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        project_plan_review_delivery_enabled(&conn)
    }

    /// Mirror `project_plan_human_revision_review_rounds` into metadata.
    pub fn set_project_plan_human_revision_review_rounds(&self, enabled: bool) -> Result<()> {
        self.set_metadata(
            PROJECT_PLAN_HUMAN_REVISION_REVIEW_ROUNDS_METADATA_KEY,
            &enabled.to_string(),
        )
    }

    /// Read the mirrored `project_plan_human_revision_review_rounds` kill switch
    /// (defaults to `true` when absent).
    pub fn project_plan_human_revision_review_rounds_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        review_rounds::human_revision_review_rounds_enabled(&conn)
    }

    /// Mirror the `project_plan_keep_approved_entries` kill switch into metadata.
    pub fn set_project_plan_keep_approved_entries(&self, enabled: bool) -> Result<()> {
        self.set_metadata(
            keep_approved::PROJECT_PLAN_KEEP_APPROVED_ENTRIES_METADATA_KEY,
            &enabled.to_string(),
        )
    }

    /// Read the mirrored `project_plan_keep_approved_entries` kill switch
    /// (defaults to `true` when absent).
    pub fn project_plan_keep_approved_entries_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        keep_approved::keep_approved_entries_enabled(&conn)
    }

    /// Mirror the `project_plan_value_review` kill switch into metadata.
    pub fn set_project_plan_value_review(&self, enabled: bool) -> Result<()> {
        self.set_metadata(PROJECT_PLAN_VALUE_REVIEW_METADATA_KEY, &enabled.to_string())
    }

    /// Read the mirrored `project_plan_value_review` kill switch (defaults to
    /// `true` when absent).
    pub fn project_plan_value_review_enabled(&self) -> Result<bool> {
        let raw = self.get_metadata(PROJECT_PLAN_VALUE_REVIEW_METADATA_KEY)?;
        Ok(!matches!(raw.as_deref(), Some("false" | "0" | "off")))
    }

    /// Mirror the `project_plan_scope_review` kill switch into metadata.
    pub fn set_project_plan_scope_review(&self, enabled: bool) -> Result<()> {
        self.set_metadata(PROJECT_PLAN_SCOPE_REVIEW_METADATA_KEY, &enabled.to_string())
    }

    /// Read the mirrored `project_plan_scope_review` kill switch (defaults to
    /// `true` when absent).
    pub fn project_plan_scope_review_enabled(&self) -> Result<bool> {
        let raw = self.get_metadata(PROJECT_PLAN_SCOPE_REVIEW_METADATA_KEY)?;
        Ok(!matches!(raw.as_deref(), Some("false" | "0" | "off")))
    }

    /// Mirror the `project_plan_unrequested_scope_review` kill switch into
    /// metadata.
    pub fn set_project_plan_unrequested_scope_review(&self, enabled: bool) -> Result<()> {
        self.set_metadata(PROJECT_PLAN_UNREQUESTED_SCOPE_REVIEW_METADATA_KEY, &enabled.to_string())
    }

    /// Read the mirrored `project_plan_unrequested_scope_review` kill switch
    /// (defaults to `true` when absent).
    pub fn project_plan_unrequested_scope_review_enabled(&self) -> Result<bool> {
        let raw = self.get_metadata(PROJECT_PLAN_UNREQUESTED_SCOPE_REVIEW_METADATA_KEY)?;
        Ok(!matches!(raw.as_deref(), Some("false" | "0" | "off")))
    }

    /// Existing non-deleted tasks in `project_id` with their transitive
    /// `blocks` prerequisites within the project, used when validating and
    /// materialising a stored project plan at merge or operator plan time.
    pub fn project_plan_existing_tasks(&self, project_id: &str) -> Result<Vec<ProjectPlanExistingTask>> {
        let conn = self.connect()?;
        existing_tasks_for_project(&conn, project_id)
    }

    /// The design task's current PR binding. Stored-plan consumption uses
    /// this rather than the submission-time envelope so a plan submitted for
    /// a different PR can be rejected before any tasks are materialised.
    pub fn project_plan_design_task_pr_binding(
        &self,
        design_task_id: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT pr_url, pr_head_sha FROM tasks WHERE id = ?1",
            [design_task_id],
            |row| {
                Ok((
                    non_blank(row.get::<_, Option<String>>(0)?),
                    non_blank(row.get::<_, Option<String>>(1)?),
                ))
            },
        )
        .map_err(Into::into)
    }
}

/// Whether `question_id` is an open owner-decision card for an escalated
/// project plan. Such cards stay answerable even when their work item is
/// already `done`/`archived`: a merged design must still be able to approve
/// its stored plan.
pub(crate) fn is_open_plan_escalation_question(tx: &Connection, question_id: &str) -> Result<bool> {
    tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM project_plan_proposals p
             JOIN operator_questions q ON q.id = p.escalation_question_id
             WHERE q.id = ?1
               AND q.status = 'open'
               AND p.review_status = 'escalated'
         )",
        [question_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Close an escalated plan's owner card without recording an answer. Used when
/// a distinct person-requested revision submits a changed plan.
fn withdraw_escalation_card_as_superseded_in_tx(tx: &Connection, question_id: &str) -> Result<()> {
    let work_item_id: Option<String> = tx
        .query_row(
            "SELECT work_item_id FROM operator_questions WHERE id = ?1",
            [question_id],
            |row| row.get(0),
        )
        .optional()?;
    tx.execute(
        "UPDATE operator_questions
         SET status = 'withdrawn', withdrawn_reason = 'superseded_by_newer_plan'
         WHERE id = ?1 AND status IN ('open', 'pending_gatekeeper')",
        [question_id],
    )?;
    if let Some(work_item_id) = work_item_id {
        tx.execute(
            "UPDATE operator_question_links
             SET status = 'withdrawn', withdrawn_reason = 'superseded_by_newer_plan'
             WHERE (work_item_id = ?1 OR canonical_question_id = ?2) AND status = 'open'",
            params![work_item_id, question_id],
        )?;
    }
    Ok(())
}

/// Apply a valid project-plan proposal inside the submission transaction.
/// Re-runs the authoritative validator against current DB state so a direct
/// storage-layer caller cannot persist a plan the worker-facing path would
/// reject.
pub(super) fn apply_project_plan(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &str,
    proposal_id: &str,
    now: &str,
    flags: super::proposals::ProposalApplyFlags,
) -> Result<proposal_apply::ApplyDecision> {
    let payload: ProjectPlanProposalPayload = match serde_json::from_str(payload_json) {
        Ok(payload) => payload,
        Err(err) => {
            return Ok(proposal_apply::ApplyDecision::Rejected(format!(
                "invalid stored project plan: {err}"
            )));
        }
    };
    if payload.submitted_execution_id != execution_id {
        return Ok(proposal_apply::ApplyDecision::Rejected(format!(
            "project plan was prepared for execution `{}`, not `{execution_id}`",
            payload.submitted_execution_id
        )));
    }
    let mut context = validation_context_for_execution(tx, execution_id)?;
    let gated = flags.background_coordinator && flags.project_plan_submission_gate;
    // The engine fills the payload head from the live PR when it can; the task
    // column only catches up with a push on the next merge-poller pass.
    if gated && let Some(head) = payload.pr_head_sha.as_ref() {
        context.pr_head_sha = Some(head.clone());
    }
    if payload.design_task_id != context.design_task_id {
        return Ok(proposal_apply::ApplyDecision::Rejected(format!(
            "project plan is bound to design task `{}`, but this execution owns `{}`",
            payload.design_task_id, context.design_task_id
        )));
    }
    let violations = boss_engine_proposal_validation::validate_project_plan_with_options(
        &payload.plan,
        &context,
        boss_engine_proposal_validation::DEFAULT_MAX_TASKS,
        boss_engine_proposal_validation::ProjectPlanValidationOptions {
            allow_mechanical_refactor_file_count_bypass: flags.planner_mechanical_refactor_file_count_bypass,
            ..Default::default()
        },
    );
    if !violations.is_empty() {
        let reason = violations
            .iter()
            .map(|error| format!("{}: {}", error.field, error.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Ok(proposal_apply::ApplyDecision::Rejected(reason));
    }
    // Check declared repositories while the design worker can still correct
    // them; the materializer repeats the check as the backstop.
    if let Some(reason) = repositories::unowned_repository_reason(tx, &payload.plan)? {
        return Ok(proposal_apply::ApplyDecision::Rejected(reason));
    }

    let previous = load_project_plan_in_tx(tx, &context.design_task_id)?;
    let delivery_fix_enabled = project_plan_review_delivery_enabled(tx)?;
    let series_work_item_id = review_rounds::review_series_work_item_id_in_tx(tx, &context.design_task_id)?;
    let series_opener_ids = review_rounds::review_series_opener_ids_in_tx(tx, &context.design_task_id)?;
    let submission_changed = previous.as_ref().is_some_and(|prev| {
        !keep_approved::same_plan_entries(&prev.plan, &payload.plan) || prev.pr_head_sha != context.pr_head_sha
    });
    if flags.background_coordinator
        && let Some(ref prev) = previous
        && prev.review.status == ProjectPlanReviewStatus::Escalated
    {
        let accept_person_requested_revision = delivery_fix_enabled
            && review_rounds::human_revision_review_rounds_enabled(tx)?
            && submission_changed
            && review_rounds::person_requested_revision_starts_new_series(tx, execution_id, &series_opener_ids)?;
        if !accept_person_requested_revision {
            let instruction = plan_wait_instruction(execution_receives_plan_decision_in_tx(tx, execution_id, prev)?);
            return Ok(proposal_apply::ApplyDecision::Rejected(format!(
                "The current project plan is escalated for an owner decision; \
                 wait for the owner's decision before submitting a replacement plan. {instruction}"
            )));
        }
        if let Some(question_id) = prev.review.escalation_question_id.as_deref() {
            withdraw_escalation_card_as_superseded_in_tx(tx, question_id)?;
        }
    }

    if gated
        && let Some(reason) = submission_gate::refusal(
            context.pr_url.as_deref(),
            context.pr_head_sha.as_deref(),
            &payload.plan,
            previous.as_ref(),
        )
    {
        return Ok(proposal_apply::ApplyDecision::Rejected(reason));
    }

    // Same entries, edges and merge-order hints on the same head are not a
    // changed plan and must not spend a person-requested revision's reset. An
    // Approved plan keeps its approval even when the PR head moved. Pending,
    // AwaitingMergeApproval, and ChangesRequested rebind only on the same
    // PR head; a moved head triggers a new editorial review (and starts a new
    // series for a person-requested revision that has not opened one).
    if flags.background_coordinator
        && let Some(ref prev) = previous
        && let Some(decision) = keep_approved::rebind_if_unchanged_plan_in_tx(
            tx,
            prev,
            &keep_approved::Resubmission {
                plan: &payload.plan,
                context: &context,
                execution_id,
                proposal_id,
                now,
            },
            delivery_fix_enabled,
        )?
    {
        return Ok(decision);
    }

    let (next_round, history, person_requested_reset) = match previous {
        None => (u32::from(flags.background_coordinator), Vec::new(), false),
        Some(prev) => {
            let person_requested_reset = flags.background_coordinator
                && delivery_fix_enabled
                && review_rounds::human_revision_review_rounds_enabled(tx)?
                && submission_changed
                && review_rounds::person_requested_revision_starts_new_series(tx, execution_id, &series_opener_ids)?;
            let round = if !flags.background_coordinator {
                0
            } else if person_requested_reset {
                1
            } else if delivery_fix_enabled {
                review_rounds::next_round_preserving_cap(
                    prev.review.status,
                    prev.review.round,
                    DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS,
                )
            } else {
                match prev.review.status {
                    ProjectPlanReviewStatus::Approved | ProjectPlanReviewStatus::AwaitingMergeApproval => 1,
                    ProjectPlanReviewStatus::Pending if prev.review.round > 0 => prev.review.round,
                    ProjectPlanReviewStatus::Pending
                    | ProjectPlanReviewStatus::ChangesRequested
                    | ProjectPlanReviewStatus::Escalated => prev.review.round.saturating_add(1),
                }
            };
            (round, prev.review.history, person_requested_reset)
        }
    };

    let series_opener = if person_requested_reset {
        review_rounds::work_item_id_for_execution_in_tx(tx, execution_id)?
    } else {
        match series_work_item_id {
            Some(id) => Some(id),
            None => review_rounds::work_item_id_for_execution_in_tx(tx, execution_id)?,
        }
    };
    let opener_ids_json = serde_json::to_string(&review_rounds::with_series_opener(
        series_opener_ids,
        series_opener.as_deref(),
    ))?;

    // The previous current plan is superseded only once a replacement has
    // passed every check. Invalid submissions leave it untouched.
    tx.execute(
        "UPDATE worker_proposals
         SET state = 'superseded', decided_by = 'policy',
             decision_reason = 'replaced by a newer valid project plan',
             decided_at = ?3
         WHERE kind = 'project_plan' AND id IN (
             SELECT proposal_id FROM project_plan_proposals WHERE design_task_id = ?1
         )
           AND state = 'applied' AND id != ?2",
        params![context.design_task_id, proposal_id, now],
    )?;

    // Supersede any in-flight editorial review of the older plan so the
    // coordinator evaluates only the latest submitted version.
    tx.execute(
        "UPDATE gatekeeper_events
         SET state = 'resolved',
             disposition = 'superseded_by_newer_event',
             decision_summary = 'superseded by a newer project plan submission',
             resolved_at = ?2
         WHERE work_item_id = ?1
           AND trigger_kind = 'project_plan_review'
           AND state IN ('queued', 'evaluating')",
        params![context.design_task_id, now],
    )?;

    let plan_json = serde_json::to_string(&payload.plan)?;
    let history_json = serde_json::to_string(&history)?;
    tx.execute(
        "INSERT INTO project_plan_proposals
             (design_task_id, proposal_id, submitted_execution_id, pr_url,
              pr_head_sha, plan_json, created_at, updated_at,
              review_status, review_round, review_event_id, review_verdict,
              review_findings_json, review_summary, reviewed_at, reviewed_by,
              escalation_question_id, review_history_json, review_series_work_item_id,
              review_series_opener_ids)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 'pending', ?8, NULL, NULL, '[]', NULL, NULL, NULL, NULL, ?9, ?10, ?11)
         ON CONFLICT(design_task_id) DO UPDATE SET
             proposal_id = excluded.proposal_id,
             submitted_execution_id = excluded.submitted_execution_id,
             pr_url = excluded.pr_url,
             pr_head_sha = excluded.pr_head_sha,
             plan_json = excluded.plan_json,
             updated_at = excluded.updated_at,
             review_status = 'pending',
             review_round = excluded.review_round,
             review_event_id = NULL,
             review_verdict = NULL,
             review_findings_json = '[]',
             review_summary = NULL,
             reviewed_at = NULL,
             reviewed_by = NULL,
             escalation_question_id = NULL,
             merge_disclosures_json = NULL,
             merge_approval_json = NULL,
             review_history_json = excluded.review_history_json,
             review_series_work_item_id = excluded.review_series_work_item_id,
             review_series_opener_ids = excluded.review_series_opener_ids,
             review_attempts = 0,
             review_last_attempt_at = NULL",
        params![
            context.design_task_id,
            proposal_id,
            execution_id,
            context.pr_url,
            context.pr_head_sha,
            plan_json,
            now,
            i64::from(next_round),
            history_json,
            series_opener,
            opener_ids_json,
        ],
    )?;

    let review_note = if flags.background_coordinator {
        let review_series = review_rounds::review_series_for_round(&history, next_round);
        let series_note = review_rounds::review_series_note(review_series, person_requested_reset);
        let input = ReviewEventInput::builder()
            .design_task_id(&context.design_task_id)
            .proposal_id(proposal_id)
            .execution_id(execution_id)
            .plan(&payload.plan)
            .review_round(next_round)
            .max_rounds(DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS)
            .history(&history)
            .review_series(review_series)
            .maybe_series_note(series_note)
            .build();
        match enqueue_review_event_in_tx(tx, &input, now)? {
            Some(event_id) => format!(
                "; queued background coordinator editorial review (round {next_round}/{DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS}, event {event_id})"
            ),
            None => format!(
                "; pending background coordinator editorial review (round {next_round}/{DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS})"
            ),
        }
    } else {
        String::new()
    };

    Ok(proposal_apply::ApplyDecision::Applied(
        proposal_apply::ApplyOutcome::builder()
            .applied_ref(context.design_task_id)
            .decision_reason(format!(
                "stored project plan ({} entries, {} edges){review_note}",
                payload.plan.entries.len(),
                payload.plan.edges.len(),
            ))
            .build(),
    ))
}

const WAIT_FOR_PLAN_DECISION_INSTRUCTION: &str = "Do not sleep or poll, and do not declare yourself blocked; end your turn now, and the decision will be sent to you.";
const PLAN_DECISION_NOT_ROUTED_HERE_INSTRUCTION: &str = "This run did not submit that plan and will not receive the decision. Do not wait here for it; you may declare blocked or wait-prerequisites, but not delivered.";

fn plan_wait_instruction(receives_decision: bool) -> &'static str {
    if receives_decision {
        WAIT_FOR_PLAN_DECISION_INSTRUCTION
    } else {
        PLAN_DECISION_NOT_ROUTED_HERE_INSTRUCTION
    }
}

/// True when `execution_id` is the run delivery will target: the submitting
/// execution, or another run on the same work item (a re-dispatch of the
/// design task). A design revision has its own work item, so it is false.
fn execution_receives_plan_decision_in_tx(
    tx: &Connection,
    execution_id: &str,
    stored: &ProjectPlanRecord,
) -> Result<bool> {
    if stored.submitted_execution_id == execution_id {
        return Ok(true);
    }
    let work_item_id: Option<String> = tx
        .query_row(
            "SELECT work_item_id FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(work_item_id) = work_item_id else {
        return Ok(false);
    };
    Ok(work_item_id == submitting_work_item_id_in_tx(tx, stored)?)
}

/// Load the stored project plan for `execution_id`'s design task (or design
/// revision parent) when editorial approval is required under
/// `background_coordinator_enabled`.
fn load_design_plan_requiring_review_in_tx(
    tx: &Connection,
    execution_id: &str,
    background_coordinator_enabled: bool,
) -> Result<Option<ProjectPlanRecord>> {
    let design_task_id: Option<String> = tx
        .query_row(
            "SELECT t.id
             FROM work_executions we
             JOIN tasks owner ON owner.id = we.work_item_id
             JOIN tasks t ON t.id = CASE WHEN owner.kind = 'revision' THEN owner.parent_task_id ELSE owner.id END
             WHERE we.id = ?1 AND t.kind = 'design'",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(design_task_id) = design_task_id else {
        return Ok(None);
    };
    let Some(stored) = load_project_plan_in_tx(tx, &design_task_id)? else {
        return Ok(None);
    };
    if !project_plan_requires_editorial_approval_in_tx(tx, &stored, background_coordinator_enabled)? {
        return Ok(None);
    }
    Ok(Some(stored))
}

/// True when the latest history round is a coordinator `Escalate` verdict
/// (those rounds carry a gatekeeper `event_id`). Engine-driven escalations
/// from [`mark_plan_escalated_in_tx`] write `review_verdict = escalate` too,
/// but their history rounds have no `event_id`.
fn last_history_round_is_coordinator_escalate(review: &ProjectPlanEditorialReview) -> bool {
    review
        .history
        .last()
        .is_some_and(|round| round.verdict == ProjectPlanReviewVerdict::Escalate && round.event_id.is_some())
}

fn format_plan_wait_reason(tx: &Connection, stored: &ProjectPlanRecord, execution_id: &str) -> Result<Option<String>> {
    let round = stored.review.round.max(1);
    let max_rounds = DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS;
    let instruction = plan_wait_instruction(execution_receives_plan_decision_in_tx(tx, execution_id, stored)?);
    match stored.review.status {
        ProjectPlanReviewStatus::Approved | ProjectPlanReviewStatus::ChangesRequested => Ok(None),
        ProjectPlanReviewStatus::AwaitingMergeApproval => {
            if project_plan_merge_approval_enabled(tx)? {
                Ok(None)
            } else {
                Ok(Some(format!(
                    "Submitted project plan requires owner approval of its size and scope disclosures (round {round} of {max_rounds}) because Merge plan signoff is turned off; wait for the owner's decision before declaring delivery. {instruction}"
                )))
            }
        }
        ProjectPlanReviewStatus::Pending => Ok(Some(format!(
            "Submitted project plan is still awaiting background coordinator editorial review (round {round} of {max_rounds}); \
             wait for approval or findings before declaring delivery. {instruction}"
        ))),
        ProjectPlanReviewStatus::Escalated => {
            let reason = if stopped_at_round_limit(&stored.review) {
                format!(
                    "Submitted project plan reached the editorial review cap (round {round} of {max_rounds}) and was escalated for an owner decision"
                )
            } else if last_history_round_is_coordinator_escalate(&stored.review) {
                format!(
                    "Submitted project plan was escalated for an owner decision (round {round} of {max_rounds}) because the review raised a question that needs the owner"
                )
            } else if let Some(summary) = stored
                .review
                .summary
                .as_deref()
                .map(|summary| summary.trim().trim_end_matches('.'))
                .filter(|s| !s.is_empty())
            {
                format!(
                    "Submitted project plan is awaiting an owner decision (round {round} of {max_rounds}): {summary}"
                )
            } else {
                format!("Submitted project plan is awaiting an owner decision (round {round} of {max_rounds})")
            };
            Ok(Some(format!(
                "{reason}; wait for the owner's decision before declaring delivery. {instruction}"
            )))
        }
    }
}

/// Refuse `run_done --outcome delivered` on a design task (or design revision)
/// whose stored project plan has not yet been approved by editorial review.
pub(super) fn refuse_unapproved_design_delivery_in_tx(
    tx: &Connection,
    execution_id: &str,
    background_coordinator_enabled: bool,
) -> Result<Option<String>> {
    let Some(stored) = load_design_plan_requiring_review_in_tx(tx, execution_id, background_coordinator_enabled)?
    else {
        return Ok(None);
    };
    if stored.review.status == ProjectPlanReviewStatus::ChangesRequested {
        let findings = if stored.review.findings.is_empty() {
            stored
                .review
                .summary
                .as_deref()
                .unwrap_or("see editorial review feedback")
                .to_owned()
        } else {
            stored.review.findings.join("; ")
        };
        return Ok(Some(format!(
            "Submitted project plan has unresolved editorial review findings (round {}): {findings}. \
             Revise the plan and resubmit with `boss propose project-plan` before declaring delivery.",
            stored.review.round.max(1)
        )));
    }
    format_plan_wait_reason(tx, &stored, execution_id)
}

/// Return a human-readable wait reason when `execution_id` is a run that will
/// receive the pending project-plan decision and that plan is waiting on
/// editorial review or an owner decision (`pending`, `escalated`, or
/// `awaiting_merge_approval` with Merge plan signoff turned off). Returns
/// `Ok(None)` for `changes_requested` (the worker must act), `approved`, no
/// plan, or a design revision that did not submit the plan.
pub(super) fn awaiting_project_plan_decision_in_tx(
    tx: &Connection,
    execution_id: &str,
    background_coordinator_enabled: bool,
) -> Result<Option<String>> {
    let Some(stored) = load_design_plan_requiring_review_in_tx(tx, execution_id, background_coordinator_enabled)?
    else {
        return Ok(None);
    };
    if !execution_receives_plan_decision_in_tx(tx, execution_id, &stored)? {
        return Ok(None);
    }
    format_plan_wait_reason(tx, &stored, execution_id)
}

/// Apply the background coordinator's editorial review verdict inside the
/// authenticated gatekeeper transaction.
pub(crate) fn resolve_project_plan_review_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    event: &GatekeeperEvent,
    summary: &str,
    outcome: Option<&GatekeeperOutcome>,
    resolution: &GatekeeperResolution,
) -> Result<(GatekeeperActionKind, String, serde_json::Value)> {
    struct MergeSignoffInput<'a> {
        size_signoff: bool,
        size_note: Option<&'a str>,
        scope_decisions: &'a [String],
    }

    let assessment = match resolution {
        GatekeeperResolution::ProjectPlanConvergenceEscalation { assessment, .. } => {
            if !convergence::enabled(tx)? {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "project_plan_convergence_review is off; use the previous review verdicts.",
                ));
            }
            boss_plan_review::validate_assessment(assessment)
                .map_err(|err| refuse(GatekeeperRefusal::InvalidResolution, err))?;
            if convergence::summaries_required(tx)? {
                boss_plan_review::validate_summary(assessment)
                    .map_err(|err| refuse(GatekeeperRefusal::InvalidResolution, err))?;
            }
            Some(assessment)
        }
        _ => None,
    };
    let convergence_question = assessment
        .map(|assessment| {
            let closed = query_task(tx, &event.work_item_id)?.is_some_and(|task| task.status.is_terminal());
            let findings = match resolution {
                GatekeeperResolution::ProjectPlanConvergenceEscalation { findings, .. } => findings.as_slice(),
                _ => &[],
            };
            Ok::<_, anyhow::Error>(boss_plan_review::convergence_card(assessment, findings, closed))
        })
        .transpose()?;
    let (verdict, findings, question, merge_signoff_input) = match resolution {
        GatekeeperResolution::ProjectPlanReview {
            verdict,
            findings,
            question,
        } => {
            if *verdict == ProjectPlanReviewVerdict::MergeSignoff {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "Use ProjectPlanMergeSignoff (--verdict merge-signoff with --size-signoff and/or --scope-decision) without findings or an owner question.",
                ));
            }
            (*verdict, findings.as_slice(), question.as_deref(), None)
        }
        GatekeeperResolution::ProjectPlanConvergenceEscalation { findings, .. } => (
            ProjectPlanReviewVerdict::Escalate,
            findings.as_slice(),
            convergence_question.as_ref(),
            None,
        ),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff,
            size_note,
            scope_decisions,
        } => (
            ProjectPlanReviewVerdict::MergeSignoff,
            &[][..],
            None,
            Some(MergeSignoffInput {
                size_signoff: *size_signoff,
                size_note: size_note.as_deref(),
                scope_decisions: scope_decisions.as_slice(),
            }),
        ),
        _ => {
            return Err(refuse(
                GatekeeperRefusal::InvalidResolution,
                "Project plan review requires --outcome project-plan-review with approve, merge-signoff, request-changes, or escalate.",
            ));
        }
    };
    let findings: Vec<String> = findings
        .iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
        .collect();
    match verdict {
        ProjectPlanReviewVerdict::Approve => {
            if !findings.is_empty() {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "An approve verdict must not include findings.",
                ));
            }
            if question.is_some() {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "Only an escalate verdict accepts an owner question.",
                ));
            }
        }
        ProjectPlanReviewVerdict::MergeSignoff => {
            if !project_plan_merge_approval_enabled(tx)? {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "Merge plan signoff (`project_plan_merge_approval`) is currently off; use --verdict escalate with --question and --explanation-file.",
                ));
            }
        }
        ProjectPlanReviewVerdict::RequestChanges => {
            if findings.is_empty() {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "Returning findings requires at least one non-empty --finding.",
                ));
            }
            if question.is_some() {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "Only an escalate verdict accepts an owner question.",
                ));
            }
        }
        ProjectPlanReviewVerdict::Escalate => {
            let Some(q) = question else {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "An escalate verdict requires --question and --explanation-file.",
                ));
            };
            boss_protocol::validate_gatekeeper_card(q)
                .map_err(|err| refuse(GatekeeperRefusal::InvalidResolution, err))?;
            if assessment.is_none() && !matches!(q.answer_type, OperatorAnswerType::YesNo) {
                return Err(refuse(
                    GatekeeperRefusal::InvalidResolution,
                    "Project plan escalation requires a yes/no owner decision.",
                ));
            }
        }
    }

    let Some(stored) = load_project_plan_in_tx(tx, &event.work_item_id)? else {
        return Err(refuse(
            GatekeeperRefusal::InvalidResolution,
            "No stored project plan exists for this design task.",
        ));
    };
    if stored.review.status != ProjectPlanReviewStatus::Pending
        || stored.review.review_event_id.as_deref() != Some(event.id.as_str())
    {
        return Err(refuse(
            GatekeeperRefusal::InvalidResolution,
            "This event is no longer bound to the pending project plan review.",
        ));
    }

    let current_proposal_id: String = tx
        .query_row(
            "SELECT proposal_id FROM project_plan_proposals WHERE design_task_id = ?1",
            [&event.work_item_id],
            |row| row.get(0),
        )
        .optional()?
        .or_else(|| event.proposal_id.clone())
        .unwrap_or_default();

    let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json)?;
    let max_rounds = payload
        .get("max_rounds")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);
    let design_task = query_task(tx, &event.work_item_id)?;
    let design_is_closed = design_task
        .as_ref()
        .is_some_and(|task| matches!(task.status, TaskStatus::Done | TaskStatus::Archived));
    let task_pr_url = design_task.as_ref().and_then(|t| non_blank(t.pr_url.clone()));
    let task_pr_head: Option<String> = tx
        .query_row(
            "SELECT pr_head_sha FROM tasks WHERE id = ?1",
            [&event.work_item_id],
            |row| row.get(0),
        )
        .optional()?
        .and_then(non_blank);
    let stored_pr_url = stored.pr_url.clone().and_then(|u| non_blank(Some(u)));
    let stored_pr_head = stored.pr_head_sha.clone().and_then(|h| non_blank(Some(h)));
    if merge_signoff_input.is_some() {
        if let (Some(su), Some(tu)) = (stored_pr_url.as_deref(), task_pr_url.as_deref())
            && !merge_evidence::same_binding(su, tu)
        {
            return Err(refuse(
                GatekeeperRefusal::InvalidResolution,
                "The design task's bound PR URL changed since this plan was submitted; return request-changes asking the design worker to resubmit the plan on the current PR.",
            ));
        }
        if let (Some(sh), Some(th)) = (stored_pr_head.as_deref(), task_pr_head.as_deref())
            && sh != th
        {
            return Err(refuse(
                GatekeeperRefusal::InvalidResolution,
                format!(
                    "The design PR head moved from `{sh}` to `{th}` since this plan was submitted; return request-changes asking the design worker to resubmit the plan on the current commit."
                ),
            ));
        }
    }
    let resolved_pr_url = stored_pr_url.or(task_pr_url);
    let resolved_pr_head = stored_pr_head.or(task_pr_head);
    let validated_disclosures = match merge_signoff_input {
        Some(input) => Some(merge_signoff::build_validated_disclosures(
            &stored.plan,
            &current_proposal_id,
            resolved_pr_url.as_deref(),
            resolved_pr_head.as_deref(),
            input.size_signoff,
            input.size_note,
            input.scope_decisions,
        )?),
        None => None,
    };

    let design_name = design_task
        .map(|task| task.name)
        .unwrap_or_else(|| "this design".to_owned());
    let review_round = stored.review.round.max(1);
    let cap_hit = verdict == ProjectPlanReviewVerdict::RequestChanges && review_round >= max_rounds;
    if review_round >= max_rounds
        && (verdict == ProjectPlanReviewVerdict::RequestChanges
            || (verdict == ProjectPlanReviewVerdict::Escalate && !findings.is_empty()))
        && assessment.is_none()
        && convergence::enabled(tx)?
    {
        return Err(refuse(
            GatekeeperRefusal::InvalidResolution,
            "The round limit requires an explained owner decision: use --verdict escalate --convergence-file with the cause, a simpler approach and tradeoff, or an explicit explanation that no better approach exists. Include the unresolved findings.",
        ));
    }
    let closed_design_changes = verdict == ProjectPlanReviewVerdict::RequestChanges && design_is_closed;
    let closed_design_signoff = verdict == ProjectPlanReviewVerdict::MergeSignoff && design_is_closed;
    let escalate =
        verdict == ProjectPlanReviewVerdict::Escalate || cap_hit || closed_design_changes || closed_design_signoff;

    // The digest renders the coordinator's structured outcome. Give the
    // decision line the same explicit verdict/round wording for every plan
    // review, rather than leaking the CLI's `verdict.as_str()` slug.
    let verdict_label = if escalate {
        "Escalated plan"
    } else {
        match verdict {
            ProjectPlanReviewVerdict::Approve => "Approved plan",
            ProjectPlanReviewVerdict::MergeSignoff => "Cleared plan for Merge signoff",
            ProjectPlanReviewVerdict::RequestChanges => "Requested plan changes",
            ProjectPlanReviewVerdict::Escalate => "Escalated plan",
        }
    };
    let structured_outcome = outcome.map(|outcome| GatekeeperOutcome {
        decision: format!("{verdict_label} (round {review_round} of {max_rounds})"),
        ..outcome.clone()
    });

    let now = now_string();
    let mut history = stored.review.history.clone();
    history.push(
        ProjectPlanReviewRound::builder()
            .round(review_round)
            .verdict(verdict)
            .findings(findings.clone())
            .summary(summary.trim())
            .reviewed_at(&now)
            .reviewed_by(ACTOR)
            .event_id(&event.id)
            .maybe_proposal_id(event.proposal_id.clone())
            .escalated(escalate)
            .plan_size(boss_plan_review::plan_size(&stored.plan))
            .maybe_convergence(assessment.cloned())
            .maybe_series(Some(review_rounds::review_series_for_round(
                &stored.review.history,
                review_round,
            )))
            .build(),
    );
    let history_json = serde_json::to_string(&history)?;
    let findings_json = serde_json::to_string(&findings)?;

    let target_work_item_id = if design_is_closed {
        event.work_item_id.clone()
    } else {
        submitting_work_item_id_in_tx(tx, &stored)?
    };
    let (new_status, disposition, action_kind, question_id) = if escalate {
        if crate::gatekeeper::has_open_worker_card(tx, &target_work_item_id)? {
            // Another worker card already owns the target. Record the plan as
            // escalated with no card so coordinator turns stop looping; the
            // catch-up sweep raises the owner card once that card closes.
            (
                ProjectPlanReviewStatus::Escalated,
                "answered",
                GatekeeperActionKind::ResolveEvent,
                None,
            )
        } else {
            let card: PlanOwnerCard = match question {
                Some(q) => q.clone().into(),
                None if closed_design_signoff => DisclosuresCard::from_stored(
                    &design_name,
                    &stored,
                    validated_disclosures.as_ref().expect("validated disclosures"),
                    true,
                )
                .card(),
                None if cap_hit => RoundLimit::builder()
                    .design_name(&design_name)
                    .round(review_round)
                    .max_rounds(max_rounds)
                    .findings(&findings)
                    .summary(summary)
                    .task_titles(stored.plan.entries.iter().map(|entry| entry.title.as_str()).collect())
                    .design_is_closed(design_is_closed)
                    .build()
                    .card(),
                None => build_merged_design_plan_question(&design_name).into(),
            };
            card.validate()
                .map_err(|err| refuse(GatekeeperRefusal::InvalidResolution, err))?;
            let card = card.question;
            let qid =
                insert_open_yes_no_question(tx, &target_work_item_id, &card, &now, &event.id, QUESTION_KIND_WORKER)?;
            if !design_is_closed {
                crate::gatekeeper_resolution::publish_card(tx, &target_work_item_id, &card.text, &now)?;
            }
            (
                ProjectPlanReviewStatus::Escalated,
                "raised_card",
                GatekeeperActionKind::RaiseCard,
                Some(qid),
            )
        }
    } else if verdict == ProjectPlanReviewVerdict::Approve {
        (
            ProjectPlanReviewStatus::Approved,
            "answered",
            GatekeeperActionKind::ResolveEvent,
            None,
        )
    } else if verdict == ProjectPlanReviewVerdict::MergeSignoff {
        (
            ProjectPlanReviewStatus::AwaitingMergeApproval,
            "answered",
            GatekeeperActionKind::ResolveEvent,
            None,
        )
    } else {
        (
            ProjectPlanReviewStatus::ChangesRequested,
            "pushed_back",
            GatekeeperActionKind::ResolveEvent,
            None,
        )
    };

    let disclosures_json = validated_disclosures.as_ref().map(serde_json::to_string).transpose()?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET pr_url = COALESCE(?10, pr_url),
             pr_head_sha = COALESCE(?11, pr_head_sha),
             review_status = ?2,
             review_verdict = ?3,
             review_findings_json = ?4,
             review_summary = ?5,
             reviewed_at = ?6,
             reviewed_by = ?7,
             escalation_question_id = ?8,
             review_history_json = ?9,
             merge_disclosures_json = ?12,
             merge_approval_json = NULL,
             updated_at = ?6
         WHERE design_task_id = ?1",
        params![
            event.work_item_id,
            new_status.as_str(),
            verdict.as_str(),
            findings_json,
            summary.trim(),
            now,
            ACTOR,
            question_id,
            history_json,
            resolved_pr_url,
            resolved_pr_head,
            disclosures_json,
        ],
    )?;

    let decision_summary = if let Some(outcome) = &structured_outcome {
        outcome.summary()
    } else if cap_hit {
        format!(
            "request_changes (round {review_round}/{max_rounds}, cap hit -> escalated): {}",
            summary.trim()
        )
    } else {
        format!(
            "{} (round {review_round}/{max_rounds}): {}",
            verdict.as_str(),
            summary.trim()
        )
    };
    tx.execute(
        "UPDATE gatekeeper_events
         SET state = 'resolved',
             disposition = ?2,
             decision_summary = ?3,
             result_question_id = ?4,
             resolved_at = ?5
         WHERE id = ?1",
        params![event.id, disposition, decision_summary, question_id, now],
    )?;
    match new_status {
        ProjectPlanReviewStatus::ChangesRequested
        | ProjectPlanReviewStatus::Approved
        | ProjectPlanReviewStatus::AwaitingMergeApproval => {
            crate::run_report_limit::restart_allowance_for_plan_feedback_in_tx(
                tx,
                &stored.submitted_execution_id,
                &target_work_item_id,
            )?;
        }
        ProjectPlanReviewStatus::Pending | ProjectPlanReviewStatus::Escalated => {}
    }
    sync_project_plan_proposal_decision_reason_in_tx(tx, &event.work_item_id)?;
    stage_task_board_change(pending, tx, &event.work_item_id)?;
    if target_work_item_id != event.work_item_id {
        stage_task_board_change(pending, tx, &target_work_item_id)?;
    }

    Ok((
        action_kind,
        target_work_item_id.clone(),
        serde_json::json!({
            "verdict": verdict,
            "review_status": new_status,
            "review_round": review_round,
            "max_rounds": max_rounds,
            "escalated": escalate,
            "cap_hit": cap_hit,
            "design_task_id": event.work_item_id,
            "target_work_item_id": target_work_item_id,
            "submitted_execution_id": stored.submitted_execution_id,
            "findings": findings,
            "summary": summary.trim(),
            "outcome": structured_outcome,
            "question_id": question_id,
        }),
    ))
}

/// Apply the owner's Yes/No answer to an escalated project-plan review card.
/// Returns `Ok(None)` when the question does not belong to an escalated plan.
/// - `yes = true`: approve the stored plan as-is (owner override) and unblock the owning work item.
/// - `yes = false`: reset the round budget, return the findings (or prior review summary) to the owning work item, and either keep a still-live worker in progress (to be probed) or re-dispatch cleanly.
pub(crate) fn answer_escalation_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    answer: PlanCardAnswer<'_>,
) -> Result<Option<crate::pr_flow::question_restart::RestartAfterAnswer>> {
    let question_id = answer.question.id.as_str();
    let yes = answer.yes;
    let actor = answer.attribution.actor;
    let now = answer.options.now;
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT p.design_task_id, q.work_item_id
             FROM project_plan_proposals p
             JOIN operator_questions q ON q.id = p.escalation_question_id
             WHERE p.escalation_question_id = ?1 AND p.review_status = 'escalated'",
            [question_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((design_task_id, target_work_item_id)) = row else {
        return Ok(None);
    };
    let stored = load_project_plan_in_tx(tx, &design_task_id)?.context("escalated project plan missing")?;
    if answer.choice.is_some() {
        anyhow::ensure!(
            actor == LAST_STATUS_ACTOR_HUMAN,
            "Only the owner can decide a plan approach."
        );
    }
    let direction = if answer.choice == Some(boss_plan_review::SIMPLIFY) {
        Some(
            answer
                .question
                .answer_type
                .choice_option(boss_plan_review::SIMPLIFY)
                .and_then(|option| option.addendum.as_deref())
                .context("simpler approach is missing its owner direction")?,
        )
    } else {
        None
    };
    let prior_summary = stored
        .review
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let routed = owner_decision::enabled(tx)?;
    let mut history = stored.review.history.clone();
    let (new_status, new_verdict, new_round, summary) = if yes {
        (
            ProjectPlanReviewStatus::Approved,
            ProjectPlanReviewVerdict::Approve,
            stored.review.round,
            "Owner approved the stored project plan as-is.".to_owned(),
        )
    } else if let Some(direction) = direction {
        (
            ProjectPlanReviewStatus::ChangesRequested,
            ProjectPlanReviewVerdict::RequestChanges,
            0u32,
            direction.to_owned(),
        )
    } else {
        let returned_summary = match prior_summary {
            Some(prior) => {
                format!("Owner returned the escalated project plan for revision. Prior review summary: {prior}")
            }
            None => "Owner returned the editorial review findings to the design worker for revision.".to_owned(),
        };
        (
            ProjectPlanReviewStatus::ChangesRequested,
            ProjectPlanReviewVerdict::RequestChanges,
            0u32,
            returned_summary,
        )
    };
    history.push(
        ProjectPlanReviewRound::builder()
            .round(stored.review.round.max(1))
            .verdict(new_verdict)
            .findings(if yes {
                Vec::new()
            } else {
                stored.review.findings.clone()
            })
            .summary(summary.clone())
            .reviewed_at(now)
            .reviewed_by(actor)
            .escalated(false)
            .maybe_series(Some(review_rounds::review_series_of_history(&stored.review.history)))
            .build(),
    );
    let history_json = serde_json::to_string(&history)?;
    let findings_json = if yes {
        "[]".to_owned()
    } else {
        serde_json::to_string(&stored.review.findings)?
    };
    tx.execute(
        "UPDATE project_plan_proposals
         SET review_status = ?2,
             review_round = ?3,
             review_verdict = ?4,
             review_findings_json = ?5,
             review_summary = ?6,
             reviewed_at = ?7,
             reviewed_by = ?8,
             escalation_question_id = NULL,
             review_history_json = ?9,
             updated_at = ?7
         WHERE design_task_id = ?1",
        params![
            design_task_id,
            new_status.as_str(),
            i64::from(new_round),
            new_verdict.as_str(),
            findings_json,
            summary,
            now,
            actor,
            history_json,
        ],
    )?;

    let brief = if yes {
        String::new()
    } else if let Some(choice) = answer.choice {
        crate::answer_blocks::choice_block(answer.question, choice, answer.timestamp, actor)
    } else if routed {
        crate::answer_blocks::plan_returned_block(
            answer.question,
            &stored.review.findings,
            prior_summary,
            answer.timestamp,
            actor,
        )
    } else if !stored.review.findings.is_empty() {
        let bullets = stored
            .review
            .findings
            .iter()
            .map(|finding| format!("- {finding}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "\n\nEditorial review findings returned by owner decision:\n{bullets}\nRevise the implementation plan and resubmit via `boss propose project-plan`."
        )
    } else if let Some(prior) = prior_summary {
        format!(
            "\n\nEditorial review escalation returned by owner decision:\n{prior}\nRevise the implementation plan and resubmit via `boss propose project-plan`."
        )
    } else {
        "\n\nEditorial review escalation returned by owner decision. Revise the implementation plan and resubmit via `boss propose project-plan`."
            .to_owned()
    };

    let submitting_exec_live: bool = tx
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_executions
                 WHERE id = ?1 AND status IN ('running', 'waiting_human')
             )",
            [&stored.submitted_execution_id],
            |row| row.get(0),
        )
        .unwrap_or(false);
    // Both send-backs and approvals let the live run continue, so each starts
    // its report allowance again.
    crate::run_report_limit::restart_allowance_for_plan_feedback_in_tx(
        tx,
        &stored.submitted_execution_id,
        &target_work_item_id,
    )?;
    // A stopped run is handled with the whole decision, brief included, so
    // that a restart appends it through the restart-after-answer path.
    if submitting_exec_live || !routed {
        owner_decision::append_to_description(tx, &target_work_item_id, &brief, now)?;
    }
    let mut restart = crate::pr_flow::question_restart::RestartAfterAnswer::none();
    if submitting_exec_live {
        crate::task_status_audit::execute(
            tx,
            "project_plan_escalation_owner_decision_live",
            actor,
            "UPDATE tasks
             SET status = 'active',
                 blocked_reason = NULL,
                 blocked_detail = NULL,
                 updated_at = ?2,
                 last_status_actor = ?3
             WHERE id = ?1
               AND status = 'blocked'
               AND blocked_reason = 'awaiting_operator_answer'
               AND status NOT IN ('done', 'archived')",
            params![target_work_item_id, now, actor],
        )?;
    } else if routed {
        restart = owner_decision::apply_without_live_run_in_tx(pending, tx, &target_work_item_id, &brief, answer)?;
    } else if yes {
        // The owner approved the stored plan; do not queue a worker that
        // could submit a replacement and restart review. Finalize or restore
        // the item from its PR state instead.
        restore_plan_approval_from_pr_state_in_tx(tx, pending, &target_work_item_id, true, actor, now)?;
    } else {
        crate::task_status_audit::execute(
            tx,
            "project_plan_escalation_owner_decision",
            actor,
            "UPDATE tasks
             SET status = 'todo',
                 blocked_reason = NULL,
                 blocked_detail = NULL,
                 autostart = 1,
                 updated_at = ?2,
                 last_status_actor = ?3
             WHERE id = ?1
               AND status = 'blocked'
               AND blocked_reason = 'awaiting_operator_answer'
               AND status NOT IN ('done', 'archived')",
            params![target_work_item_id, now, actor],
        )?;
    }
    sync_project_plan_proposal_decision_reason_in_tx(tx, &design_task_id)?;
    stage_task_board_change(pending, tx, &target_work_item_id)?;
    if target_work_item_id != design_task_id {
        stage_task_board_change(pending, tx, &design_task_id)?;
    }
    Ok(Some(restart))
}

/// Clean up an escalated project plan when the owner dismisses its decision
/// card without approving it. Clears `escalation_question_id` and transitions
/// the plan to `changes_requested` with a fresh round budget so it is neither
/// approved nor orphaned pointing at a withdrawn question.
pub(crate) fn dismiss_escalation_in_tx(
    tx: &Connection,
    question_id: &str,
    note: Option<&str>,
    actor: &str,
    now: &str,
) -> Result<bool> {
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT p.design_task_id, q.work_item_id
             FROM project_plan_proposals p
             JOIN operator_questions q ON q.id = p.escalation_question_id
             WHERE p.escalation_question_id = ?1 AND p.review_status = 'escalated'",
            [question_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((design_task_id, target_work_item_id)) = row else {
        return Ok(false);
    };
    if owner_decision::enabled(tx)? {
        // Dismissal is a decision too: the stop that waited for it is settled.
        crate::declared_incomplete::settle_stop_with_question_in_tx(tx, &target_work_item_id, question_id)?;
    }
    let stored = load_project_plan_in_tx(tx, &design_task_id)?.context("escalated project plan missing")?;
    let dismissal_note = note.map(str::trim).filter(|s| !s.is_empty());
    let prior_summary = stored
        .review
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let summary = match (dismissal_note, prior_summary) {
        (Some(n), Some(prior)) => format!("Owner dismissed escalation card ({n}). Prior review summary: {prior}"),
        (Some(n), None) => format!("Owner dismissed escalation card ({n})."),
        (None, Some(prior)) => format!("Owner dismissed escalation card. Prior review summary: {prior}"),
        (None, None) => "Owner dismissed escalation card without approving the project plan.".to_owned(),
    };
    let mut history = stored.review.history.clone();
    history.push(
        ProjectPlanReviewRound::builder()
            .round(stored.review.round.max(1))
            .verdict(ProjectPlanReviewVerdict::RequestChanges)
            .findings(stored.review.findings.clone())
            .summary(summary.clone())
            .reviewed_at(now)
            .reviewed_by(actor)
            .escalated(false)
            .maybe_series(Some(review_rounds::review_series_of_history(&stored.review.history)))
            .build(),
    );
    let history_json = serde_json::to_string(&history)?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET review_status = 'changes_requested',
             review_round = 0,
             review_verdict = 'request_changes',
             review_summary = ?2,
             reviewed_at = ?3,
             reviewed_by = ?4,
             escalation_question_id = NULL,
             review_history_json = ?5,
             updated_at = ?3
         WHERE design_task_id = ?1",
        params![design_task_id, summary, now, actor, history_json],
    )?;
    crate::run_report_limit::restart_allowance_for_plan_feedback_in_tx(
        tx,
        &stored.submitted_execution_id,
        &target_work_item_id,
    )?;
    sync_project_plan_proposal_decision_reason_in_tx(tx, &design_task_id)?;
    Ok(true)
}

#[cfg(test)]
mod tests;

/// Resolve the currently open escalation using the same connection as the dismissal.
pub(crate) fn open_project_plan_escalation_for_target_in_tx(
    conn: &Connection,
    id: &str,
) -> Result<Option<OpenProjectPlanEscalation>> {
    let row: Option<(String, String, String, String, Option<String>, String)> = conn
        .query_row(
            "SELECT p.design_task_id, q.work_item_id, p.submitted_execution_id,
                        p.review_findings_json, p.review_summary, q.question_json
                 FROM project_plan_proposals p
                 JOIN operator_questions q ON q.id = p.escalation_question_id
                 WHERE (q.id = ?1 OR q.work_item_id = ?1)
                   AND q.status = 'open'
                   AND p.review_status = 'escalated'
                 LIMIT 1",
            [id],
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
    let Some((design_task_id, work_item_id, submitted_execution_id, findings_json, summary, question_json)) = row
    else {
        return Ok(None);
    };
    let findings: Vec<String> = serde_json::from_str(&findings_json).unwrap_or_default();
    let simpler_direction = serde_json::from_str::<boss_protocol::OperatorQuestion>(&question_json)
        .ok()
        .and_then(|question| {
            question
                .answer_type
                .choice_option(boss_plan_review::SIMPLIFY)
                .and_then(|option| option.addendum.clone())
        });
    Ok(Some(
        OpenProjectPlanEscalation::builder()
            .design_task_id(design_task_id)
            .work_item_id(work_item_id)
            .submitted_execution_id(submitted_execution_id)
            .findings(findings)
            .maybe_summary(summary)
            .maybe_simpler_direction(simpler_direction)
            .build(),
    ))
}
