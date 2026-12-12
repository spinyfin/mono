//! Latest validated project plan for a design task.
//!
//! The indexed, replaceable current plan for a design task and its durable
//! proposal envelope are written in the same submission transaction.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::*;
use boss_protocol::{
    ProjectPlanExistingTask, ProjectPlanProposalPayload, ProjectPlanRecord, ProjectPlanValidationContext,
};

pub(super) const MIGRATION_ID: &str = "20261211_2132_project_plan_proposals";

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

    let mut stmt = conn.prepare(
        "SELECT id, name FROM tasks
         WHERE project_id = ?1 AND deleted_at IS NULL
         ORDER BY ordinal, created_at, id",
    )?;
    let mut existing_tasks = stmt
        .query_map([&project_id], |row| {
            Ok(ProjectPlanExistingTask {
                id: row.get(0)?,
                name: row.get(1)?,
                prerequisite_task_ids: Vec::new(),
            })
        })?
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
    let rows = stmt.query_map([&project_id], |row| {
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

    Ok(ProjectPlanValidationContext {
        design_task_id,
        pr_url: non_blank(pr_url),
        pr_head_sha: non_blank(pr_head_sha),
        existing_tasks,
    })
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
    Ok(ProjectPlanRecord {
        design_task_id: row.get(0)?,
        submitted_execution_id: row.get(1)?,
        pr_url: row.get(2)?,
        pr_head_sha: row.get(3)?,
        plan,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

const SELECT_PROJECT_PLAN: &str = "SELECT design_task_id, submitted_execution_id, pr_url,
        pr_head_sha, plan_json, created_at, updated_at, proposal_id
     FROM project_plan_proposals";

impl WorkDb {
    /// Latest valid project plan stored for `design_task_id`, if any.
    pub fn project_plan_for_design_task(&self, design_task_id: &str) -> Result<Option<ProjectPlanRecord>> {
        let conn = self.connect()?;
        let sql = format!("{SELECT_PROJECT_PLAN} WHERE design_task_id = ?1");
        conn.query_row(&sql, [design_task_id], map_project_plan_record)
            .optional()
            .map_err(Into::into)
    }

    /// Latest valid project plan for the project's design task.
    pub fn project_plan_for_project(&self, project_id: &str) -> Result<Option<ProjectPlanRecord>> {
        let conn = self.connect()?;
        let sql = format!(
            "{SELECT_PROJECT_PLAN}
             WHERE design_task_id IN (
                 SELECT id FROM tasks
                 WHERE project_id = ?1 AND kind = 'design' AND deleted_at IS NULL
             )
             ORDER BY updated_at DESC, design_task_id DESC
             LIMIT 1"
        );
        conn.query_row(&sql, [project_id], map_project_plan_record)
            .optional()
            .map_err(Into::into)
    }

    /// Engine-derived context used when validating a new project plan.
    pub fn project_plan_validation_context(&self, execution_id: &str) -> Result<ProjectPlanValidationContext> {
        let conn = self.connect()?;
        validation_context_for_execution(&conn, execution_id)
    }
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
    let context = validation_context_for_execution(tx, execution_id)?;
    if payload.design_task_id != context.design_task_id {
        return Ok(proposal_apply::ApplyDecision::Rejected(format!(
            "project plan is bound to design task `{}`, but this execution owns `{}`",
            payload.design_task_id, context.design_task_id
        )));
    }
    let violations = boss_engine_proposal_validation::validate_project_plan(&payload.plan, &context);
    if !violations.is_empty() {
        let reason = violations
            .iter()
            .map(|error| format!("{}: {}", error.field, error.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Ok(proposal_apply::ApplyDecision::Rejected(reason));
    }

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

    let plan_json = serde_json::to_string(&payload.plan)?;
    tx.execute(
        "INSERT INTO project_plan_proposals
             (design_task_id, proposal_id, submitted_execution_id, pr_url,
              pr_head_sha, plan_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
         ON CONFLICT(design_task_id) DO UPDATE SET
             proposal_id = excluded.proposal_id,
             submitted_execution_id = excluded.submitted_execution_id,
             pr_url = excluded.pr_url,
             pr_head_sha = excluded.pr_head_sha,
             plan_json = excluded.plan_json,
             updated_at = excluded.updated_at",
        params![
            context.design_task_id,
            proposal_id,
            execution_id,
            context.pr_url,
            context.pr_head_sha,
            plan_json,
            now,
        ],
    )?;

    Ok(proposal_apply::ApplyDecision::Applied(
        proposal_apply::ApplyOutcome::builder()
            .applied_ref(context.design_task_id)
            .decision_reason(format!(
                "stored project plan ({} entries, {} edges)",
                payload.plan.entries.len(),
                payload.plan.edges.len()
            ))
            .build(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        CreateProjectInput, EffortLevel, ExecutionKind, ExecutionStatus, ProjectPlan, ProjectPlanEntry, ProposalKind,
        ProposalState, ProposedEdge, TaskKind,
    };

    fn plan(title: &str) -> ProjectPlan {
        ProjectPlan {
            entries: vec![ProjectPlanEntry {
                handle: None,
                title: title.to_owned(),
                kind: TaskKind::ProjectTask,
                deliverables: vec!["Ship it".to_owned()],
                likely_changed_files: vec!["src/lib.rs".to_owned()],
                estimated_changed_files: 1,
                estimated_changed_lines: 100,
                generated_deletions: None,
                effort: EffortLevel::Small,
                reasoning: "One reviewable unit.".to_owned(),
                description: "Implement it.".to_owned(),
                ordinal: None,
                deferred: false,
            }],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        }
    }

    fn fixture() -> (tempfile::TempDir, WorkDb, String, String) {
        let (dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let project = db
            .create_project(CreateProjectInput {
                product_id: product.id.clone(),
                name: "Project plan".to_owned(),
                description: None,
                goal: None,
                autostart: true,
                no_design_task: false,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let design_task = db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|task| task.kind == TaskKind::Design)
            .unwrap();
        let execution = db
            .create_execution(
                crate::CreateExecutionInput::builder()
                    .work_item_id(design_task.id.clone())
                    .kind(ExecutionKind::ProjectDesign)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/7', pr_head_sha = 'head-1' WHERE id = ?1",
                [&design_task.id],
            )
            .unwrap();
        (dir, db, design_task.id, execution.id)
    }

    fn task(db: &WorkDb, id: &str) -> boss_protocol::Task {
        match db.get_work_item(id).unwrap() {
            boss_protocol::WorkItem::Task(task) => task,
            other => panic!("expected task, got {other:?}"),
        }
    }

    fn submit(
        db: &WorkDb,
        design_task_id: &str,
        execution_id: &str,
        plan: &ProjectPlan,
        key: &str,
    ) -> boss_protocol::WorkerProposal {
        let payload = ProjectPlanProposalPayload {
            design_task_id: design_task_id.to_owned(),
            submitted_execution_id: execution_id.to_owned(),
            pr_url: Some("https://github.com/o/r/pull/7".to_owned()),
            pr_head_sha: Some("head-1".to_owned()),
            plan: plan.clone(),
        };
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &db.get_execution(execution_id).unwrap().work_item_id,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: key,
        })
        .unwrap()
        .unwrap()
        .proposal
    }

    #[test]
    fn migration_creates_current_plan_projection() {
        let (_dir, db) = crate::test_support::open_db();
        let count: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'project_plan_proposals'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn latest_valid_plan_replaces_the_prior_plan_and_binds_pr_head() {
        let (_dir, db, design_task_id, execution_id) = fixture();
        let first = submit(&db, &design_task_id, &execution_id, &plan("First"), "plan-1");
        assert_eq!(first.state, ProposalState::Applied);
        let stored = db.project_plan_for_design_task(&design_task_id).unwrap().unwrap();
        assert_eq!(stored.plan, plan("First"));
        assert_eq!(stored.plan.entries[0].title, "First");
        assert_eq!(stored.pr_head_sha.as_deref(), Some("head-1"));
        assert_eq!(stored.pr_url.as_deref(), Some("https://github.com/o/r/pull/7"));

        let second = submit(&db, &design_task_id, &execution_id, &plan("Second"), "plan-2");
        assert_eq!(second.state, ProposalState::Applied);
        let stored = db.project_plan_for_design_task(&design_task_id).unwrap().unwrap();
        assert_eq!(stored.plan, plan("Second"));
        assert_eq!(stored.plan.entries[0].title, "Second");
        let first_after = db.find_worker_proposal(&first.id).unwrap().unwrap();
        assert_eq!(first_after.state, ProposalState::Superseded);
    }

    #[test]
    fn invalid_replacement_is_rejected_and_leaves_latest_valid_plan_untouched() {
        let (_dir, db, design_task_id, execution_id) = fixture();
        submit(&db, &design_task_id, &execution_id, &plan("Valid"), "plan-1");
        let mut invalid = plan("Invalid");
        invalid.entries[0].deliverables = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        let rejected = submit(&db, &design_task_id, &execution_id, &invalid, "plan-2");
        assert_eq!(rejected.state, ProposalState::Rejected);
        assert!(
            rejected
                .decision_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("major deliverables exceeds limit of 3"))
        );
        let stored = db.project_plan_for_design_task(&design_task_id).unwrap().unwrap();
        assert_eq!(stored.plan.entries[0].title, "Valid");
    }

    #[test]
    fn project_lookup_returns_the_current_design_plan() {
        let (_dir, db, design_task_id, execution_id) = fixture();
        let project_id = task(&db, &design_task_id).project_id.unwrap();
        submit(&db, &design_task_id, &execution_id, &plan("Lookup"), "plan-1");
        let stored = db.project_plan_for_project(&project_id).unwrap().unwrap();
        assert_eq!(stored.plan.entries[0].title, "Lookup");
    }

    #[test]
    fn entry_title_may_not_duplicate_the_design_task() {
        let (_dir, db, design_task_id, execution_id) = fixture();
        let design_name = task(&db, &design_task_id).name;
        let rejected = submit(&db, &design_task_id, &execution_id, &plan(&design_name), "plan-1");
        assert_eq!(rejected.state, ProposalState::Rejected);
        assert!(
            rejected
                .decision_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("duplicates existing task")),
            "{:?}",
            rejected.decision_reason
        );
    }

    #[test]
    fn edge_to_existing_task_is_accepted_by_storage_validation() {
        let (_dir, db, design_task_id, execution_id) = fixture();
        let project_id = task(&db, &design_task_id).project_id.unwrap();
        let existing = db
            .create_task(
                boss_protocol::CreateTaskInput::builder()
                    .product_id(task(&db, &design_task_id).product_id)
                    .project_id(project_id)
                    .name("Existing task")
                    .build(),
            )
            .unwrap();
        let mut with_edge = plan("Depends on existing");
        with_edge.edges.push(ProposedEdge {
            dependent: "Depends on existing".to_owned(),
            prerequisite: existing.id,
        });
        let proposal = submit(&db, &design_task_id, &execution_id, &with_edge, "plan-1");
        assert_eq!(proposal.state, ProposalState::Applied);
    }
    #[test]
    fn repeated_replacements_can_restore_an_earlier_plan_without_spending_the_cap() {
        let (_dir, db, design, execution) = fixture();
        for index in 0..12 {
            let title = if index % 2 == 0 { "A" } else { "B" };
            let proposal = submit(&db, &design, &execution, &plan(title), &format!("plan-{index}"));
            assert_eq!(proposal.state, ProposalState::Applied);
            assert_eq!(
                db.project_plan_for_design_task(&design).unwrap().unwrap().plan,
                plan(title)
            );
        }
    }

    #[test]
    fn design_revision_uses_the_design_identity_and_supersedes_its_plan() {
        let (_dir, db, design, execution) = fixture();
        let first = submit(&db, &design, &execution, &plan("Original"), "original");
        let revision = db
            .create_task(
                boss_protocol::CreateTaskInput::builder()
                    .product_id(task(&db, &design).product_id)
                    .project_id(task(&db, &design).project_id.unwrap())
                    .name("Revise design")
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
                params![revision.id, design],
            )
            .unwrap();
        let revision_execution = db
            .create_execution(
                crate::CreateExecutionInput::builder()
                    .work_item_id(revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let context = db.project_plan_validation_context(&revision_execution.id).unwrap();
        assert_eq!(context.design_task_id, design);
        assert_eq!(context.pr_head_sha.as_deref(), Some("head-1"));
        let updated = submit(&db, &design, &revision_execution.id, &plan("Updated"), "updated");
        assert_eq!(updated.state, ProposalState::Applied);
        assert_eq!(
            db.find_worker_proposal(&first.id).unwrap().unwrap().state,
            ProposalState::Superseded
        );
    }

    #[test]
    fn cycle_through_another_project_is_rejected_at_submission() {
        let (_dir, db, design, execution) = fixture();
        let owner = task(&db, &design);
        let other = db
            .create_project(CreateProjectInput {
                product_id: owner.product_id.clone(),
                name: "Other".into(),
                description: None,
                goal: None,
                autostart: false,
                no_design_task: true,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let make_task = |name: &str, project: String| {
            db.create_task(
                boss_protocol::CreateTaskInput::builder()
                    .product_id(owner.product_id.clone())
                    .project_id(project)
                    .name(name)
                    .build(),
            )
            .unwrap()
        };
        let e = make_task("E", owner.project_id.clone().unwrap());
        let f = make_task("F", owner.project_id.unwrap());
        let x = make_task("X", other.id);
        for (dependent, prerequisite) in [(&e.id, &x.id), (&x.id, &f.id)] {
            db.add_dependency(boss_protocol::AddDependencyInput {
                dependent: dependent.clone(),
                prerequisite: prerequisite.clone(),
                relation: None,
            })
            .unwrap();
        }
        let mut cyclic = plan("N");
        cyclic.edges = vec![
            ProposedEdge {
                dependent: "N".into(),
                prerequisite: e.id,
            },
            ProposedEdge {
                dependent: f.id,
                prerequisite: "N".into(),
            },
        ];
        let rejected = submit(&db, &design, &execution, &cyclic, "cycle");
        assert_eq!(rejected.state, ProposalState::Rejected);
        assert!(rejected.decision_reason.unwrap().contains("dependency cycle"));
        assert!(db.project_plan_for_design_task(&design).unwrap().is_none());
    }
}
