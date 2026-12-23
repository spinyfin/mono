use super::*;

struct Policy {
    recover: bool,
}

impl PopulatorSteps for Policy {
    fn project_plan_worker_recovery_enabled(&self) -> bool {
        self.recover
    }
}

#[tokio::test]
async fn missing_plan_merge_and_preview_create_no_work() {
    let db = open();
    let (product, project, design) = seed(&db);
    let publisher = RecordingPublisher::default();
    let policy = Policy { recover: true };
    let preview = Populator::preview(&db, &policy, &project, DEFAULT_MAX_TASKS, false)
        .await
        .unwrap();
    assert!(
        matches!(preview, PreviewOutcome::Terminal { outcome: PopulateOutcome::MissingPlan, ref message } if message.contains("No submitted project plan"))
    );
    assert!(db.list_planner_runs_for_project(&project).unwrap().is_empty());
    let outcome = Populator::run(
        &db,
        &policy,
        &ctx(&product, &project, &design),
        DEFAULT_MAX_TASKS,
        &publisher,
    )
    .await;
    assert_eq!(outcome, PopulateOutcome::MissingPlan);
    assert_eq!(project_task_count(&db, &product, &project), 0);
    assert_eq!(db.list_tasks(&product, Some(&project), None, false).unwrap().len(), 1);
    let attention = populate_attention_member(&db, &product, &design);
    assert!(
        attention
            .proposed_description
            .unwrap()
            .contains("boss propose project-plan")
    );
    let runs = db.list_planner_runs_for_project(&project).unwrap();
    assert!(
        publisher
            .events
            .lock()
            .await
            .contains(&(product.clone(), project.clone(), "planner_run_changed".into()))
    );
    assert_eq!(runs[0].outcome, PLANNER_OUTCOME_PLANNER_FAILED);
    assert!(runs[0].model.is_none());
    assert!(db.live_planner_run_for_project(&project).unwrap().is_none());
}

#[tokio::test]
async fn operator_reuses_unfinished_design_and_kill_switch_reports_missing_plan() {
    let db = open();
    let (product, project, design) = seed(&db);
    let publisher = RecordingPublisher::default();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'todo' WHERE id = ?1", [&design])
        .unwrap();
    let outcome = Populator::run_operator(
        &db,
        &Policy { recover: true },
        &project,
        DEFAULT_MAX_TASKS,
        false,
        &publisher,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        PopulateOutcome::DesignRequested {
            task_id: design.clone()
        }
    );
    let outcome = Populator::run_operator(
        &db,
        &Policy { recover: false },
        &project,
        DEFAULT_MAX_TASKS,
        true,
        &publisher,
    )
    .await
    .unwrap();
    assert_eq!(outcome, PopulateOutcome::MissingPlan);
    let run = db.list_planner_runs_for_project(&project).unwrap().remove(0);
    assert!(
        run.result_summary
            .unwrap()
            .contains("Automatic recovery task creation is disabled")
    );
    assert_eq!(db.list_tasks(&product, Some(&project), None, false).unwrap().len(), 1);
}

#[tokio::test]
async fn operator_recovers_finished_design_once_then_consumes_its_submitted_plan() {
    let db = open();
    let (product, project, design) = seed(&db);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design])
        .unwrap();
    let publisher = RecordingPublisher::default();
    let policy = Policy { recover: true };
    let first = Populator::run_operator(&db, &policy, &project, DEFAULT_MAX_TASKS, false, &publisher)
        .await
        .unwrap();
    let PopulateOutcome::DesignRequested { task_id } = first else {
        panic!("expected a design request: {first:?}");
    };
    assert_ne!(task_id, design);
    let WorkItem::Task(task) = db.get_work_item(&task_id).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(task.kind, TaskKind::Design);
    assert!(task.autostart);
    assert!(task.description.contains("boss propose project-plan"));
    assert!(task.description.contains("tools/boss/docs/designs/alpha.md"));
    let second = Populator::run_operator(&db, &policy, &project, DEFAULT_MAX_TASKS, true, &publisher)
        .await
        .unwrap();
    assert_eq!(
        second,
        PopulateOutcome::DesignRequested {
            task_id: task_id.clone()
        }
    );
    assert_eq!(db.list_tasks(&product, Some(&project), None, false).unwrap().len(), 2);
    stored_plan_tests::store_project_plan_with_review(
        &db,
        &task_id,
        boss_protocol::ProjectPlan {
            entries: vec![stored_plan_tests::plan_entry("Implement recovered design")],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "Recovered from the design.".into(),
        },
        false,
    );
    let outcome = Populator::run_operator(&db, &policy, &project, DEFAULT_MAX_TASKS, false, &publisher)
        .await
        .unwrap();
    assert!(
        matches!(outcome, PopulateOutcome::Staged { created: 1, .. }),
        "{outcome:?}"
    );
    let runs = db.list_planner_runs_for_project(&project).unwrap();
    assert_eq!(runs[0].caller, CALLER_OPERATOR);
    assert!(
        matches!(Populator::preview(&db, &policy, &project, DEFAULT_MAX_TASKS, false).await.unwrap(), PreviewOutcome::AlreadyPopulated { outcome } if outcome == PLANNER_OUTCOME_STAGED)
    );
    assert_eq!(runs[0].design_task_id.as_deref(), Some(task_id.as_str()));
    assert_eq!(runs[0].model.as_deref(), Some(PLANNER_MODEL_PROJECT_PLAN));
    assert_eq!(project_task_count(&db, &product, &project), 1);
}

#[tokio::test]
async fn missing_plan_with_existing_tasks_never_guesses_an_implementation_batch() {
    let db = open();
    let (product, project, design) = seed(&db);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design])
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product)
                .project_id(&project)
                .name("Existing implementation")
                .build(),
        )
        .unwrap();
    let publisher = RecordingPublisher::default();
    let policy = Policy { recover: true };
    for force in [false, true] {
        let preview = Populator::preview(&db, &policy, &project, DEFAULT_MAX_TASKS, force)
            .await
            .unwrap();
        if force {
            assert!(matches!(
                preview,
                PreviewOutcome::Terminal {
                    outcome: PopulateOutcome::MissingPlan,
                    ..
                }
            ));
        } else {
            assert!(matches!(preview, PreviewOutcome::PreSeeded { existing: 1, .. }));
        }
        let outcome = Populator::run_operator(&db, &policy, &project, DEFAULT_MAX_TASKS, force, &publisher)
            .await
            .unwrap();
        if force {
            let PopulateOutcome::DesignRequested { task_id } = outcome else {
                panic!("expected recovery: {outcome:?}")
            };
            assert_ne!(task_id, design);
            assert_eq!(db.list_tasks(&product, Some(&project), None, false).unwrap().len(), 3);
        } else {
            assert!(matches!(outcome, PopulateOutcome::SkippedPreSeeded { existing: 1, .. }));
            assert_eq!(db.list_tasks(&product, Some(&project), None, false).unwrap().len(), 2);
        }
        assert_eq!(project_task_count(&db, &product, &project), 1);
        assert!(db.get_work_item(&task.id).is_ok());
    }
}

#[tokio::test]
async fn design_revision_alone_does_not_count_as_pre_seeded() {
    let db = open();
    let (product, project, _) = seed(&db);
    let revision = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product)
                .project_id(&project)
                .name("Review design")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET kind = 'revision' WHERE id = ?1", [&revision.id])
        .unwrap();
    let policy = Policy { recover: false };
    assert!(matches!(
        Populator::preview(&db, &policy, &project, DEFAULT_MAX_TASKS, false)
            .await
            .unwrap(),
        PreviewOutcome::Terminal {
            outcome: PopulateOutcome::MissingPlan,
            ..
        }
    ));
    assert_eq!(
        Populator::run_operator(
            &db,
            &policy,
            &project,
            DEFAULT_MAX_TASKS,
            false,
            &RecordingPublisher::default()
        )
        .await
        .unwrap(),
        PopulateOutcome::MissingPlan
    );
}
