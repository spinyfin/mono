use super::*;
use crate::project_plans::ChangedBreakdown;
use boss_protocol::{
    CreateTaskInput, EffortLevel, PlanEntryContinuation, ProjectPlan, ProjectPlanEntry, ProposedEdge, TaskKind,
    TaskStatus,
};

const DESIGN_PR: &str = "https://github.com/o/r/pull/7";
const CORRECTION_PR: &str = "https://github.com/o/r/pull/5864";
const SECOND_PR: &str = "https://github.com/o/r/pull/5900";

fn entry(id: &str, title: &str) -> ProjectPlanEntry {
    ProjectPlanEntry {
        target_repo_remote_url: None,
        handle: Some(id.to_owned()),
        id: Some(id.to_owned()),
        title: title.to_owned(),
        kind: TaskKind::ProjectTask,
        deliverables: vec!["Ship it".to_owned()],
        likely_changed_files: vec!["src/lib.rs".to_owned()],
        estimated_changed_files: 1,
        estimated_changed_lines: 100,
        generated_deletions: None,
        effort: EffortLevel::Small,
        reasoning: "One reviewable unit.".to_owned(),
        description: format!("Implement {title}."),
        ordinal: None,
        deferred: false,
    }
}

fn idless(handle: Option<&str>, title: &str) -> ProjectPlanEntry {
    let mut e = entry(title, title);
    e.id = None;
    e.handle = handle.map(str::to_owned);
    e
}

fn graph(entries: Vec<ProjectPlanEntry>, edges: Vec<ProposedEdge>) -> ProjectPlan {
    ProjectPlan {
        entries,
        edges,
        merge_order_hints: vec![],
        confidence: Default::default(),
        notes: "One bounded unit per entry.".to_owned(),
    }
}

/// Scaled-down 5700/5864 shape: two unchanged, one small edit, one rename,
/// one replaced by two, one new.
fn original_plan() -> ProjectPlan {
    graph(
        vec![
            entry("keep-a", "Keep storage"),
            entry("keep-b", "Keep CLI"),
            entry("edit", "Fix the importer"),
            entry("rename", "Clean leftover flags"),
            entry("replace", "Delete generated files"),
        ],
        vec![ProposedEdge {
            dependent: "replace".into(),
            prerequisite: "keep-a".into(),
        }],
    )
}

fn corrected_plan() -> ProjectPlan {
    let mut edit = entry("edit", "Fix the importer");
    edit.description = "Fix the importer without dropping live callers.".to_owned();
    graph(
        vec![
            entry("keep-a", "Keep storage"),
            entry("keep-b", "Keep CLI"),
            edit,
            entry("rename", "Clean core flags"),
            entry("replace-a", "Delete generated Rust files"),
            entry("replace-b", "Delete generated Swift files"),
            entry("new", "Cover remaining flags"),
        ],
        vec![ProposedEdge {
            dependent: "replace-a".into(),
            prerequisite: "keep-a".into(),
        }],
    )
}

fn materialize(db: &WorkDb, design: &str, plan: &ProjectPlan) {
    let owner = task(db, design);
    let project_id = owner.project_id.clone().expect("design is in a project");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_path = ?2, design_doc_repo_remote_url = ?3 WHERE id = ?1",
            params![project_id, "docs/design.md", "https://github.com/o/r"],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks
             SET doc_path = COALESCE(doc_path, ?2),
                 doc_repo_remote_url = COALESCE(doc_repo_remote_url, ?3)
             WHERE id = ?1",
            params![design, "docs/design.md", "https://github.com/o/r"],
        )
        .unwrap();
    for (index, entry) in plan.entries.iter().enumerate() {
        if db
            .list_tasks(&owner.product_id, Some(&project_id), None, false)
            .unwrap()
            .iter()
            .any(|task| task.name == entry.title)
        {
            continue;
        }
        let projected = boss_engine_planner_validation::plan_projection::project_entry(entry, index);
        db.create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id.clone())
                .project_id(project_id.clone())
                .name(entry.title.clone())
                .description(projected.description)
                .effort_level(entry.effort)
                .autostart(false)
                .build(),
        )
        .unwrap();
    }
    for edge in &plan.edges {
        let dependent = task_named(db, &project_id, title_of(plan, &edge.dependent));
        let prerequisite = task_named(db, &project_id, title_of(plan, &edge.prerequisite));
        db.add_dependency(boss_protocol::AddDependencyInput {
            dependent: dependent.id,
            prerequisite: prerequisite.id,
            relation: None,
        })
        .unwrap();
    }
    db.record_applied_project_plan(design, &project_id, plan, Some(DESIGN_PR), Some("head-1"))
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET review_status = 'approved' WHERE design_task_id = ?1",
            [design],
        )
        .unwrap();
}

fn title_of<'a>(plan: &'a ProjectPlan, alias: &'a str) -> &'a str {
    plan.entries
        .iter()
        .find(|entry| {
            entry.id.as_deref() == Some(alias) || entry.handle.as_deref() == Some(alias) || entry.title.trim() == alias
        })
        .map(|entry| entry.title.as_str())
        .unwrap_or(alias)
}

fn task_named(db: &WorkDb, project_id: &str, name: &str) -> boss_protocol::Task {
    let id: String = {
        let conn = db.connect().unwrap();
        conn.query_row(
            "SELECT id FROM tasks WHERE project_id = ?1 AND name = ?2 AND deleted_at IS NULL
             ORDER BY created_at, id LIMIT 1",
            params![project_id, name],
            |row| row.get(0),
        )
        .unwrap_or_else(|err| panic!("task `{name}` in project `{project_id}`: {err}"))
    };
    task(db, &id)
}

fn project_id(db: &WorkDb, design: &str) -> String {
    task(db, design).project_id.expect("design is in a project")
}

fn open_followup(db: &WorkDb, design: &str, name: &str, pr_url: &str) -> (String, String) {
    let owner = task(db, design);
    let followup = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(owner.project_id.unwrap())
                .name(name)
                .description(format!("Post-merge review findings. See {DESIGN_PR}"))
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, pr_head_sha = 'corr-head' WHERE id = ?1",
            params![followup.id, pr_url],
        )
        .unwrap();
    let execution = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(followup.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    (followup.id, execution.id)
}

/// A recorded review follow-up starts through the production claim path.
fn start_followup_from_design(db: &WorkDb, design: &str, name: &str, pr_url: &str) -> (String, String) {
    let owner = task(db, design);
    let followup = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(owner.project_id.unwrap())
                .name(name)
                .description(format!("Post-merge review findings. See {DESIGN_PR}"))
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, pr_head_sha = 'corr-head' WHERE id = ?1",
            params![followup.id, pr_url],
        )
        .unwrap();
    let execution = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(followup.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    record_review_origin(db, &followup.id, DESIGN_PR);
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        crate::DispatchClaimOutcome::Won
    );
    (followup.id, execution.id)
}

fn submit_correction(
    db: &WorkDb,
    design: &str,
    execution_id: &str,
    plan: &ProjectPlan,
    continues: Vec<PlanEntryContinuation>,
    pr_url: &str,
    key: &str,
) -> boss_protocol::WorkerProposal {
    try_submit_correction(db, design, execution_id, plan, continues, pr_url, key).unwrap()
}

fn try_submit_correction(
    db: &WorkDb,
    design: &str,
    execution_id: &str,
    plan: &ProjectPlan,
    continues: Vec<PlanEntryContinuation>,
    pr_url: &str,
    key: &str,
) -> anyhow::Result<boss_protocol::WorkerProposal> {
    let payload = ProjectPlanProposalPayload {
        design_task_id: design.to_owned(),
        submitted_execution_id: execution_id.to_owned(),
        pr_url: Some(pr_url.to_owned()),
        pr_head_sha: Some("corr-head".to_owned()),
        plan: plan.clone(),
        continues,
    };
    Ok(db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &db.get_execution(execution_id).unwrap().work_item_id,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: key,
        })?
        .unwrap()
        .proposal)
}

fn hold_reason(db: &WorkDb, task_id: &str) -> Option<String> {
    crate::project_plans::hold_reason_for_task(&db.connect().unwrap(), task_id).unwrap()
}

fn hold_count(db: &WorkDb) -> i64 {
    db.connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM project_plan_holds", [], |row| row.get(0))
        .unwrap()
}

fn merge_correction(db: &WorkDb, followup: &str, pr_url: &str) {
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [followup])
        .unwrap();
    db.mark_chore_pr_merged(followup, pr_url).unwrap();
}

fn status_of(db: &WorkDb, project_id: &str, name: &str) -> TaskStatus {
    task_named(db, project_id, name).status
}

fn audit_mentions_pr(db: &WorkDb, task_id: &str, pr_url: &str) -> bool {
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit
             WHERE work_item_id = ?1 AND basis LIKE ?2",
            params![task_id, format!("plan_correction {pr_url}%")],
            |row| row.get(0),
        )
        .unwrap();
    count > 0
}

fn seeded() -> (tempfile::TempDir, WorkDb, String, String, String) {
    let (_dir, db, design, execution) = fixture();
    let first = submit(&db, &design, &execution, &original_plan(), "plan-1");
    assert_eq!(first.state, ProposalState::Applied);
    materialize(&db, &design, &original_plan());
    let project = project_id(&db, &design);
    (_dir, db, design, execution, project)
}

#[test]
fn correction_holds_touched_unstarted_tasks_and_applies_on_merge() {
    let (_dir, db, design, _, project) = seeded();
    let (followup, follow_exec) = open_followup(&db, &design, "Correct the plan", CORRECTION_PR);
    let submitted = submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "corr-1",
    );
    assert_eq!(submitted.state, ProposalState::Applied);
    assert!(
        submitted
            .decision_reason
            .as_deref()
            .unwrap_or("")
            .contains("updates 2 tasks, adds 3, archives 1"),
        "{:?}",
        submitted.decision_reason
    );
    assert_eq!(
        crate::project_plans::correction_summary_for_work_item(&db.connect().unwrap(), &followup)
            .unwrap()
            .as_deref(),
        Some("updates 2 tasks, adds 3, archives 1")
    );

    let keep_a = task_named(&db, &project, "Keep storage");
    let keep_b = task_named(&db, &project, "Keep CLI");
    let edit = task_named(&db, &project, "Fix the importer");
    let rename = task_named(&db, &project, "Clean leftover flags");
    let replace = task_named(&db, &project, "Delete generated files");
    assert!(
        hold_reason(&db, &keep_a.id).is_none(),
        "untouched tasks keep dispatching"
    );
    assert!(hold_reason(&db, &keep_b.id).is_none());
    let reason = hold_reason(&db, &edit.id).expect("touched unstarted task waits");
    assert!(reason.contains("PR #5864"), "{reason}");
    assert_eq!(hold_reason(&db, &rename.id).as_deref(), Some(reason.as_str()));
    assert_eq!(hold_reason(&db, &replace.id).as_deref(), Some(reason.as_str()));

    merge_correction(&db, &followup, CORRECTION_PR);
    assert_eq!(hold_count(&db), 0);
    assert!(
        task_named(&db, &project, "Fix the importer")
            .description
            .starts_with("Fix the importer without dropping live callers.")
    );
    assert_eq!(status_of(&db, &project, "Clean core flags"), TaskStatus::Todo);
    assert_eq!(status_of(&db, &project, "Delete generated files"), TaskStatus::Archived);
    assert_eq!(
        task_named(&db, &project, "Delete generated files")
            .archived_reason
            .as_deref()
            .unwrap_or(""),
        "Dropped from the implementation plan on PR #5864"
    );
    assert_eq!(
        status_of(&db, &project, "Delete generated Rust files"),
        TaskStatus::Blocked
    );
    assert_eq!(
        status_of(&db, &project, "Delete generated Swift files"),
        TaskStatus::Todo
    );
    assert_eq!(status_of(&db, &project, "Cover remaining flags"), TaskStatus::Todo);
    assert!(audit_mentions_pr(
        &db,
        &task_named(&db, &project, "Fix the importer").id,
        CORRECTION_PR
    ));
    let rust = task_named(&db, &project, "Delete generated Rust files");
    let storage = task_named(&db, &project, "Keep storage");
    let blocked: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_item_dependencies
             WHERE dependent_id = ?1 AND prerequisite_id = ?2 AND relation = 'blocks'",
            params![rust.id, storage.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(blocked, 1);
}

#[test]
fn identical_resubmission_does_not_hold_or_change_tasks() {
    let (_dir, db, design, _, project) = seeded();
    let (followup, follow_exec) = open_followup(&db, &design, "Doc-only follow-up", CORRECTION_PR);
    let submitted = submit_correction(
        &db,
        &design,
        &follow_exec,
        &original_plan(),
        vec![],
        CORRECTION_PR,
        "same",
    );
    assert_eq!(submitted.state, ProposalState::Applied);
    assert_eq!(hold_count(&db), 0);
    assert!(
        crate::project_plans::correction_summary_for_work_item(&db.connect().unwrap(), &followup)
            .unwrap()
            .is_none()
    );
    assert_ne!(
        task_named(&db, &project, "Delete generated files").status,
        TaskStatus::Archived
    );
}

#[test]
fn closing_the_correction_without_merging_releases_holds() {
    let (_dir, db, design, _, project) = seeded();
    let original_description = task_named(&db, &project, "Fix the importer").description;
    let (followup, follow_exec) = open_followup(&db, &design, "Abandoned correction", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "corr-close",
    );
    assert!(hold_count(&db) > 0);
    db.mark_chore_pr_closed_unmerged(&followup, CORRECTION_PR).unwrap();
    assert_eq!(hold_count(&db), 0);
    assert_ne!(
        task_named(&db, &project, "Delete generated files").status,
        TaskStatus::Archived
    );
    assert_eq!(
        task_named(&db, &project, "Fix the importer").description,
        original_description
    );
}

#[test]
fn a_second_correction_diffs_against_the_applied_snapshot() {
    let (_dir, db, design, _, project) = seeded();
    let (first, first_exec) = open_followup(&db, &design, "First correction", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &first_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "first",
    );
    merge_correction(&db, &first, CORRECTION_PR);

    let mut next = corrected_plan();
    next.entries[6].description = "Cover the remaining 33 flags.".to_owned();
    let (second, second_exec) = open_followup(&db, &design, "Second correction", SECOND_PR);
    let submitted = submit_correction(&db, &design, &second_exec, &next, vec![], SECOND_PR, "second");
    assert_eq!(submitted.state, ProposalState::Applied);
    let covered = task_named(&db, &project, "Cover remaining flags");
    assert!(hold_reason(&db, &covered.id).unwrap_or_default().contains("PR #5900"));
    assert!(hold_reason(&db, &task_named(&db, &project, "Keep storage").id).is_none());
    merge_correction(&db, &second, SECOND_PR);
    assert!(
        task_named(&db, &project, "Cover remaining flags")
            .description
            .starts_with("Cover the remaining 33 flags.")
    );
}

#[test]
fn hand_edited_unstarted_task_is_not_overwritten() {
    let (_dir, db, design, _, project) = seeded();
    let edit = task_named(&db, &project, "Fix the importer");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET name = 'Importer (owner rewrite)' WHERE id = ?1",
            [&edit.id],
        )
        .unwrap();
    let (followup, follow_exec) = open_followup(&db, &design, "Correct after edit", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "hand",
    );
    merge_correction(&db, &followup, CORRECTION_PR);
    let after = task(&db, &edit.id);
    assert_eq!(after.name, "Importer (owner rewrite)");
    assert_eq!(after.description, edit.description);
    let question = open_question(&db, &design);
    assert!(
        question.question.text.contains("left unchanged"),
        "{}",
        question.question.text
    );
    assert!(
        question
            .question
            .explanation
            .contains("Title now: Importer (owner rewrite)")
    );
    assert!(
        question
            .question
            .explanation
            .contains("not started, and kept as a person left it")
    );
}

#[test]
fn running_task_is_left_alone_and_raised_as_a_decision() {
    let (_dir, db, design, _, project) = seeded();
    let edit = task_named(&db, &project, "Fix the importer");
    db.create_execution(
        crate::CreateExecutionInput::builder()
            .work_item_id(edit.id.clone())
            .kind(ExecutionKind::TaskImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();
    let (followup, follow_exec) = open_followup(&db, &design, "Correct while running", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "run",
    );
    assert!(hold_reason(&db, &edit.id).is_none());
    merge_correction(&db, &followup, CORRECTION_PR);
    assert_eq!(task(&db, &edit.id).description, edit.description);
    assert!(open_question(&db, &design).question.explanation.contains("running"));
}

#[test]
fn open_pr_is_left_alone_and_raised_as_a_decision() {
    let (_dir, db, design, _, project) = seeded();
    let rename = task_named(&db, &project, "Clean leftover flags");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/11', status = 'in_review' WHERE id = ?1",
            [&rename.id],
        )
        .unwrap();
    let (followup, follow_exec) = open_followup(&db, &design, "Correct with open PR", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "pr",
    );
    assert!(hold_reason(&db, &rename.id).is_none());
    merge_correction(&db, &followup, CORRECTION_PR);
    assert_eq!(task(&db, &rename.id).name, "Clean leftover flags");
    let explanation = open_question(&db, &design).question.explanation;
    assert!(explanation.contains("has an open pull request"), "{explanation}");
    assert!(
        explanation.contains("Title proposed: Clean core flags"),
        "{explanation}"
    );
}

#[test]
fn applying_the_same_merged_correction_twice_is_a_no_op() {
    let (_dir, db, design, _, project) = seeded();
    let (followup, follow_exec) = open_followup(&db, &design, "Correct once", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "once",
    );
    merge_correction(&db, &followup, CORRECTION_PR);
    let created: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE project_id = ?1 AND name = 'Cover remaining flags' AND deleted_at IS NULL",
            [&project],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(created, 1);
    db.mark_chore_pr_merged(&followup, CORRECTION_PR).unwrap();
    let created_again: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE project_id = ?1 AND name = 'Cover remaining flags' AND deleted_at IS NULL",
            [&project],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(created_again, 1);
}

#[test]
fn idless_plan_requires_continues_and_applies_the_mapping() {
    let (_dir, db, design, execution) = fixture();
    let old = graph(
        vec![
            idless(Some("cleanup-a"), "Clean flags A"),
            idless(None, "Remove leftover files"),
        ],
        vec![],
    );
    assert_eq!(
        submit(&db, &design, &execution, &old, "old").state,
        ProposalState::Applied
    );
    materialize(&db, &design, &old);
    let project = project_id(&db, &design);
    let new = graph(
        vec![
            entry("cleanup-core", "Clean core flags"),
            entry("remove-files", "Remove leftover generated files"),
        ],
        vec![],
    );
    let (_followup, follow_exec) = open_followup(&db, &design, "Idless correction", CORRECTION_PR);
    let refused = submit_correction(&db, &design, &follow_exec, &new, vec![], CORRECTION_PR, "no-map");
    assert_eq!(refused.state, ProposalState::Rejected);
    assert!(
        refused
            .decision_reason
            .as_deref()
            .unwrap_or("")
            .contains("does not guess"),
        "{:?}",
        refused.decision_reason
    );

    let continues = vec![
        PlanEntryContinuation {
            new: "cleanup-core".into(),
            previous: "cleanup-a".into(),
        },
        PlanEntryContinuation {
            new: "remove-files".into(),
            previous: "Remove leftover files".into(),
        },
    ];
    let accepted = submit_correction(&db, &design, &follow_exec, &new, continues, CORRECTION_PR, "mapped");
    assert_eq!(accepted.state, ProposalState::Applied);
    let cleanup = task_named(&db, &project, "Clean flags A");
    assert!(hold_reason(&db, &cleanup.id).is_some());
    merge_correction(
        &db,
        &db.get_execution(&follow_exec).unwrap().work_item_id,
        CORRECTION_PR,
    );
    assert_eq!(status_of(&db, &project, "Clean core flags"), TaskStatus::Todo);
    assert_eq!(
        status_of(&db, &project, "Remove leftover generated files"),
        TaskStatus::Todo
    );
}

#[test]
fn extra_continues_are_rejected_when_the_stored_plan_has_ids() {
    let (_dir, db, design, _, _) = seeded();
    let (_followup, follow_exec) = open_followup(&db, &design, "Bad continues", CORRECTION_PR);
    let refused = submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![PlanEntryContinuation {
            new: "edit".into(),
            previous: "edit".into(),
        }],
        CORRECTION_PR,
        "extra",
    );
    assert_eq!(refused.state, ProposalState::Rejected);
    assert!(
        refused
            .decision_reason
            .as_deref()
            .unwrap_or("")
            .contains("omit continues"),
        "{:?}",
        refused.decision_reason
    );
}

#[test]
fn a_correction_of_an_id_bearing_plan_refuses_an_entry_without_an_id() {
    let (_dir, db, design, _, _) = seeded();
    let (_followup, follow_exec) = open_followup(&db, &design, "Missing ids", CORRECTION_PR);
    let mut plan = corrected_plan();
    plan.entries[0].id = None;
    let refused = submit_correction(&db, &design, &follow_exec, &plan, vec![], CORRECTION_PR, "no-id");
    assert_eq!(refused.state, ProposalState::Rejected);
    assert!(
        refused
            .decision_reason
            .as_deref()
            .unwrap_or("")
            .contains("keep those ids"),
        "{:?}",
        refused.decision_reason
    );
}

#[test]
fn a_partial_continues_list_refuses_an_unlisted_matching_entry() {
    let (_dir, db, design, execution) = fixture();
    let old = graph(
        vec![
            idless(Some("cleanup"), "Clean flags"),
            idless(Some("docs"), "Tidy the docs"),
        ],
        vec![],
    );
    assert_eq!(
        submit(&db, &design, &execution, &old, "old").state,
        ProposalState::Applied
    );
    materialize(&db, &design, &old);
    let new = graph(
        vec![
            entry("cleanup-core", "Clean core flags"),
            idless(Some("docs"), "Rewrite the docs"),
        ],
        vec![],
    );
    let refused = submit_correction(
        &db,
        &design,
        &open_followup(&db, &design, "Partial continues", CORRECTION_PR).1,
        &new,
        vec![PlanEntryContinuation {
            new: "cleanup-core".into(),
            previous: "cleanup".into(),
        }],
        CORRECTION_PR,
        "partial",
    );
    assert_eq!(refused.state, ProposalState::Rejected);
    assert!(
        refused
            .decision_reason
            .as_deref()
            .unwrap_or("")
            .contains("state the continuation explicitly"),
        "{:?}",
        refused.decision_reason
    );
}

fn changed_breakdown() -> Vec<ChangedBreakdown> {
    let base = original_plan().render_markdown();
    let head = format!("{base}\n### One more row\n");
    vec![ChangedBreakdown {
        path: "docs/design.md".into(),
        base,
        head,
    }]
}

fn refusal(db: &WorkDb, execution: &str, changed: &[ChangedBreakdown]) -> Option<String> {
    db.refuse_project_plan_breakdown_without_plan(execution, CORRECTION_PR, "corr-head", changed)
        .unwrap()
}

#[test]
fn breakdown_change_without_a_submitted_plan_is_refused() {
    let (_dir, db, design, _, _) = seeded();
    let (_followup, follow_exec) = open_followup(&db, &design, "Changed the doc only", CORRECTION_PR);
    assert!(refusal(&db, &follow_exec, &[]).is_none());
    let reason = refusal(&db, &follow_exec, &changed_breakdown()).expect("changed breakdown without a plan");
    assert!(reason.contains("without an updated plan"), "{reason}");
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "then-submit",
    );
    assert!(refusal(&db, &follow_exec, &changed_breakdown()).is_none());
}

#[test]
fn unsubmitted_correction_is_released_when_the_pr_does_not_change_the_breakdown() {
    let (_dir, db, design, _, project) = seeded();
    let keep = task_named(&db, &project, "Keep storage");
    let (followup, follow_exec) = start_followup_from_design(&db, &design, "Doc-only follow-up", CORRECTION_PR);
    assert!(
        hold_reason(&db, &keep.id).is_some(),
        "starting the follow-up holds unstarted mapped tasks"
    );
    assert!(refusal(&db, &follow_exec, &[]).is_none());
    assert!(hold_reason(&db, &keep.id).is_none());
    assert_eq!(hold_count(&db), 0);
    let open: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT correction_work_item_id FROM project_plan_proposals WHERE design_task_id = ?1",
            [&design],
            |row| row.get(0),
        )
        .unwrap();
    assert!(open.is_none());
    assert_eq!(task(&db, &followup).pr_url.as_deref(), Some(CORRECTION_PR));
}

#[test]
fn kill_switch_off_skips_apply_and_rejects_follow_up_plans() {
    let (_dir, db, design, _, project) = seeded();
    let (followup, follow_exec) = open_followup(&db, &design, "Correction then off", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "before-off",
    );
    assert!(hold_count(&db) > 0);
    db.set_project_plan_correction(false).unwrap();
    merge_correction(&db, &followup, CORRECTION_PR);
    assert_ne!(status_of(&db, &project, "Delete generated files"), TaskStatus::Archived);
}

fn open_question(db: &WorkDb, design: &str) -> boss_protocol::OperatorQuestionRecord {
    db.list_operator_questions(design)
        .unwrap()
        .into_iter()
        .find(|record| record.status == boss_protocol::OperatorQuestionStatus::Open)
        .expect("an open plan-correction decision")
}

fn answer(db: &WorkDb, question_id: &str, choice: &str) -> crate::OperatorAnswerOutcome {
    db.answer_operator_question_with(
        question_id,
        boss_protocol::OperatorAnswer::MultipleChoice { value: choice.into() },
        &crate::pr_state::StaticPrStateChecker(crate::PrOpenState::Open),
    )
    .unwrap()
}

fn execute(db: &WorkDb, sql: &str, id: &str) {
    db.connect().unwrap().execute(sql, [id]).unwrap();
}

fn count(db: &WorkDb, sql: &str) -> i64 {
    db.connect().unwrap().query_row(sql, [], |row| row.get(0)).unwrap()
}

fn tasks_named(db: &WorkDb, name: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE name = ?1 AND deleted_at IS NULL",
            [name],
            |row| row.get(0),
        )
        .unwrap()
}

/// Every task the task `id` waits on, by name.
fn waits_on(db: &WorkDb, id: &str) -> Vec<String> {
    let conn = db.connect().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT t.name FROM work_item_dependencies d JOIN tasks t ON t.id = d.prerequisite_id
             WHERE d.dependent_id = ?1 AND d.relation = 'blocks' ORDER BY t.name",
        )
        .unwrap();
    stmt.query_map([id], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn run_task(db: &WorkDb, task_id: &str, status: ExecutionStatus) -> String {
    db.create_execution(
        crate::CreateExecutionInput::builder()
            .work_item_id(task_id.to_owned())
            .kind(ExecutionKind::TaskImplementation)
            .status(status)
            .build(),
    )
    .unwrap()
    .id
}

/// Open a follow-up, submit `plan` from it and merge it.
fn correct(db: &WorkDb, design: &str, plan: &ProjectPlan, pr_url: &str) -> String {
    let (followup, execution) = open_followup(db, design, &format!("Correction {pr_url}"), pr_url);
    let submitted = submit_correction(db, design, &execution, plan, vec![], pr_url, pr_url);
    assert_eq!(
        submitted.state,
        ProposalState::Applied,
        "{:?}",
        submitted.decision_reason
    );
    merge_correction(db, &followup, pr_url);
    followup
}

#[test]
fn decision_stays_open_after_merge_and_each_choice_does_what_it_says() {
    let (_dir, db, design, _, project) = seeded();
    let edit = task_named(&db, &project, "Fix the importer");
    run_task(&db, &edit.id, ExecutionStatus::Running);
    let rename = task_named(&db, &project, "Clean leftover flags");
    execute(
        &db,
        "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/11', status = 'in_review' WHERE id = ?1",
        &rename.id,
    );
    let replace = task_named(&db, &project, "Delete generated files");
    execute(
        &db,
        "UPDATE tasks SET description = 'Owner wording.' WHERE id = ?1",
        &replace.id,
    );
    let followup = correct(&db, &design, &corrected_plan(), CORRECTION_PR);
    assert_ne!(status_of(&db, &project, "Delete generated files"), TaskStatus::Archived);
    assert_eq!(task(&db, &followup).status, TaskStatus::Done);

    // One card at a time; answering each raises the next.
    let mut answered = Vec::new();
    for _ in 0..3 {
        let question = open_question(&db, &design);
        let explanation = question.question.explanation.clone();
        for field in [
            "Title now:",
            "Title proposed:",
            "Description now:",
            "Description proposed:",
            "Priority now:",
            "Priority proposed:",
            "Waits on now:",
            "Waits on proposed:",
        ] {
            assert!(explanation.contains(field), "{field} missing: {explanation}");
        }
        let id = question.question.id.clone();
        if explanation.contains("Title now: Fix the importer") {
            assert!(explanation.contains("running"), "{explanation}");
            let note = answer(&db, &id, "Tell the agent")
                .agent_note
                .expect("note for the agent");
            assert_eq!(note.work_item_id, edit.id);
            assert!(note.text.contains("without dropping live callers"), "{}", note.text);
            answered.push("tell");
        } else if explanation.contains("Title now: Clean leftover flags") {
            let before = count(&db, "SELECT COUNT(*) FROM tasks WHERE kind = 'revision'");
            answer(&db, &id, "Revise the PR");
            assert_eq!(
                count(&db, "SELECT COUNT(*) FROM tasks WHERE kind = 'revision'"),
                before + 1
            );
            answered.push("revise");
        } else {
            answer(&db, &id, "Add a follow-up");
            assert_eq!(tasks_named(&db, "Apply plan correction: Delete generated files"), 1);
            answered.push("follow-up");
        }
    }
    answered.sort_unstable();
    assert_eq!(answered, ["follow-up", "revise", "tell"]);
    assert!(
        db.list_operator_questions(&design)
            .unwrap()
            .iter()
            .all(|record| record.status != boss_protocol::OperatorQuestionStatus::Open)
    );
}

#[test]
fn choosing_nothing_leaves_the_work_alone() {
    let (_dir, db, design, _, project) = seeded();
    let edit = task_named(&db, &project, "Fix the importer");
    execute(
        &db,
        "UPDATE tasks SET description = 'Owner wording.' WHERE id = ?1",
        &edit.id,
    );
    correct(&db, &design, &corrected_plan(), CORRECTION_PR);
    let before = count(&db, "SELECT COUNT(*) FROM tasks");
    let outcome = answer(&db, &open_question(&db, &design).question.id, "Nothing");
    assert!(outcome.agent_note.is_none());
    assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), before);
    assert_eq!(task(&db, &edit.id).description, "Owner wording.");
}

#[test]
fn owner_edits_survive_later_corrections() {
    let (_dir, db, design, _, project) = seeded();
    let edit = task_named(&db, &project, "Fix the importer");
    execute(
        &db,
        "UPDATE tasks SET description = 'Owner wording.', priority = 'high' WHERE id = ?1",
        &edit.id,
    );
    let mut unrelated = original_plan();
    unrelated.entries[1].description = "Keep the CLI, and its help text.".to_owned();
    correct(&db, &design, &unrelated, CORRECTION_PR);

    let mut touching = unrelated.clone();
    touching.entries[2].description = "Fix the importer differently.".to_owned();
    correct(&db, &design, &touching, SECOND_PR);

    let after = task(&db, &edit.id);
    assert_eq!(after.description, "Owner wording.");
    assert_eq!(after.priority, "high");
    assert!(
        open_question(&db, &design)
            .question
            .explanation
            .contains("Fix the importer differently.")
    );
}

fn dependent_in_another_project(db: &WorkDb, design: &str, prerequisite: &str) -> String {
    let product_id = task(db, design).product_id;
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product_id.clone(),
            name: "Other project".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let dependent = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id)
                .project_id(project.id)
                .name("Use the generated output")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prerequisite.to_owned(),
        relation: None,
    })
    .unwrap();
    dependent.id
}

#[test]
fn outside_dependent_moves_to_the_replacement() {
    let (_dir, db, design, _, project) = seeded();
    let replace = task_named(&db, &project, "Delete generated files");
    let outside = dependent_in_another_project(&db, &design, &replace.id);
    let mut plan = corrected_plan();
    plan.edges.push(ProposedEdge {
        dependent: outside.clone(),
        prerequisite: "replace-a".into(),
    });
    correct(&db, &design, &plan, CORRECTION_PR);
    assert_eq!(waits_on(&db, &outside), ["Delete generated Rust files"]);
    assert_eq!(task(&db, &outside).status, TaskStatus::Blocked);
    assert_eq!(status_of(&db, &project, "Delete generated files"), TaskStatus::Archived);
    assert!(waits_on(&db, &replace.id).is_empty(), "old edges of a dropped entry go");
}

#[test]
fn outside_dependent_with_no_replacement_stays_blocked_and_is_raised() {
    let (_dir, db, design, _, project) = seeded();
    let replace = task_named(&db, &project, "Delete generated files");
    let outside = dependent_in_another_project(&db, &design, &replace.id);
    correct(&db, &design, &corrected_plan(), CORRECTION_PR);
    assert_eq!(waits_on(&db, &outside), ["Delete generated files"]);
    assert_eq!(task(&db, &outside).status, TaskStatus::Blocked);
    assert!(
        hold_reason(&db, &replace.id).is_some(),
        "the dropped task is not dispatched"
    );
    assert!(
        open_question(&db, &design)
            .question
            .explanation
            .contains("which the plan no longer contains")
    );
}

#[test]
fn running_dependent_keeps_its_prerequisites() {
    let (_dir, db, design, _, project) = seeded();
    let edit = task_named(&db, &project, "Fix the importer");
    run_task(&db, &edit.id, ExecutionStatus::Running);
    let mut plan = original_plan();
    plan.edges.push(ProposedEdge {
        dependent: "edit".into(),
        prerequisite: "keep-b".into(),
    });
    correct(&db, &design, &plan, CORRECTION_PR);
    assert!(waits_on(&db, &edit.id).is_empty());
    let explanation = open_question(&db, &design).question.explanation;
    assert!(explanation.contains("Waits on proposed: Keep CLI"), "{explanation}");
}

#[test]
fn idless_plan_keeps_the_edges_of_a_running_task_and_changes_nothing_else() {
    let (_dir, db, design, execution) = fixture();
    let mut old = graph(
        vec![idless(Some("a"), "Clean flags A"), idless(Some("b"), "Clean flags B")],
        vec![ProposedEdge {
            dependent: "b".into(),
            prerequisite: "a".into(),
        }],
    );
    submit(&db, &design, &execution, &old, "old");
    materialize(&db, &design, &old);
    let project = project_id(&db, &design);
    let first = task_named(&db, &project, "Clean flags A");
    run_task(&db, &first.id, ExecutionStatus::Running);

    let continues: Vec<PlanEntryContinuation> = [("new-a", "a"), ("new-b", "b")]
        .into_iter()
        .map(|(new, previous)| PlanEntryContinuation {
            new: new.into(),
            previous: previous.into(),
        })
        .collect();
    old.entries[0].id = Some("new-a".into());
    old.entries[0].handle = Some("new-a".into());
    old.entries[1].id = Some("new-b".into());
    old.entries[1].handle = Some("new-b".into());
    old.edges = vec![ProposedEdge {
        dependent: "new-b".into(),
        prerequisite: "new-a".into(),
    }];
    let original_description = task_named(&db, &project, "Clean flags B").description;
    let (followup, follow_exec) = open_followup(&db, &design, "Add ids", CORRECTION_PR);
    let submitted = submit_correction(&db, &design, &follow_exec, &old, continues, CORRECTION_PR, "ids");
    assert_eq!(submitted.state, ProposalState::Applied);
    assert_eq!(hold_count(&db), 0, "identical entries under new ids hold nothing");
    merge_correction(&db, &followup, CORRECTION_PR);

    let second = task_named(&db, &project, "Clean flags B");
    assert_eq!(waits_on(&db, &second.id), ["Clean flags A"]);
    assert_eq!(second.description, original_description);
    assert!(db.list_operator_questions(&design).unwrap().is_empty());
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM project_plan_entry_tasks WHERE entry_key IN ('id:new-a', 'id:new-b')"
        ),
        2,
        "mappings move to the new ids"
    );
}

#[test]
fn only_one_correction_can_be_open() {
    let (_dir, db, design, _, project) = seeded();
    let (first, first_exec) = open_followup(&db, &design, "First", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &first_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "first",
    );
    let held = hold_count(&db);
    let (second, second_exec) = open_followup(&db, &design, "Second", SECOND_PR);
    for (key, plan) in [("other", corrected_plan()), ("unchanged", original_plan())] {
        let refused = submit_correction(&db, &design, &second_exec, &plan, vec![], SECOND_PR, key);
        assert_eq!(refused.state, ProposalState::Rejected, "{key}");
        let reason = refused.decision_reason.unwrap_or_default();
        assert!(reason.contains("PR #5864"), "{reason}");
        assert_eq!(hold_count(&db), held);
    }
    db.mark_chore_pr_closed_unmerged(&second, SECOND_PR).unwrap();
    assert_eq!(hold_count(&db), held, "closing the refused PR leaves the first open");
    merge_correction(&db, &first, CORRECTION_PR);
    assert_eq!(status_of(&db, &project, "Delete generated files"), TaskStatus::Archived);

    let (_third, third_exec) = open_followup(&db, &design, "Third", "https://github.com/o/r/pull/5901");
    let mut next = corrected_plan();
    next.entries[0].description = "Keep storage, carefully.".to_owned();
    let accepted = submit_correction(
        &db,
        &design,
        &third_exec,
        &next,
        vec![],
        "https://github.com/o/r/pull/5901",
        "third",
    );
    assert_eq!(accepted.state, ProposalState::Applied);
}

#[test]
fn unstarted_tasks_wait_from_the_moment_a_correction_opens() {
    let (_dir, db, design, _, project) = seeded();
    let edit = task_named(&db, &project, "Fix the importer");
    let keep = task_named(&db, &project, "Keep CLI");
    let ready = run_task(&db, &edit.id, ExecutionStatus::Ready);
    let dispatchable = |db: &WorkDb| db.list_ready_executions().unwrap().iter().any(|e| e.id == ready);
    assert!(dispatchable(&db));

    let (followup, follow_exec) = open_followup(&db, &design, "Open then submit", CORRECTION_PR);
    refusal(&db, &follow_exec, &changed_breakdown()).expect("refused");
    assert!(hold_reason(&db, &edit.id).is_some());
    assert!(
        hold_reason(&db, &keep.id).is_some(),
        "nothing is known to be unaffected yet"
    );
    assert!(!dispatchable(&db));

    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "open-then",
    );
    assert!(hold_reason(&db, &keep.id).is_none(), "untouched tasks are released");
    assert!(hold_reason(&db, &edit.id).is_some());
    assert!(!dispatchable(&db));

    merge_correction(&db, &followup, CORRECTION_PR);
    assert!(dispatchable(&db));
    assert!(
        task(&db, &edit.id)
            .description
            .starts_with("Fix the importer without dropping live callers.")
    );
}

#[test]
fn every_projected_field_of_an_entry_is_applied() {
    let (_dir, db, design, _, project) = seeded();
    let keep = task_named(&db, &project, "Keep storage");
    let cli = task_named(&db, &project, "Keep CLI");
    let mut plan = original_plan();
    plan.entries[0].deliverables = vec!["Also migrate the rows".to_owned()];
    plan.entries[0].likely_changed_files = vec!["src/storage.rs".to_owned()];
    plan.entries[1].kind = TaskKind::Investigation;
    plan.entries[1].deferred = true;
    correct(&db, &design, &plan, CORRECTION_PR);

    let description = task(&db, &keep.id).description;
    assert!(description.contains("Also migrate the rows"), "{description}");
    assert!(description.contains("src/storage.rs"), "{description}");
    let cli = task(&db, &cli.id);
    assert_eq!(cli.kind, TaskKind::Investigation);
    assert!(cli.deferred);
}

#[test]
fn entries_for_another_products_repository_are_filed_there() {
    let (_dir, db, design, _, project) = seeded();
    let repo = "https://github.com/o/other";
    let other = crate::test_support::create_test_product_with_repo(&db, "Other", Some(repo));
    let mut plan = original_plan();
    plan.entries[0].target_repo_remote_url = Some(repo.to_owned());
    let mut added = entry("added", "Update the other repository");
    added.target_repo_remote_url = Some(repo.to_owned());
    plan.entries.push(added);
    // The replaced entry waits on the moved one, so its edge must follow.
    let replace = task_named(&db, &project, "Delete generated files");
    correct(&db, &design, &plan, CORRECTION_PR);

    let moved = db.list_chores(&other.id, None, false).unwrap();
    let mut names: Vec<&str> = moved.iter().map(|task| task.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["Keep storage", "Update the other repository"]);
    assert_eq!(status_of(&db, &project, "Keep storage"), TaskStatus::Archived);
    assert_eq!(waits_on(&db, &replace.id), ["Keep storage"]);
    let new_id = moved
        .iter()
        .find(|task| task.name == "Keep storage")
        .unwrap()
        .id
        .clone();
    let blocks: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_item_dependencies WHERE dependent_id = ?1 AND prerequisite_id = ?2",
            params![replace.id, new_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(blocks, 1);
}

#[test]
fn a_parked_entry_keeps_its_park_when_moved_to_another_product() {
    let (_dir, db, design, _, project) = seeded();
    let keep = task_named(&db, &project, "Keep storage");
    db.park_work_item_as_actor(&keep.id, true, Some("later"), "human")
        .unwrap();
    let repo = "https://github.com/o/other";
    let other = crate::test_support::create_test_product_with_repo(&db, "Other parked", Some(repo));
    let mut plan = original_plan();
    plan.entries[0].target_repo_remote_url = Some(repo.to_owned());
    correct(&db, &design, &plan, CORRECTION_PR);

    let moved = db.list_chores(&other.id, None, false).unwrap();
    let new_keep = moved
        .iter()
        .find(|task| task.name == "Keep storage")
        .expect("moved Keep storage");
    assert!(new_keep.is_parked(), "{new_keep:?}");
    assert_eq!(status_of(&db, &project, "Keep storage"), TaskStatus::Archived);
}

#[test]
fn a_move_repoints_every_outside_dependent_onto_the_new_task() {
    let (_dir, db, design, _, project) = seeded();
    let keep = task_named(&db, &project, "Keep storage");
    let owner = task(&db, &design);
    let outside = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(project.clone())
                .name("Outside waiter")
                .description("Waits on planned storage.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: keep.id.clone(),
        relation: None,
    })
    .unwrap();
    let repo = "https://github.com/o/other";
    let other = crate::test_support::create_test_product_with_repo(&db, "Other outside", Some(repo));
    let mut plan = original_plan();
    plan.entries[0].target_repo_remote_url = Some(repo.to_owned());
    correct(&db, &design, &plan, CORRECTION_PR);

    let new_id = db
        .list_chores(&other.id, None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.name == "Keep storage")
        .expect("moved Keep storage")
        .id;
    let blocks: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_item_dependencies WHERE dependent_id = ?1 AND prerequisite_id = ?2",
            params![outside.id, new_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(blocks, 1);
    let stale: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_item_dependencies WHERE dependent_id = ?1 AND prerequisite_id = ?2",
            params![outside.id, keep.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale, 0);
}

#[test]
fn a_keep_gating_hold_ends_when_the_outside_dependency_is_removed() {
    let (_dir, db, design, _, project) = seeded();
    let replace = task_named(&db, &project, "Delete generated files");
    let owner = task(&db, &design);
    let outside = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(project.clone())
                .name("Outside waiter")
                .description("Waits on generated-file cleanup.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: replace.id.clone(),
        relation: None,
    })
    .unwrap();
    correct(&db, &design, &corrected_plan(), CORRECTION_PR);
    assert!(
        hold_reason(&db, &replace.id)
            .unwrap_or_default()
            .contains("other work still waits"),
        "{:?}",
        hold_reason(&db, &replace.id)
    );
    assert_ne!(task(&db, &replace.id).status, TaskStatus::Archived);
    db.remove_dependency(boss_protocol::RemoveDependencyInput {
        dependent: outside.id,
        prerequisite: replace.id.clone(),
        relation: None,
        reason: None,
    })
    .unwrap();
    assert!(hold_reason(&db, &replace.id).is_none());
    assert_eq!(task(&db, &replace.id).status, TaskStatus::Archived);
}

#[test]
fn unchanged_followup_preserves_keep_gating_hold() {
    let (_dir, db, design, _, project) = seeded();
    let replace = task_named(&db, &project, "Delete generated files");
    let owner = task(&db, &design);
    let outside = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(project.clone())
                .name("Outside waiter")
                .description("Waits on generated-file cleanup.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: replace.id.clone(),
        relation: None,
    })
    .unwrap();
    correct(&db, &design, &corrected_plan(), CORRECTION_PR);
    assert!(hold_reason(&db, &replace.id).is_some());

    let (_followup, follow_exec) =
        start_followup_from_design(&db, &design, "Doc-only follow-up", "https://github.com/o/r/pull/43");
    assert!(refusal(&db, &follow_exec, &[]).is_none());

    assert!(
        hold_reason(&db, &replace.id)
            .unwrap_or_default()
            .contains("other work still waits"),
        "releasing an unchanged follow-up must keep the keep-gating hold: {:?}",
        hold_reason(&db, &replace.id)
    );
    assert_ne!(task(&db, &replace.id).status, TaskStatus::Archived);
}

#[test]
fn answering_nothing_on_outside_waiter_keeps_hold_and_edge() {
    let (_dir, db, design, _, project) = seeded();
    let replace = task_named(&db, &project, "Delete generated files");
    let owner = task(&db, &design);
    let outside = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(project.clone())
                .name("Outside waiter")
                .description("Waits on generated-file cleanup.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: replace.id.clone(),
        relation: None,
    })
    .unwrap();
    correct(&db, &design, &corrected_plan(), CORRECTION_PR);

    let question = open_question(&db, &design);
    assert!(
        question
            .question
            .explanation
            .contains("makes this task wait on it instead of the dropped prerequisite"),
        "{}",
        question.question.explanation
    );
    assert!(
        question
            .question
            .explanation
            .contains("The dropped prerequisite stays held and this task keeps waiting on it"),
        "{}",
        question.question.explanation
    );

    answer(&db, &question.question.id, "Nothing");
    assert!(hold_reason(&db, &replace.id).is_some());
    assert_ne!(task(&db, &replace.id).status, TaskStatus::Archived);
    assert_eq!(waits_on(&db, &outside.id), ["Delete generated files"]);
    assert_eq!(task(&db, &outside.id).status, TaskStatus::Blocked);
}

#[test]
fn answering_follow_up_on_outside_waiter_repoints_wait_and_settles_only_its_hold() {
    let (_dir, db, design, _, project) = seeded();
    let replace = task_named(&db, &project, "Delete generated files");
    let keep = task_named(&db, &project, "Keep storage");
    let owner = task(&db, &design);
    let outside = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id.clone())
                .project_id(project.clone())
                .name("Outside waiter")
                .description("Waits on generated-file cleanup.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: replace.id.clone(),
        relation: None,
    })
    .unwrap();
    correct(&db, &design, &corrected_plan(), CORRECTION_PR);

    // Seed a separate keep-gating hold belonging to another design task that
    // the same outside waiter also depends on; answering the first design's
    // card must not settle the other design's hold.
    let other_design = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(project.clone())
                .name("Other design")
                .description("Another approved design.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: keep.id.clone(),
        relation: None,
    })
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO project_plan_holds (task_id, design_task_id, correction_work_item_id, pr_url, reason)
             VALUES (?1, ?2, ?2, ?3, 'other design keep-gating hold')",
            params![keep.id, other_design.id, CORRECTION_PR],
        )
        .unwrap();

    let question = open_question(&db, &design);
    answer(&db, &question.question.id, "Add a follow-up");

    assert!(hold_reason(&db, &replace.id).is_none());
    assert_eq!(task(&db, &replace.id).status, TaskStatus::Archived);
    assert_eq!(
        hold_reason(&db, &keep.id).as_deref(),
        Some("other design keep-gating hold"),
        "answering one design's card must not settle another design's keep-gating hold"
    );
    assert_ne!(task(&db, &keep.id).status, TaskStatus::Archived);

    let deps = waits_on(&db, &outside.id);
    assert!(
        deps.iter().any(|name| name == "Apply plan correction: Outside waiter"),
        "outside waiter must wait on the created follow-up: {deps:?}"
    );
    assert!(
        !deps.iter().any(|name| name == "Delete generated files"),
        "outside waiter must stop waiting on the dropped prerequisite: {deps:?}"
    );
    assert_eq!(task(&db, &outside.id).status, TaskStatus::Blocked);
}

#[test]
fn removing_dependency_with_switch_off_does_not_settle_keep_gating_hold() {
    let (_dir, db, design, _, project) = seeded();
    let replace = task_named(&db, &project, "Delete generated files");
    let owner = task(&db, &design);
    let outside = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(project.clone())
                .name("Outside waiter")
                .description("Waits on generated-file cleanup.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: replace.id.clone(),
        relation: None,
    })
    .unwrap();
    correct(&db, &design, &corrected_plan(), CORRECTION_PR);
    assert!(hold_reason(&db, &replace.id).is_some());

    db.set_project_plan_correction(false).unwrap();
    db.remove_dependency(boss_protocol::RemoveDependencyInput {
        dependent: outside.id,
        prerequisite: replace.id.clone(),
        relation: None,
        reason: None,
    })
    .unwrap();

    assert!(hold_reason(&db, &replace.id).is_some());
    assert_ne!(task(&db, &replace.id).status, TaskStatus::Archived);
}

#[test]
fn outside_waiter_proposed_dependencies_include_unrelated_prerequisites() {
    let (_dir, db, design, _, project) = seeded();
    let keep = task_named(&db, &project, "Keep storage");
    let owner = task(&db, &design);
    let unrelated = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id.clone())
                .project_id(project.clone())
                .name("Unrelated prerequisite")
                .description("Must stay in Waits on proposed.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let outside = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(project.clone())
                .name("Outside running waiter")
                .description("Waits on both planned storage and an unrelated task.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: keep.id.clone(),
        relation: None,
    })
    .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: outside.id.clone(),
        prerequisite: unrelated.id.clone(),
        relation: None,
    })
    .unwrap();
    run_task(&db, &outside.id, ExecutionStatus::Running);

    let repo = "https://github.com/o/other";
    let _other = crate::test_support::create_test_product_with_repo(&db, "Other outside dep", Some(repo));
    let mut plan = original_plan();
    plan.entries[0].target_repo_remote_url = Some(repo.to_owned());
    correct(&db, &design, &plan, CORRECTION_PR);

    let explanation = open_question(&db, &design).question.explanation;
    assert!(
        explanation.contains("Waits on proposed: Keep storage; Unrelated prerequisite"),
        "{explanation}"
    );
}

#[test]
fn an_interrupted_merge_applies_exactly_once_after_restart() {
    let (dir, db, design, _, project) = seeded();
    let rename = task_named(&db, &project, "Clean leftover flags");
    execute(
        &db,
        "UPDATE tasks SET description = 'Owner wording.' WHERE id = ?1",
        &rename.id,
    );
    let (followup, follow_exec) = open_followup(&db, &design, "Interrupted", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "interrupted",
    );
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER interrupt_apply BEFORE INSERT ON project_plan_correction_decisions
             BEGIN SELECT RAISE(ABORT, 'interrupted'); END;",
        )
        .unwrap();
    execute(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &followup);
    db.mark_chore_pr_merged(&followup, CORRECTION_PR).unwrap();
    assert_eq!(task(&db, &followup).status, TaskStatus::Done);
    assert_eq!(tasks_named(&db, "Cover remaining flags"), 0);
    assert!(hold_count(&db) > 0);
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER interrupt_apply;")
        .unwrap();
    drop(db);

    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    db.mark_chore_pr_merged(&followup, CORRECTION_PR).unwrap();
    db.mark_chore_pr_merged(&followup, CORRECTION_PR).unwrap();
    db.reconcile_open_project_plan_corrections(false).unwrap();
    for name in [
        "Cover remaining flags",
        "Delete generated Rust files",
        "Delete generated Swift files",
    ] {
        assert_eq!(tasks_named(&db, name), 1, "{name}");
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM project_plan_correction_decisions"), 1);
    assert_eq!(db.list_operator_questions(&design).unwrap().len(), 1);
    let edit = task_named(&db, &project, "Fix the importer");
    let history: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE work_item_id = ?1 AND basis LIKE 'plan_correction %'",
            [&edit.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(history >= 1);
    db.mark_chore_pr_merged(&followup, CORRECTION_PR).unwrap();
    let after: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE work_item_id = ?1 AND basis LIKE 'plan_correction %'",
            [&edit.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after, history);
}

#[test]
fn finished_and_parked_tasks_are_kept_for_changed_and_dropped_entries() {
    for (finished, parked) in [
        ("Fix the importer", "Delete generated files"),
        ("Delete generated files", "Fix the importer"),
    ] {
        let (_dir, db, design, _, project) = seeded();
        let done = task_named(&db, &project, finished);
        execute(
            &db,
            "UPDATE tasks SET status = 'done', completed_at = '1' WHERE id = ?1",
            &done.id,
        );
        let waiting = task_named(&db, &project, parked);
        db.park_work_item_as_actor(&waiting.id, true, Some("later"), "human")
            .unwrap();
        correct(&db, &design, &corrected_plan(), CORRECTION_PR);

        let done_after = task(&db, &done.id);
        assert_eq!(done_after.status, TaskStatus::Done, "{finished}");
        assert_eq!(done_after.description, done.description, "{finished}");
        let waiting_after = task(&db, &waiting.id);
        assert!(waiting_after.is_parked(), "{parked} stays parked");
        assert_ne!(waiting_after.status, TaskStatus::Archived, "{parked}");
    }
}

#[test]
fn follow_up_plan_is_rejected_with_the_switch_off() {
    let (_dir, db, design, _, _) = seeded();
    db.set_project_plan_correction(false).unwrap();
    let (_followup, follow_exec) = open_followup(&db, &design, "Switched off", CORRECTION_PR);
    let refused = try_submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "off",
    );
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(hold_count(&db), 0);
}

/// A second populated design in the same project.
fn second_design(db: &WorkDb, design: &str) -> String {
    let owner = task(db, design);
    let other = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id)
                .project_id(owner.project_id.unwrap())
                .name("Second design")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let pr = "https://github.com/o/r/pull/20";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'design', pr_url = ?2, pr_head_sha = 'corr-head' WHERE id = ?1",
            params![other.id, pr],
        )
        .unwrap();
    let execution = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(other.id.clone())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let plan = graph(vec![entry("ui", "Draw the panel")], vec![]);
    let submitted = submit_correction(db, &other.id, &execution.id, &plan, vec![], pr, "second-design");
    assert_eq!(
        submitted.state,
        ProposalState::Applied,
        "{:?}",
        submitted.decision_reason
    );
    materialize(db, &other.id, &plan);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET applied_pr_url = ?2 WHERE design_task_id = ?1",
            params![other.id, pr],
        )
        .unwrap();
    other.id
}

#[test]
fn a_follow_up_binds_to_the_design_it_names_and_is_refused_when_ambiguous() {
    let (_dir, db, design, _, _) = seeded();
    let other = second_design(&db, &design);
    let (followup, follow_exec) = open_followup(&db, &design, "Which design?", CORRECTION_PR);
    execute(
        &db,
        "UPDATE tasks SET description = 'No design specified' WHERE id = ?1",
        &followup,
    );
    let refused = try_submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "ambiguous",
    );
    let reason = refused.expect_err("ambiguous").to_string();
    assert!(reason.contains("2 designs"), "{reason}");
    let unidentified = vec![ChangedBreakdown {
        path: "docs/unrelated.md".into(),
        base: "no headings".to_owned(),
        head: "still none".to_owned(),
    }];
    assert!(
        refusal(&db, &follow_exec, &unidentified).is_none(),
        "unrelated paths do not belong to either approved design"
    );

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET description = ?2 WHERE id = ?1",
            params![followup, format!("Findings on {DESIGN_PR}")],
        )
        .unwrap();
    let accepted = submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "named",
    );
    assert_eq!(accepted.state, ProposalState::Applied, "{:?}", accepted.decision_reason);
    let corrected: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT design_task_id FROM project_plan_proposals WHERE correction_work_item_id = ?1",
            [&followup],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(corrected, design);
    assert_ne!(corrected, other);
}

#[test]
fn a_correction_whose_task_is_deleted_or_archived_releases_its_holds() {
    for delete in [true, false] {
        let (_dir, db, design, _, project) = seeded();
        let original_description = task_named(&db, &project, "Fix the importer").description;
        let (followup, follow_exec) = open_followup(&db, &design, "Gone", CORRECTION_PR);
        submit_correction(
            &db,
            &design,
            &follow_exec,
            &corrected_plan(),
            vec![],
            CORRECTION_PR,
            "gone",
        );
        execute(&db, "UPDATE tasks SET pr_url = NULL WHERE id = ?1", &followup);
        if delete {
            db.delete_work_item(&followup).unwrap();
        } else {
            execute(&db, "UPDATE tasks SET status = 'archived' WHERE id = ?1", &followup);
        }
        db.reconcile_open_project_plan_corrections(false).unwrap();
        assert_eq!(hold_count(&db), 0, "delete={delete}");
        assert_eq!(
            task_named(&db, &project, "Fix the importer").description,
            original_description
        );
        let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
        assert_eq!(stored.plan, original_plan(), "delete={delete}");
    }
}

#[test]
fn a_merged_plan_that_no_longer_matches_is_raised_to_the_owner() {
    let (_dir, db, design, _, project) = seeded();
    let (followup, follow_exec) = open_followup(&db, &design, "Mismatch", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "mismatch",
    );
    execute(
        &db,
        r#"UPDATE project_plan_proposals SET continues_json = '[{"new":"nope","previous":"nope"}]'
           WHERE design_task_id = ?1"#,
        &design,
    );
    merge_correction(&db, &followup, CORRECTION_PR);
    assert_eq!(hold_count(&db), 0);
    assert_ne!(status_of(&db, &project, "Delete generated files"), TaskStatus::Archived);
    assert!(
        db.list_attention_items_for_work_item(&design)
            .unwrap()
            .iter()
            .any(|item| item.body_markdown.contains("could not be matched"))
    );
}

#[test]
fn a_correction_merged_while_switched_off_is_settled_when_switched_on() {
    let (_dir, db, design, _, project) = seeded();
    let (followup, follow_exec) = open_followup(&db, &design, "Off then on", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &follow_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "off-on",
    );
    db.set_project_plan_correction(false).unwrap();
    merge_correction(&db, &followup, CORRECTION_PR);
    db.set_project_plan_correction(true).unwrap();
    db.reconcile_open_project_plan_corrections(false).unwrap();
    assert_eq!(hold_count(&db), 0);
    assert_eq!(status_of(&db, &project, "Delete generated files"), TaskStatus::Archived);
}

// --- Review of a correction plan -----------------------------------------

/// A completed design, and a follow-up whose correction is in editorial review.
fn correction_in_review() -> (tempfile::TempDir, WorkDb, String, String, String, String) {
    let (dir, db, design, execution, project) = seeded();
    execute(
        &db,
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        &execution,
    );
    execute(&db, "UPDATE tasks SET status = 'done' WHERE id = ?1", &design);
    let (followup, follow_exec) = open_followup(&db, &design, "Reviewed correction", CORRECTION_PR);
    let payload = ProjectPlanProposalPayload {
        design_task_id: design.clone(),
        submitted_execution_id: follow_exec.clone(),
        pr_url: Some(CORRECTION_PR.to_owned()),
        pr_head_sha: Some("corr-head".to_owned()),
        plan: corrected_plan(),
        continues: vec![],
    };
    let submitted = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &follow_exec,
                work_item_id: &followup,
                kind: ProposalKind::ProjectPlan,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "reviewed",
            },
            ProposalApplyFlags::default().with_background_coordinator(true),
        )
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(
        submitted.state,
        ProposalState::Applied,
        "{:?}",
        submitted.decision_reason
    );
    (dir, db, design, followup, follow_exec, project)
}

fn merge_reviewed(db: &WorkDb, followup: &str, head: &str) {
    execute(db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", followup);
    db.observe_chore_pr_merged_with_plan_gate_at_head(followup, CORRECTION_PR, Some(head), true)
        .unwrap();
}

fn resolve_review(db: &WorkDb, design: &str, resolution: boss_protocol::GatekeeperResolution) {
    let binding = claim_review_event(db, design);
    db.resolve_structured_gatekeeper_event(&binding, &review_outcome("Reviewed."), resolution)
        .unwrap();
}

fn verdict(
    verdict: boss_protocol::ProjectPlanReviewVerdict,
    findings: Vec<String>,
) -> boss_protocol::GatekeeperResolution {
    boss_protocol::GatekeeperResolution::ProjectPlanReview {
        verdict,
        findings,
        question: None,
    }
}

fn applied(db: &WorkDb, project: &str) -> bool {
    status_of(db, project, "Delete generated files") == TaskStatus::Archived
}

#[test]
fn a_correction_with_requested_changes_is_not_applied_at_merge() {
    let (_dir, db, design, followup, _, project) = correction_in_review();
    resolve_review(
        &db,
        &design,
        verdict(
            boss_protocol::ProjectPlanReviewVerdict::RequestChanges,
            vec!["Split the new entry.".to_owned()],
        ),
    );
    merge_reviewed(&db, &followup, "corr-head");
    assert!(!applied(&db, &project));
    assert!(hold_count(&db) > 0);
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(
        stored.review.status,
        boss_protocol::ProjectPlanReviewStatus::ChangesRequested
    );
    assert!(
        db.list_attention_items_for_work_item(&design)
            .unwrap()
            .iter()
            .any(|item| item.body_markdown.contains("has not been approved"))
    );
}

#[test]
fn a_correction_merged_during_review_applies_once_approved() {
    let (_dir, db, design, followup, _, project) = correction_in_review();
    merge_reviewed(&db, &followup, "corr-head");
    assert!(!applied(&db, &project), "review has not approved it yet");
    resolve_review(
        &db,
        &design,
        verdict(boss_protocol::ProjectPlanReviewVerdict::Approve, vec![]),
    );
    assert!(applied(&db, &project));
    assert_eq!(hold_count(&db), 0);
}

#[test]
fn an_approved_correction_applies_at_merge() {
    let (_dir, db, design, followup, _, project) = correction_in_review();
    resolve_review(
        &db,
        &design,
        verdict(boss_protocol::ProjectPlanReviewVerdict::Approve, vec![]),
    );
    merge_reviewed(&db, &followup, "corr-head");
    assert!(applied(&db, &project));
}

#[test]
fn merge_signoff_of_a_correction_follows_the_correcting_pr() {
    let (_dir, db, design, followup, _, project) = correction_in_review();
    resolve_review(
        &db,
        &design,
        boss_protocol::GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: Some("One bounded unit each.".to_owned()),
            scope_decisions: vec![],
        },
    );
    let (proposal_id, head) = match db
        .preflight_design_plan_merge_signoff(&followup, CORRECTION_PR, true, true)
        .unwrap()
    {
        crate::project_plans::DesignPlanMergePreflight::RequiresPinnedApproval {
            proposal_id,
            reviewed_head_sha,
        } => (proposal_id, reviewed_head_sha),
        other => panic!("expected a pinned approval, got {other:?}"),
    };
    assert_eq!(head.as_str(), "corr-head");
    assert_eq!(
        db.record_design_plan_merge_approval(&followup, &proposal_id, CORRECTION_PR, &head, "review_merge")
            .unwrap(),
        crate::project_plans::DesignPlanMergeApprovalOutcome::Complete
    );
    assert!(!applied(&db, &project));
    merge_reviewed(&db, &followup, &head);
    assert!(applied(&db, &project));
}

#[test]
fn a_revision_that_submits_the_correction_stays_on_the_root_card() {
    let (_dir, db, design, execution, project) = seeded();
    execute(
        &db,
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        &execution,
    );
    execute(&db, "UPDATE tasks SET status = 'done' WHERE id = ?1", &design);
    let (followup, _) = open_followup(&db, &design, "Reviewed correction", CORRECTION_PR);
    execute(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &followup);
    let revision = db
        .create_revision_for_trigger(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(followup.clone())
                .description("Resubmit the corrected plan.")
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            boss_protocol::CreationTrigger::DirectRequest {
                actor: "human".into(),
                created_via: "test".into(),
            },
        )
        .unwrap();
    let rev_exec = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let payload = ProjectPlanProposalPayload {
        design_task_id: design.clone(),
        submitted_execution_id: rev_exec.id.clone(),
        pr_url: Some(CORRECTION_PR.to_owned()),
        pr_head_sha: Some("corr-head".to_owned()),
        plan: corrected_plan(),
        continues: vec![],
    };
    let submitted = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &rev_exec.id,
                work_item_id: &revision.id,
                kind: ProposalKind::ProjectPlan,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "revision-submit",
            },
            ProposalApplyFlags::default().with_background_coordinator(true),
        )
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(
        submitted.state,
        ProposalState::Applied,
        "{:?}",
        submitted.decision_reason
    );
    assert!(
        crate::project_plans::correction_summary_for_work_item(&db.connect().unwrap(), &followup)
            .unwrap()
            .is_some()
    );
    match db
        .preflight_design_plan_merge_signoff(&followup, CORRECTION_PR, true, true)
        .unwrap()
    {
        crate::project_plans::DesignPlanMergePreflight::Refused(reason) => {
            assert!(reason.contains("editorial review"), "{reason}");
        }
        other => panic!("expected a refusal while review is pending, got {other:?}"),
    }
    resolve_review(
        &db,
        &design,
        boss_protocol::GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: Some("One bounded unit each.".to_owned()),
            scope_decisions: vec![],
        },
    );
    let (proposal_id, head) = match db
        .preflight_design_plan_merge_signoff(&followup, CORRECTION_PR, true, true)
        .unwrap()
    {
        crate::project_plans::DesignPlanMergePreflight::RequiresPinnedApproval {
            proposal_id,
            reviewed_head_sha,
        } => (proposal_id, reviewed_head_sha),
        other => panic!("expected a pinned approval, got {other:?}"),
    };
    assert_eq!(
        db.record_design_plan_merge_approval(&followup, &proposal_id, CORRECTION_PR, &head, "review_merge")
            .unwrap(),
        crate::project_plans::DesignPlanMergeApprovalOutcome::Complete
    );
    merge_reviewed(&db, &followup, &head);
    assert!(applied(&db, &project));
}

fn submit_reviewed_correction(
    db: &WorkDb,
    design: &str,
    followup: &str,
    execution: &str,
    plan: &ProjectPlan,
    key: &str,
) -> boss_protocol::WorkerProposal {
    let payload = ProjectPlanProposalPayload {
        design_task_id: design.to_owned(),
        submitted_execution_id: execution.to_owned(),
        pr_url: Some(CORRECTION_PR.to_owned()),
        pr_head_sha: Some("corr-head".to_owned()),
        plan: plan.clone(),
        continues: vec![],
    };
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: execution,
            work_item_id: followup,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: key,
        },
        ProposalApplyFlags::default().with_background_coordinator(true),
    )
    .unwrap()
    .unwrap()
    .proposal
}

#[test]
fn one_approved_design_does_not_clear_another_pending_correction_on_the_same_item() {
    let (_dir, db, design_a, _, _) = seeded();
    let design_b = second_design(&db, &design_a);
    for (id, path) in [(&design_a, "docs/a.md"), (&design_b, "docs/b.md")] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET doc_path = ?2, doc_repo_remote_url = 'https://github.com/o/r' WHERE id = ?1",
                params![id, path],
            )
            .unwrap();
    }
    execute(
        &db,
        "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
        &design_a,
    );
    execute(
        &db,
        "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
        &design_b,
    );
    execute(&db, "UPDATE tasks SET status = 'done' WHERE id = ?1", &design_a);
    execute(&db, "UPDATE tasks SET status = 'done' WHERE id = ?1", &design_b);

    let (followup, follow_exec) = open_followup(&db, &design_a, "Correct A and B", CORRECTION_PR);
    let plan_b = graph(vec![entry("ui", "Draw the panel after review")], vec![]);
    let changed = vec![
        ChangedBreakdown {
            path: "docs/a.md".into(),
            base: original_plan().render_markdown(),
            head: format!("{}\n### Extra step\n", original_plan().render_markdown()),
        },
        ChangedBreakdown {
            path: "docs/b.md".into(),
            base: plan_b.render_markdown(),
            head: format!("{}\n### Extra step\n", plan_b.render_markdown()),
        },
    ];
    assert!(refusal(&db, &follow_exec, &changed).is_some());
    let submitted_a = submit_reviewed_correction(
        &db,
        &design_a,
        &followup,
        &follow_exec,
        &corrected_plan(),
        "both-a-pending",
    );
    assert_eq!(
        submitted_a.state,
        ProposalState::Applied,
        "{:?}",
        submitted_a.decision_reason
    );
    assert!(refusal(&db, &follow_exec, &changed).is_some());
    let submitted_b = submit_reviewed_correction(&db, &design_b, &followup, &follow_exec, &plan_b, "both-b-pending");
    assert_eq!(
        submitted_b.state,
        ProposalState::Applied,
        "{:?}",
        submitted_b.decision_reason
    );

    resolve_review(
        &db,
        &design_a,
        verdict(boss_protocol::ProjectPlanReviewVerdict::Approve, vec![]),
    );
    assert_eq!(
        db.project_plan_for_design_task(&design_a)
            .unwrap()
            .unwrap()
            .review
            .status,
        boss_protocol::ProjectPlanReviewStatus::Approved
    );
    assert_eq!(
        db.project_plan_for_design_task(&design_b)
            .unwrap()
            .unwrap()
            .review
            .status,
        boss_protocol::ProjectPlanReviewStatus::Pending
    );

    let completion = db
        .unapproved_project_plan_blocker_for_execution(&follow_exec, true)
        .unwrap();
    assert!(
        completion.is_some(),
        "completion must wait for the still-pending design, got {completion:?}"
    );
    match db
        .preflight_design_plan_merge_signoff(&followup, CORRECTION_PR, true, true)
        .unwrap()
    {
        crate::project_plans::DesignPlanMergePreflight::Refused(reason) => {
            assert!(reason.contains("editorial review"), "{reason}");
        }
        other => panic!("expected merge refusal while one design is pending, got {other:?}"),
    }
    assert!(
        !db.design_plan_merge_signoff_allows_continuation(&followup, CORRECTION_PR, Some("corr-head"), true)
            .unwrap()
    );
    merge_reviewed(&db, &followup, "corr-head");
    assert_eq!(
        tasks_named(&db, "Draw the panel after review"),
        0,
        "the still-pending design must not be applied"
    );
}

#[test]
fn a_card_correcting_two_designs_records_consent_only_for_the_plan_it_showed() {
    use crate::project_plans::{DesignPlanMergeApprovalOutcome, DesignPlanMergePreflight};

    let (_dir, db, design_a, _, _) = seeded();
    let design_b = second_design(&db, &design_a);
    for (id, path) in [(&design_a, "docs/a.md"), (&design_b, "docs/b.md")] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'done', doc_path = ?2, doc_repo_remote_url = 'https://github.com/o/r' WHERE id = ?1",
                params![id, path],
            )
            .unwrap();
        execute(
            &db,
            "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
            id,
        );
    }
    let (followup, follow_exec) = open_followup(&db, &design_a, "Correct A and B", CORRECTION_PR);
    let plan_b = graph(vec![entry("ui", "Draw the panel after review")], vec![]);
    let changed = [
        ("docs/a.md", original_plan().render_markdown()),
        ("docs/b.md", plan_b.render_markdown()),
    ]
    .map(|(path, base)| ChangedBreakdown {
        path: path.into(),
        head: format!("{base}\n### Extra step\n"),
        base,
    });
    for (design, plan, key) in [
        (&design_a, &corrected_plan(), "two-signoff-a"),
        (&design_b, &plan_b, "two-signoff-b"),
    ] {
        assert!(refusal(&db, &follow_exec, &changed).is_some());
        let submitted = submit_reviewed_correction(&db, design, &followup, &follow_exec, plan, key);
        assert_eq!(
            submitted.state,
            ProposalState::Applied,
            "{:?}",
            submitted.decision_reason
        );
    }
    for design in [&design_a, &design_b] {
        resolve_review(
            &db,
            design,
            boss_protocol::GatekeeperResolution::ProjectPlanMergeSignoff {
                size_signoff: true,
                size_note: Some("One bounded unit each.".to_owned()),
                scope_decisions: vec![],
            },
        );
    }
    execute(&db, "UPDATE tasks SET status = 'in_review' WHERE id = ?1", &followup);

    // The plan the card shows, after checking the preflight pins the same one.
    let shown = || {
        let card = task(&db, &followup).design_plan_signoff.expect("signoff on the card");
        match db
            .preflight_design_plan_merge_signoff(&followup, CORRECTION_PR, true, true)
            .unwrap()
        {
            DesignPlanMergePreflight::RequiresPinnedApproval {
                proposal_id,
                reviewed_head_sha,
            } => {
                assert_eq!(card.proposal_id, proposal_id);
                (proposal_id, reviewed_head_sha)
            }
            other => panic!("expected a pinned approval, got {other:?}"),
        }
    };
    let consent = |proposal_id: &str, head: &str| {
        db.record_design_plan_merge_approval(&followup, proposal_id, CORRECTION_PR, head, "review_merge")
            .unwrap()
    };
    let approved = |design: &str| {
        db.project_plan_for_design_task(design)
            .unwrap()
            .unwrap()
            .review
            .merge_approval
            .is_some()
    };
    let may_merge = || {
        db.design_plan_merge_signoff_allows_continuation(&followup, CORRECTION_PR, Some("corr-head"), true)
            .unwrap()
    };
    let (first_design, second) = if design_a < design_b {
        (&design_a, &design_b)
    } else {
        (&design_b, &design_a)
    };

    let (first_proposal, head) = shown();
    assert_eq!(
        consent(&first_proposal, &head),
        DesignPlanMergeApprovalOutcome::FurtherSignoffRequired
    );
    assert!(approved(first_design));
    assert!(!approved(second), "the owner has not seen the second plan");
    assert!(!may_merge());

    let (second_proposal, head) = shown();
    assert_ne!(first_proposal, second_proposal);
    assert_eq!(
        consent(&second_proposal, &head),
        DesignPlanMergeApprovalOutcome::Complete
    );
    assert!(approved(second));
    assert!(may_merge());
}

fn legacy_plan() -> ProjectPlan {
    graph(
        vec![
            idless(Some("cleanup"), "Clean flags"),
            idless(Some("renamed"), "Remove leftover files"),
            idless(Some("lost"), "Tidy the docs"),
        ],
        vec![],
    )
}

fn corrected_legacy_plan() -> ProjectPlan {
    graph(
        vec![
            entry("cleanup", "Clean core flags"),
            entry("renamed", "Remove leftover files"),
            entry("lost", "Rewrite the docs"),
        ],
        vec![],
    )
}

fn continues_legacy() -> Vec<PlanEntryContinuation> {
    ["cleanup", "renamed", "lost"]
        .into_iter()
        .map(|id| PlanEntryContinuation {
            new: id.into(),
            previous: id.into(),
        })
        .collect()
}

struct LegacyIds {
    renamed: String,
    lost: String,
    stranger: String,
}

struct LegacyMaterialized {
    dir: tempfile::TempDir,
    db: WorkDb,
    design: String,
    project: String,
    ids: LegacyIds,
}

/// Submit a plan and create its tasks the way materialization of that era
/// did: tagged with the planner run, with no applied snapshot yet.
fn seed_legacy_materialized() -> LegacyMaterialized {
    let (dir, db, design, execution) = fixture();
    let old = legacy_plan();
    assert_eq!(
        submit(&db, &design, &execution, &old, "old").state,
        ProposalState::Applied
    );
    let project = project_id(&db, &design);
    let product = task(&db, &design).product_id;
    let run = db
        .claim_planner_run(crate::ClaimPlannerRunInput {
            project_id: &project,
            product_id: &product,
            design_task_id: Some(&design),
            caller: "merge_trigger",
        })
        .unwrap()
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE planner_runs SET model = 'project_plan_proposal', outcome = ?2 WHERE id = ?1",
            params![run.id, boss_protocol::PLANNER_OUTCOME_STAGED],
        )
        .unwrap();
    for (index, planned) in old.entries.iter().enumerate() {
        let projected = boss_engine_planner_validation::plan_projection::project_entry(planned, index);
        let created = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product.clone())
                    .project_id(project.clone())
                    .name(projected.name)
                    .description(projected.description)
                    .effort_level(projected.effort)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET planner_run_id = ?2 WHERE id = ?1",
                params![created.id, run.id],
            )
            .unwrap();
    }
    let renamed = task_named(&db, &project, "Remove leftover files").id;
    execute(&db, "UPDATE tasks SET name = 'Owner title' WHERE id = ?1", &renamed);
    let lost = task_named(&db, &project, "Tidy the docs").id;
    execute(
        &db,
        "UPDATE tasks SET name = 'Docs', description = 'Rewritten by the owner' WHERE id = ?1",
        &lost,
    );
    let stranger = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product)
                .project_id(project.clone())
                .name("Tidy the docs")
                .description("Unrelated work.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    execute(
        &db,
        "UPDATE project_plan_proposals SET review_status = 'approved' WHERE design_task_id = ?1",
        &design,
    );
    LegacyMaterialized {
        dir,
        db,
        design,
        project,
        ids: LegacyIds {
            renamed,
            lost,
            stranger: stranger.id,
        },
    }
}

fn submit_legacy_correction(db: &WorkDb, design: &str) -> String {
    let (followup, follow_exec) = open_followup(db, design, "Correct the old plan", CORRECTION_PR);
    let accepted = submit_correction(
        db,
        design,
        &follow_exec,
        &corrected_legacy_plan(),
        continues_legacy(),
        CORRECTION_PR,
        "upgrade",
    );
    assert_eq!(accepted.state, ProposalState::Applied);
    followup
}

fn assert_legacy_correction_applied(seeded: &LegacyMaterialized) {
    assert_eq!(
        status_of(&seeded.db, &seeded.project, "Clean core flags"),
        TaskStatus::Todo
    );
    assert_eq!(task(&seeded.db, &seeded.ids.renamed).name, "Owner title");
    assert_eq!(task(&seeded.db, &seeded.ids.lost).name, "Docs");
    assert_eq!(task(&seeded.db, &seeded.ids.stranger).description, "Unrelated work.");
    let questions = seeded.db.list_operator_questions(&seeded.design).unwrap();
    assert!(
        questions
            .iter()
            .any(|record| record.question.text.contains("left unchanged")),
        "{questions:?}"
    );
}

/// Turn the database back into one written before corrections existed, then
/// reopen it so the migration runs against populated rows.
fn reopen_as_pre_correction(dir: &tempfile::TempDir, db: WorkDb) -> WorkDb {
    let path: String = db
        .connect()
        .unwrap()
        .query_row("SELECT file FROM pragma_database_list WHERE name = 'main'", [], |row| {
            row.get(0)
        })
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS project_plan_correction_opens;
         DROP TABLE project_plan_entry_tasks;
         DROP TABLE project_plan_holds;
         DROP TABLE project_plan_correction_decisions;",
    )
    .unwrap();
    for column in [
        "applied_plan_json",
        "applied_at",
        "applied_pr_url",
        "applied_pr_sha",
        "correction_work_item_id",
        "correction_pr_url",
        "correction_summary",
        "continues_json",
        "correction_merged_pr_url",
        "correction_merged_pr_sha",
        "correction_ended",
    ] {
        conn.execute_batch(&format!("ALTER TABLE project_plan_proposals DROP COLUMN {column}"))
            .unwrap();
    }
    conn.execute(
        "DELETE FROM schema_migrations WHERE id IN (?1, ?2)",
        [
            crate::project_plans::CORRECTION_MIGRATION_ID,
            crate::project_plans::correction::CORRECTION_OPENING_MIGRATION_ID,
        ],
    )
    .unwrap();
    drop(conn);
    drop(db);
    assert!(std::path::Path::new(&path).starts_with(dir.path().canonicalize().unwrap()));
    crate::test_support::open_with_cached_schema(path.into()).unwrap()
}

#[test]
fn a_plan_populated_before_corrections_existed_can_be_corrected() {
    let mut seeded = seed_legacy_materialized();
    let db = reopen_as_pre_correction(&seeded.dir, seeded.db);
    let followup = submit_legacy_correction(&db, &seeded.design);
    merge_correction(&db, &followup, CORRECTION_PR);
    seeded.db = db;
    assert_legacy_correction_applied(&seeded);
}

#[test]
fn a_preexisting_plan_is_bound_lazily_on_the_first_correction() {
    let seeded = seed_legacy_materialized();
    let applied: Option<String> = seeded
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT applied_plan_json FROM project_plan_proposals WHERE design_task_id = ?1",
            [&seeded.design],
            |row| row.get(0),
        )
        .unwrap();
    assert!(applied.is_none());
    let followup = submit_legacy_correction(&seeded.db, &seeded.design);
    merge_correction(&seeded.db, &followup, CORRECTION_PR);
    assert_legacy_correction_applied(&seeded);
}

#[test]
fn an_unidentified_legacy_entry_is_reported_when_counts_do_not_match() {
    let seeded = seed_legacy_materialized();
    seeded
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET plan_json = ?2 WHERE design_task_id = ?1",
            params![
                seeded.design,
                serde_json::to_string(&graph(
                    vec![
                        idless(Some("cleanup"), "Clean flags"),
                        idless(Some("renamed"), "Remove leftover files"),
                        idless(Some("lost"), "Tidy the docs"),
                        idless(Some("ghost"), "Never created"),
                    ],
                    vec![],
                ))
                .unwrap()
            ],
        )
        .unwrap();
    let (followup, follow_exec) = open_followup(&seeded.db, &seeded.design, "Correct with a ghost", CORRECTION_PR);
    let accepted = submit_correction(
        &seeded.db,
        &seeded.design,
        &follow_exec,
        &corrected_legacy_plan(),
        continues_legacy(),
        CORRECTION_PR,
        "ghost",
    );
    assert_eq!(accepted.state, ProposalState::Applied);
    merge_correction(&seeded.db, &followup, CORRECTION_PR);
    assert_eq!(
        status_of(&seeded.db, &seeded.project, "Clean core flags"),
        TaskStatus::Todo
    );
    assert_eq!(task(&seeded.db, &seeded.ids.lost).name, "Docs");
    assert!(
        seeded
            .db
            .list_attention_items_for_work_item(&seeded.design)
            .unwrap()
            .iter()
            .any(|item| item.body_markdown.contains("could not be identified")
                && item.body_markdown.contains("Never created"))
    );
}

mod regression_tests;

fn record_review_origin(db: &WorkDb, task_id: &str, pr_url: &str) {
    let conn = db.connect().unwrap();
    let trigger = boss_protocol::CreationTrigger::ReviewFindings {
        pr: crate::creation_triggers::trigger_pull_request(pr_url),
        review_batch_id: None,
        proposal_id: None,
        review_run_id: None,
        post_merge: true,
    };
    let existing = crate::creation_triggers::load(&conn, &serde_json::to_string(&[task_id]).unwrap()).unwrap();
    if existing.contains_key(task_id) {
        crate::creation_triggers::replace_in_tx(&conn, task_id, &trigger).unwrap();
    } else {
        crate::creation_triggers::record_in_tx(&conn, task_id, Some(&trigger), &crate::now_string()).unwrap();
    }
}
