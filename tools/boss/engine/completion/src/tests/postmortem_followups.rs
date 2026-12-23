use super::*;
use crate::structured_output::StructuredOutputKind::PostmortemFollowups as PostmortemKind;
use crate::test_support::{create_test_product_named, open_db};
use crate::work::CreateProjectInput;
use boss_work_db_fixtures::WorkDbFixtures;

fn setup_postmortem(db: &WorkDb) -> (String, String, String) {
    let product = create_test_product_named(db, "Boss");
    let project = db
        .fixture_project(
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
    let (dir, db) = open_db();
    let (product_id, project_id, postmortem_id) = setup_postmortem(&db);

    let outcome = reconcile_postmortem_followups(
        &db,
        &postmortem_id,
        &product_id,
        &project_id,
        "exec_missing",
        None,
        &flags(dir.path(), false, false),
    )
    .await;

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
        &flags(dir.path(), false, false),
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
        &flags(dir.path(), false, false),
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
        &flags(dir.path(), false, false),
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
        &flags(dir.path(), false, false),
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
        &flags(dir.path(), false, false),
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

fn flags(path: &Path, candidates: bool, reviewer: bool) -> crate::feature_flags::FeatureFlagsStore {
    let flags = crate::feature_flags::FeatureFlagsStore::new(path.join("flags.json"));
    flags.set("candidate_tasks", candidates).unwrap();
    flags.set("background_coordinator", reviewer).unwrap();
    flags
}

#[tokio::test]
async fn candidate_intake_preserves_origin_and_reviews_only_when_enabled() {
    for (reviewer, existing) in [(false, false), (true, false), (false, true), (true, true)] {
        let (dir, db) = open_db();
        let (product, project, postmortem) = setup_postmortem(&db);
        let pr = "https://github.com/example/repo/pull/42";
        db.reconciler_attach_pr_url(&postmortem, pr).unwrap();
        let flags = flags(dir.path(), true, reviewer);
        if existing {
            db.intake_candidate(
                &CandidateIntake::builder()
                    .source_key("earlier-proposal")
                    .work_item_id(&postmortem)
                    .name("Wire the frontend field")
                    .description("Backend shipped the field but no UI consumes it.")
                    .rationale("PR #42 added the field.")
                    .build(),
            )
            .unwrap();
        }
        let out_dir = dir.path().join("structured-output");
        let path = crate::structured_output::prepare(&out_dir, "exec_candidate", PostmortemKind).unwrap();
        std::fs::write(path, r#"[{"name":"Wire the frontend field","description":"Backend shipped the field but no UI consumes it.","evidence":"PR #42 added the field."}]"#).unwrap();
        let before = db.list_tasks(&product, Some(&project), None, false).unwrap();
        let result = reconcile_postmortem_followups(
            &db,
            &postmortem,
            &product,
            &project,
            "exec_candidate",
            Some(&out_dir),
            &flags,
        )
        .await;
        assert_eq!(result.candidates_stored, 1);
        assert_eq!(result.tasks_created, 0);
        assert_eq!(result.error, None);
        assert_eq!(
            db.list_tasks(&product, Some(&project), None, false).unwrap().len(),
            before.len()
        );
        let candidates = db.list_candidates(&product).unwrap();
        let candidate = &candidates[0];
        assert_eq!(candidate.name, "Wire the frontend field");
        assert_eq!(
            candidate.description,
            "Backend shipped the field but no UI consumes it."
        );
        assert_eq!(candidate.rationale, "PR #42 added the field.");
        assert_eq!(candidate.project_id.as_deref(), Some(project.as_str()));
        let origins = db.candidate_origins(&candidate.id).unwrap();
        assert_eq!(origins.len(), if existing { 2 } else { 1 });
        assert_eq!(origins[0].work_item_id, postmortem);
        assert_eq!(origins[0].pr_url.as_deref(), Some(pr));
        assert_eq!(origins[0].rationale, candidate.rationale);
        let events = db.list_gatekeeper_events_for_item(&postmortem).unwrap();
        assert_eq!(events.len(), usize::from(reviewer));
        if reviewer {
            assert_eq!(
                events[0].trigger_kind,
                boss_protocol::GatekeeperTriggerKind::CandidateReview
            );
            assert_eq!(events[0].execution_id, "exec_candidate");
        }
        let again = reconcile_postmortem_followups(
            &db,
            &postmortem,
            &product,
            &project,
            "exec_candidate",
            Some(&out_dir),
            &flags,
        )
        .await;
        assert!(again.already_processed);
        assert_eq!(again.candidates_stored, 0);
        assert_eq!(db.list_candidates(&product).unwrap().len(), 1);
        assert_eq!(db.candidate_origins(&candidate.id).unwrap().len(), origins.len());
        assert_eq!(
            db.list_gatekeeper_events_for_item(&postmortem).unwrap().len(),
            events.len()
        );
    }
}

#[tokio::test]
async fn candidate_intake_deduplicates_open_tasks() {
    let (dir, db) = open_db();
    let (product, project, postmortem) = setup_postmortem(&db);
    let flags = flags(dir.path(), true, true);
    db.fixture_task(
        CreateTaskInput::builder()
            .product_id(&product)
            .project_id(&project)
            .name("Wire the frontend field")
            .description("Backend shipped the field but no UI consumes it.")
            .build(),
    )
    .unwrap();
    let out_dir = dir.path().join("structured-output");
    let path = crate::structured_output::prepare(&out_dir, "exec_duplicate", PostmortemKind).unwrap();
    std::fs::write(path, r#"[{"name":"Wire the frontend field","description":"Backend shipped the field but no UI consumes it.","evidence":"PR #42"}]"#).unwrap();
    let result = reconcile_postmortem_followups(
        &db,
        &postmortem,
        &product,
        &project,
        "exec_duplicate",
        Some(&out_dir),
        &flags,
    )
    .await;
    assert_eq!(result.error, None);
    assert_eq!(result.tasks_created, 0);
    assert_eq!(result.candidates_stored, 0);
    assert!(db.list_candidates(&product).unwrap().is_empty());
    assert!(db.list_gatekeeper_events_for_item(&postmortem).unwrap().is_empty());
}

#[tokio::test]
async fn malformed_candidate_artifact_still_records_error_on_postmortem() {
    let (dir, db) = open_db();
    let (product, project, postmortem) = setup_postmortem(&db);
    let flags = flags(dir.path(), true, true);
    let out_dir = dir.path().join("structured-output");
    let path = crate::structured_output::prepare(&out_dir, "exec_bad", PostmortemKind).unwrap();
    std::fs::write(path, r#"[{"name":"Missing evidence","description":"desc"}]"#).unwrap();
    let result =
        reconcile_postmortem_followups(&db, &postmortem, &product, &project, "exec_bad", Some(&out_dir), &flags).await;
    assert!(result.error.is_some());
    let WorkItem::Task(task) = db.get_work_item(&postmortem).unwrap() else {
        panic!("expected task")
    };
    assert!(task.description.contains("ERROR"));
    assert!(db.list_candidates(&product).unwrap().is_empty());
}
