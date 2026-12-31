use super::*;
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
    for entry in &plan.entries {
        db.create_task(
            CreateTaskInput::builder()
                .product_id(owner.product_id.clone())
                .project_id(project_id.clone())
                .name(entry.title.clone())
                .description(entry.description.clone())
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
                .description("Post-merge review findings.")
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

fn submit_correction(
    db: &WorkDb,
    design: &str,
    execution_id: &str,
    plan: &ProjectPlan,
    continues: Vec<PlanEntryContinuation>,
    pr_url: &str,
    key: &str,
) -> boss_protocol::WorkerProposal {
    let payload = ProjectPlanProposalPayload {
        design_task_id: design.to_owned(),
        submitted_execution_id: execution_id.to_owned(),
        pr_url: Some(pr_url.to_owned()),
        pr_head_sha: Some("corr-head".to_owned()),
        plan: plan.clone(),
        continues,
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
    assert_eq!(
        task_named(&db, &project, "Fix the importer").description,
        "Fix the importer without dropping live callers."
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
        "Implement Fix the importer."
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
    assert_eq!(
        task_named(&db, &project, "Cover remaining flags").description,
        "Cover the remaining 33 flags."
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
    assert_eq!(after.description, "Implement Fix the importer.");
    let questions = db.list_operator_questions(&followup).unwrap();
    assert!(
        questions.iter().any(|q| q.question.text.contains("already under way")
            && q.question.explanation.contains("Importer (owner rewrite)")),
        "{questions:?}"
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
    assert_eq!(task(&db, &edit.id).description, "Implement Fix the importer.");
    assert!(
        db.list_operator_questions(&followup)
            .unwrap()
            .iter()
            .any(|q| q.question.explanation.contains("Work is already under way")),
    );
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
    assert!(
        db.list_operator_questions(&followup)
            .unwrap()
            .iter()
            .any(|q| q.question.explanation.contains("Work is already under way")),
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
fn breakdown_change_without_a_submitted_plan_is_refused() {
    let (_dir, db, design, _, _) = seeded();
    let (_followup, follow_exec) = open_followup(&db, &design, "Changed the doc only", CORRECTION_PR);
    let applied = original_plan().render_markdown();
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&follow_exec, Some(&applied))
            .unwrap()
            .is_none()
    );
    let reason = db
        .refuse_project_plan_breakdown_without_plan(&follow_exec, Some("# different breakdown\n- new row"))
        .unwrap()
        .expect("changed breakdown without a plan is refused");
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
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&follow_exec, Some("# different breakdown\n- new row"))
            .unwrap()
            .is_none()
    );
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
