use super::stored_plan_tests::{plan_entry, store_project_plan_with_review};
use super::*;
use boss_protocol::{
    Confidence, DependencyDirection, ListDependenciesInput, ProjectPlan, ProposedEdge, RequestExecutionInput, Task,
    TaskStatus,
};

struct Steps;
impl PopulatorSteps for Steps {}

fn plan(repository: Option<&str>) -> ProjectPlan {
    let mut local = plan_entry("Build shared tool");
    local.target_repo_remote_url = Some("https://github.com/OWNER/repo.git".into());
    let mut consumer = plan_entry("Adopt shared tool");
    consumer.target_repo_remote_url = repository.map(str::to_owned);
    ProjectPlan {
        entries: vec![local, consumer],
        edges: vec![ProposedEdge {
            dependent: "Adopt shared tool".into(),
            prerequisite: "Build shared tool".into(),
        }],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Shared tool followed by its consumer.".into(),
    }
}

fn tasks(db: &WorkDb, product: &str, project: &str) -> Vec<Task> {
    db.list_tasks(product, Some(project), None, false)
        .unwrap()
        .into_iter()
        .filter(|task| task.kind != TaskKind::Design)
        .map(|task| match db.get_work_item(&task.id).unwrap() {
            WorkItem::Task(task) => task,
            other => panic!("expected project task, got {other:?}"),
        })
        .collect()
}

fn declared_repo(db: &WorkDb, id: &str) -> Option<String> {
    use rusqlite::OptionalExtension;
    db.connect()
        .unwrap()
        .query_row(
            "SELECT repo_remote_url FROM work_item_target_repo WHERE work_item_id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

#[tokio::test]
async fn declared_repository_survives_submission_and_holds_cross_repository_dependency() {
    let db = open();
    let (product, project, design) = seed(&db);
    create_test_product_with_repo(&db, "Flunge", Some("git@github.com:brianduff/flunge.git"));
    // The plan flag must protect dispatch independently of coordinator routing.
    db.set_bg_cross_product_creation_enabled(false).unwrap();
    let plan = plan(Some("brianduff/flunge"));
    assert!(plan.render_markdown().contains("Target repository: `brianduff/flunge`"));
    store_project_plan_with_review(&db, &design, plan, false);
    let outcome = Populator::run(
        &db,
        &Steps,
        &ctx(&product, &project, &design),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert!(
        matches!(
            outcome,
            PopulateOutcome::Staged {
                created: 2,
                edges: 1,
                ..
            }
        ),
        "{outcome:?}"
    );
    let tasks = tasks(&db, &product, &project);
    let local = tasks.iter().find(|task| task.name == "Build shared tool").unwrap();
    let consumer = tasks.iter().find(|task| task.name == "Adopt shared tool").unwrap();
    assert_ne!(local.blocked_reason.as_deref(), Some("repo_mismatch"));
    assert_eq!(
        declared_repo(&db, &local.id).as_deref(),
        Some("https://github.com/OWNER/repo.git")
    );
    assert_eq!(consumer.status, TaskStatus::Blocked);
    assert_eq!(consumer.blocked_reason.as_deref(), Some("repo_mismatch"));
    assert!(consumer.blocked_detail.as_deref().unwrap().contains("brianduff/flunge"));
    assert!(!consumer.autostart);
    assert_eq!(declared_repo(&db, &consumer.id).as_deref(), Some("brianduff/flunge"));
    let edges = db
        .list_dependencies(ListDependenciesInput {
            work_item: consumer.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert!(
        edges
            .prerequisites
            .iter()
            .any(|edge| edge.prerequisite_id == local.id && edge.relation == "blocks")
    );
    let err = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&consumer.id)
                .explicit_start(true)
                .build(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("is not dispatched"), "{err:#}");

    // A forced reapplication must not reopen completed or archived entries.
    let run = db.live_planner_run_for_project(&project).unwrap().unwrap();
    let output = serde_json::from_str(run.raw_output.as_deref().unwrap()).unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&local.id])
        .unwrap();
    for status in [TaskStatus::Done, TaskStatus::Archived] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2, blocked_reason = NULL, blocked_detail = NULL WHERE id = ?1",
                rusqlite::params![consumer.id, status.as_str()],
            )
            .unwrap();
        let reapplied = crate::materializer::Materializer::apply(&db, &project, &run.id, &output).unwrap();
        assert!(reapplied.created.is_empty());
        assert_eq!(reapplied.edges_created, 0);
        let WorkItem::Task(after) = db.get_work_item(&consumer.id).unwrap() else {
            panic!("expected task");
        };
        assert_eq!(after.status, status);
        assert!(after.blocked_reason.is_none());
        assert_eq!(declared_repo(&db, &after.id).as_deref(), Some("brianduff/flunge"));
    }
}

#[tokio::test]
async fn repository_without_an_active_owner_rejects_the_entire_graph() {
    for archived in [false, true] {
        let db = open();
        let (product, project, design) = seed(&db);
        // Submission requires an owner, so ownership is lost after review.
        let owner = create_test_product_with_repo(&db, "Owner", Some("brianduff/flunge"));
        store_project_plan_with_review(&db, &design, plan(Some("brianduff/flunge")), false);
        let lose_ownership = if archived {
            "UPDATE products SET status = 'archived' WHERE id = ?1"
        } else {
            "UPDATE products SET repo_remote_url = 'someone/else' WHERE id = ?1"
        };
        db.connect().unwrap().execute(lose_ownership, [&owner.id]).unwrap();
        let outcome = Populator::run(
            &db,
            &Steps,
            &ctx(&product, &project, &design),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(
            matches!(&outcome, PopulateOutcome::PlannerFailed { detail } if detail.contains("No active product owns repository `brianduff/flunge`")),
            "{outcome:?}"
        );
        assert!(tasks(&db, &product, &project).is_empty());
    }
}

#[tokio::test]
async fn multiple_owners_reject_even_when_the_design_product_is_one_owner() {
    let db = open();
    let (product, project, design) = seed(&db);
    store_project_plan_with_review(&db, &design, plan(None), false);
    create_test_product_with_repo(&db, "Duplicate", Some("owner/repo"));
    let outcome = Populator::run(
        &db,
        &Steps,
        &ctx(&product, &project, &design),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert!(
        matches!(&outcome, PopulateOutcome::PlannerFailed { detail } if detail.contains("more than one active product")),
        "{outcome:?}"
    );
    assert!(tasks(&db, &product, &project).is_empty());
}

#[tokio::test]
async fn undeclared_repository_and_disabled_flag_preserve_inherited_repository() {
    for enabled in [true, false] {
        let db = open();
        let (product, project, design) = seed(&db);
        db.set_metadata("project_plan_target_repository", &enabled.to_string())
            .unwrap();
        let mut plan = plan(if enabled { None } else { Some("unowned/repository") });
        plan.entries[1].title = "brianduff/flunge: Adopt shared tool".into();
        plan.edges[0].dependent = plan.entries[1].title.clone();
        store_project_plan_with_review(&db, &design, plan, false);
        let outcome = Populator::run(
            &db,
            &Steps,
            &ctx(&product, &project, &design),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(
            matches!(
                outcome,
                PopulateOutcome::Staged {
                    created: 2,
                    edges: 1,
                    ..
                }
            ),
            "{outcome:?}"
        );
        let tasks = tasks(&db, &product, &project);
        let consumer = tasks
            .iter()
            .find(|task| task.name.contains("Adopt shared tool"))
            .unwrap();
        assert!(declared_repo(&db, &consumer.id).is_none());
        assert_ne!(consumer.blocked_reason.as_deref(), Some("repo_mismatch"));
        assert_eq!(consumer.product_id, product);
    }
}

#[tokio::test]
async fn reapplying_a_cross_repository_entry_leaves_started_tasks_unchanged() {
    let db = open();
    let (product, project, design) = seed(&db);
    create_test_product_with_repo(&db, "Flunge", Some("git@github.com:brianduff/flunge.git"));
    store_project_plan_with_review(&db, &design, plan(None), false);
    let outcome = Populator::run(
        &db,
        &Steps,
        &ctx(&product, &project, &design),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert!(
        matches!(outcome, PopulateOutcome::Staged { created: 2, .. }),
        "{outcome:?}"
    );
    let created = tasks(&db, &product, &project);
    let active = created
        .iter()
        .find(|task| task.name == "Build shared tool")
        .unwrap()
        .id
        .clone();
    let in_review = created
        .iter()
        .find(|task| task.name == "Adopt shared tool")
        .unwrap()
        .id
        .clone();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active', blocked_reason = NULL WHERE id = ?1",
        [&active],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', blocked_reason = NULL, pr_url = 'https://github.com/o/r/pull/7' WHERE id = ?1",
        [&in_review],
    )
    .unwrap();
    // The operator's explicit declaration on the in-review task must survive.
    conn.execute(
        "INSERT INTO work_item_target_repo (work_item_id, repo_remote_url, declared_by, declared_at)
         VALUES (?1, 'operator/chosen', 'operator', '2026-01-01T00:00:00Z')",
        [&in_review],
    )
    .unwrap();
    drop(conn);

    // Both entries now declare a repository other than their product's.
    let run = db.live_planner_run_for_project(&project).unwrap().unwrap();
    let mut output: boss_protocol::PlannerOutput = serde_json::from_str(run.raw_output.as_deref().unwrap()).unwrap();
    // Dependency gating is covered elsewhere; isolate the repository decision.
    output.edges.clear();
    for task in &mut output.tasks {
        task.target_repo_remote_url = Some("brianduff/flunge".into());
    }
    let result = crate::materializer::Materializer::apply(&db, &project, &run.id, &output).unwrap();
    assert!(result.created.is_empty());
    assert_eq!(result.repository_disagreements.len(), 2, "{result:?}");
    assert!(result.repository_held.is_empty());

    let WorkItem::Task(active_after) = db.get_work_item(&active).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(active_after.status, TaskStatus::Active);
    assert!(active_after.blocked_reason.is_none());
    assert_eq!(
        declared_repo(&db, &active).as_deref(),
        Some("https://github.com/OWNER/repo.git")
    );
    let WorkItem::Task(review_after) = db.get_work_item(&in_review).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(review_after.status, TaskStatus::InReview);
    assert!(review_after.blocked_reason.is_none());
    assert_eq!(declared_repo(&db, &in_review).as_deref(), Some("operator/chosen"));
}
