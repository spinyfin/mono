use super::*;
use crate::structured_output::StructuredOutputKind::PostmortemFollowups as PostmortemKind;
use crate::test_support::{create_test_product_named, open_db};
use crate::work::CreateProjectInput;
use boss_work_db::WorkDbTestCreators;

fn setup_postmortem(db: &WorkDb) -> (String, String, String) {
    let product = create_test_product_named(db, "Boss");
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Alpha")
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    let postmortem = db
        .create_design_postmortem(&product.id, &project.id, &project.name, "review these PRs".to_owned())
        .unwrap();
    (product.id, project.id, postmortem.id)
}

#[tokio::test]
async fn missing_artifact_is_a_real_error_not_a_silent_noop() {
    let (_dir, db) = open_db();
    let (product_id, project_id, postmortem_id) = setup_postmortem(&db);

    let outcome =
        reconcile_postmortem_followups(&db, &postmortem_id, &product_id, &project_id, "exec_missing", None).await;

    assert_eq!(outcome.tasks_created, 0);
    assert!(
        outcome.error.is_some(),
        "an absent artifact must be reported as an error"
    );

    let task = match db.get_work_item(&postmortem_id).unwrap() {
        boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t,
        other => panic!("expected a task, got {other:?}"),
    };
    assert!(
        task.description.contains("ERROR"),
        "the error must be visible on the postmortem task's own description"
    );
}

#[tokio::test]
async fn malformed_artifact_is_a_real_error() {
    let (dir, db) = open_db();
    let (product_id, project_id, postmortem_id) = setup_postmortem(&db);
    let out_dir = dir.path().join("structured-output");
    let path = crate::structured_output::prepare(&out_dir, "exec_bad", PostmortemKind).unwrap();
    std::fs::write(&path, "not json").unwrap();

    let outcome = reconcile_postmortem_followups(
        &db,
        &postmortem_id,
        &product_id,
        &project_id,
        "exec_bad",
        Some(&out_dir),
    )
    .await;

    assert_eq!(outcome.tasks_created, 0);
    assert!(outcome.error.is_some());
}

#[tokio::test]
async fn explicit_empty_array_is_not_an_error_and_creates_nothing() {
    let (dir, db) = open_db();
    let (product_id, project_id, postmortem_id) = setup_postmortem(&db);
    let out_dir = dir.path().join("structured-output");
    let path = crate::structured_output::prepare(&out_dir, "exec_empty", PostmortemKind).unwrap();
    std::fs::write(&path, "[]").unwrap();

    let outcome = reconcile_postmortem_followups(
        &db,
        &postmortem_id,
        &product_id,
        &project_id,
        "exec_empty",
        Some(&out_dir),
    )
    .await;

    assert_eq!(outcome.tasks_created, 0);
    assert!(
        outcome.error.is_none(),
        "an explicit empty array is a valid, error-free result"
    );
}

#[tokio::test]
async fn valid_entries_create_project_tasks_in_the_same_project() {
    let (dir, db) = open_db();
    let (product_id, project_id, postmortem_id) = setup_postmortem(&db);
    let out_dir = dir.path().join("structured-output");
    let path = crate::structured_output::prepare(&out_dir, "exec_hit", PostmortemKind).unwrap();
    std::fs::write(
        &path,
        r#"[{"name":"Wire the frontend field","description":"Backend shipped the field but no UI consumes it.","evidence":"PR #42 added the field; grep shows zero frontend references."}]"#,
    )
    .unwrap();

    let outcome = reconcile_postmortem_followups(
        &db,
        &postmortem_id,
        &product_id,
        &project_id,
        "exec_hit",
        Some(&out_dir),
    )
    .await;

    assert_eq!(outcome.tasks_created, 1);
    assert!(outcome.error.is_none());

    let tasks = db.list_tasks(&product_id, Some(&project_id), None, false).unwrap();
    let created = tasks
        .iter()
        .find(|t| t.name == "Wire the frontend field")
        .expect("follow-up task must be created in the project");
    assert_eq!(created.kind, crate::work::TaskKind::ProjectTask);
    assert!(
        created.description.contains("PR #42"),
        "evidence must be preserved in the task description"
    );
    assert!(
        created.effort_level.is_none(),
        "normal effort classification: no design-family floor forced"
    );
}

#[tokio::test]
async fn reprocessing_the_same_postmortem_is_a_noop() {
    let (dir, db) = open_db();
    let (product_id, project_id, postmortem_id) = setup_postmortem(&db);
    let out_dir = dir.path().join("structured-output");
    let path = crate::structured_output::prepare(&out_dir, "exec_hit", PostmortemKind).unwrap();
    std::fs::write(
        &path,
        r#"[{"name":"Follow up A","description":"desc","evidence":"evidence"}]"#,
    )
    .unwrap();

    let first = reconcile_postmortem_followups(
        &db,
        &postmortem_id,
        &product_id,
        &project_id,
        "exec_hit",
        Some(&out_dir),
    )
    .await;
    assert_eq!(first.tasks_created, 1);

    // Simulate a completion recheck re-running the same reconcile —
    // even with the artifact still present, it must not double-file.
    let second = reconcile_postmortem_followups(
        &db,
        &postmortem_id,
        &product_id,
        &project_id,
        "exec_hit",
        Some(&out_dir),
    )
    .await;
    assert_eq!(second.tasks_created, 0);
    assert!(second.already_processed);

    let tasks = db.list_tasks(&product_id, Some(&project_id), None, false).unwrap();
    assert_eq!(
        tasks.iter().filter(|t| t.name == "Follow up A").count(),
        1,
        "must not double-file the same follow-up on a re-run"
    );
}
