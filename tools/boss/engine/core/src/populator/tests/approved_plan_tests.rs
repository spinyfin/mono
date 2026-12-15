use super::stored_plan_tests::{plan_entry, store_project_plan_with_review};
use super::*;
use boss_protocol::{
    AddDependencyInput, CreateInvestigationInput, DependencyDirection, GatekeeperOutcome, GatekeeperResolution,
    ListDependenciesInput, ProjectPlan, ProjectPlanReviewStatus, ProjectPlanReviewVerdict, WorkItem,
};

struct OfflineSteps {
    allow_existing: bool,
}

#[async_trait]
impl PopulatorSteps for OfflineSteps {
    async fn fetch_doc(&self, _: &str, _: &str, _: &str) -> DocFetchOutcome {
        panic!("stored plans must not fetch a design document");
    }

    async fn plan(&self, _: &PlannerInput) -> PlannerOutcome {
        panic!("stored plans must not invoke the planner");
    }

    fn background_coordinator_enabled(&self) -> bool {
        true
    }

    fn approved_plan_existing_tasks_enabled(&self) -> bool {
        self.allow_existing
    }
}

fn approve(db: &WorkDb, design_id: &str) {
    let event = db.get_active_gatekeeper_event_for_item(design_id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("review-token"))
        .unwrap();
    db.resolve_structured_gatekeeper_event(
        &boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "review-token".into(),
        },
        &GatekeeperOutcome {
            situation: "Plan ready for implementation.".into(),
            decision: "Approve.".into(),
            reason: "Bounded capabilities with explicit prerequisites.".into(),
            actions: vec!["Approved stored plan.".into()],
        },
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Approve,
            findings: vec![],
            question: None,
        },
    )
    .unwrap();
    assert_eq!(
        db.project_plan_for_design_task(design_id)
            .unwrap()
            .unwrap()
            .review
            .status,
        ProjectPlanReviewStatus::Approved
    );
}

fn two_row_plan() -> ProjectPlan {
    ProjectPlan {
        entries: vec![plan_entry("Foundation"), plan_entry("Feature")],
        edges: vec![ProposedEdge {
            dependent: "Feature".into(),
            prerequisite: "Foundation".into(),
        }],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Two bounded capabilities.".into(),
    }
}

#[tokio::test]
async fn approved_plan_materialises_five_rows_beside_existing_prerequisites_and_recovers_a_skip() {
    // Exercise both design-merge materialisation and recovery after a pre-seeded skip.
    for recover in [false, true] {
        let db = open();
        let (product, project, design) = seed(&db);
        let investigation = db
            .create_investigation(
                CreateInvestigationInput::builder()
                    .product_id(product.clone())
                    .project_id(project.clone())
                    .name("Diagnose worker completion")
                    .build(),
            )
            .unwrap();
        let renderer = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product.clone())
                    .project_id(project.clone())
                    .name("Repair plan renderer")
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
                [&investigation.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&renderer.id])
            .unwrap();
        let before: Vec<_> = [&investigation.id, &renderer.id]
            .into_iter()
            .map(|id| serde_json::to_value(db.get_work_item(id).unwrap()).unwrap())
            .collect();

        let mut entries = Vec::new();
        for (handle, title, deferred) in [
            ("protocol", "Restrict inferred completion", false),
            ("readers", "Update completion readers", false),
            ("recovery", "Recover interrupted completion", false),
            ("transport", "Unify completion transport", true),
            ("delete", "Remove legacy completion", true),
        ] {
            let mut entry = plan_entry(title);
            entry.handle = Some(handle.into());
            entry.deferred = deferred;
            entries.push(entry);
        }
        let plan = ProjectPlan {
            entries,
            edges: [
                ("protocol", investigation.name.as_str()),
                ("readers", "protocol"),
                ("recovery", "readers"),
                ("transport", "protocol"),
                ("delete", "transport"),
            ]
            .into_iter()
            .map(|(dependent, prerequisite)| ProposedEdge {
                dependent: dependent.into(),
                prerequisite: prerequisite.into(),
            })
            .collect(),
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "Three implementation rows and two deferred rows.".into(),
        };
        store_project_plan_with_review(&db, &design, plan.clone(), true);
        approve(&db, &design);
        let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
        let context = ctx(&product, &project, &design);
        let publisher = RecordingPublisher::default();
        if recover {
            let skipped = Populator::run(
                &db,
                &OfflineSteps { allow_existing: false },
                &context,
                DEFAULT_MAX_TASKS,
                &publisher,
            )
            .await;
            assert!(
                matches!(
                    &skipped,
                    PopulateOutcome::SkippedPreSeeded { existing: 2, tasks }
                        if tasks.iter().any(|t| t.contains(&investigation.name))
                            && tasks.iter().any(|t| t.contains(&renderer.name))
                ),
                "unexpected outcome: {skipped:?}"
            );
            let attention = populate_attention_member(&db, &product, &design);
            let message = attention.proposed_description.unwrap();
            assert!(
                message.contains(&investigation.name) && message.contains(&renderer.name),
                "{message}"
            );
        }
        let steps = OfflineSteps { allow_existing: true };
        assert!(matches!(
            Populator::preview(&db, &steps, &project, DEFAULT_MAX_TASKS, false)
                .await
                .unwrap(),
            PreviewOutcome::Valid { .. }
        ));
        assert_eq!(project_task_count(&db, &product, &project), 2, "preview is read-only");
        let outcome = if recover {
            Populator::run_operator(&db, &steps, &project, DEFAULT_MAX_TASKS, false, &publisher)
                .await
                .unwrap()
        } else {
            Populator::run(&db, &steps, &context, DEFAULT_MAX_TASKS, &publisher).await
        };
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 5,
                edges: 5,
                skipped: 0,
                low_confidence: false
            }
        );
        for (id, original) in [&investigation.id, &renderer.id].into_iter().zip(before) {
            assert_eq!(serde_json::to_value(db.get_work_item(id).unwrap()).unwrap(), original);
        }
        let tasks = db.list_tasks(&product, Some(&project), None, false).unwrap();
        for entry in &plan.entries {
            let row = tasks.iter().find(|task| task.name == entry.title).unwrap();
            // The task list omits trailing detail fields, including deferred.
            let row = match db.get_work_item(&row.id).unwrap() {
                WorkItem::Task(task) => task,
                other => panic!("expected task details, got {other:?}"),
            };
            assert_eq!(row.deferred, entry.deferred);
            assert!(!row.autostart);
            let expected_edge = plan
                .edges
                .iter()
                .find(|edge| Some(&edge.dependent) == entry.handle.as_ref())
                .unwrap();
            let prerequisite_title = plan
                .entries
                .iter()
                .find(|entry| entry.handle.as_deref() == Some(&expected_edge.prerequisite))
                .map(|entry| entry.title.as_str())
                .unwrap_or(&expected_edge.prerequisite);
            let prerequisite = tasks.iter().find(|task| task.name == prerequisite_title).unwrap();
            let deps = db
                .list_dependencies(ListDependenciesInput {
                    work_item: row.id.clone(),
                    direction: Some(DependencyDirection::Prereqs),
                })
                .unwrap();
            assert_eq!(deps.prerequisites.len(), 1);
            assert_eq!(deps.prerequisites[0].prerequisite_id, prerequisite.id);
        }
        assert_eq!(
            serde_json::to_value(db.project_plan_for_design_task(&design).unwrap().unwrap()).unwrap(),
            serde_json::to_value(stored).unwrap(),
            "recovery must retain the approved plan and review"
        );
        assert_eq!(
            Populator::run_operator(&db, &steps, &project, DEFAULT_MAX_TASKS, false, &publisher)
                .await
                .unwrap(),
            PopulateOutcome::SkippedAlreadyPopulated
        );
    }
}

#[tokio::test]
async fn approved_plan_deduplicates_existing_row_without_force() {
    let db = open();
    let (product, project, design) = seed(&db);
    store_project_plan_with_review(&db, &design, two_row_plan(), true);
    approve(&db, &design);
    let foundation = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.clone())
                .project_id(project.clone())
                .name("Foundation")
                .build(),
        )
        .unwrap();
    let outcome = Populator::run(
        &db,
        &OfflineSteps { allow_existing: true },
        &ctx(&product, &project, &design),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert_eq!(
        outcome,
        PopulateOutcome::Staged {
            created: 1,
            edges: 1,
            skipped: 1,
            low_confidence: false
        }
    );
    let tasks = db.list_tasks(&product, Some(&project), None, false).unwrap();
    assert_eq!(tasks.iter().filter(|task| task.name == "Foundation").count(), 1);
    let feature = tasks.iter().find(|task| task.name == "Feature").unwrap();
    let deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: feature.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(deps.prerequisites[0].prerequisite_id, foundation.id);
}

#[tokio::test]
async fn approved_plan_rejects_conflicting_existing_graph_with_task_names() {
    let db = open();
    let (product, project, design) = seed(&db);
    store_project_plan_with_review(&db, &design, two_row_plan(), true);
    approve(&db, &design);
    let foundation = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.clone())
                .project_id(project.clone())
                .name("Foundation")
                .build(),
        )
        .unwrap();
    let feature = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.clone())
                .project_id(project.clone())
                .name("Feature")
                .build(),
        )
        .unwrap();
    db.add_dependency(AddDependencyInput {
        dependent: foundation.id,
        prerequisite: feature.id,
        relation: None,
    })
    .unwrap();
    let steps = OfflineSteps { allow_existing: true };
    let preview = Populator::preview(&db, &steps, &project, DEFAULT_MAX_TASKS, false)
        .await
        .unwrap();
    assert!(matches!(
        preview,
        PreviewOutcome::Terminal {
            outcome: PopulateOutcome::RejectedBadGraph { .. },
            ..
        }
    ));
    let outcome = Populator::run(
        &db,
        &steps,
        &ctx(&product, &project, &design),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert!(
        matches!(
            &outcome,
            PopulateOutcome::RejectedBadGraph { reason }
                if reason.contains("Foundation") && reason.contains("Feature")
        ),
        "unexpected outcome: {outcome:?}"
    );
    let attention = populate_attention_member(&db, &product, &design);
    let message = attention.proposed_description.unwrap();
    assert!(
        message.contains("Foundation") && message.contains("Feature"),
        "{message}"
    );
    assert_eq!(project_task_count(&db, &product, &project), 2);
}

#[tokio::test]
async fn unapproved_stored_plan_does_not_enable_merging_existing_tasks() {
    let db = open();
    let (product, project, design) = seed(&db);
    store_project_plan_with_review(&db, &design, two_row_plan(), true);
    db.create_task(
        CreateTaskInput::builder()
            .product_id(product.clone())
            .project_id(project.clone())
            .name("Existing investigation")
            .build(),
    )
    .unwrap();
    let steps = OfflineSteps { allow_existing: true };
    assert!(matches!(
        Populator::preview(&db, &steps, &project, DEFAULT_MAX_TASKS, false)
            .await
            .unwrap(),
        PreviewOutcome::PreSeeded { existing: 1, .. }
    ));
    let skipped_outcome = Populator::run_operator(
        &db,
        &steps,
        &project,
        DEFAULT_MAX_TASKS,
        false,
        &RecordingPublisher::default(),
    )
    .await
    .unwrap();
    assert!(
        matches!(
            &skipped_outcome,
            PopulateOutcome::SkippedPreSeeded { existing: 1, tasks }
                if tasks.len() == 1 && tasks[0].contains("Existing investigation")
        ),
        "unexpected outcome: {skipped_outcome:?}"
    );
    let forced_outcome = Populator::run_operator(
        &db,
        &steps,
        &project,
        DEFAULT_MAX_TASKS,
        true,
        &RecordingPublisher::default(),
    )
    .await
    .unwrap();
    assert!(
        matches!(
            &forced_outcome,
            PopulateOutcome::RejectedInvalidBreakdown { reason } if reason.contains("pending")
        ),
        "unexpected outcome: {forced_outcome:?}"
    );
    assert!(matches!(db.get_work_item(&design).unwrap(), WorkItem::Task(_)));
    assert_eq!(project_task_count(&db, &product, &project), 1);
}
