use super::*;
use boss_work_db::WorkDbTestCreators;

use boss_protocol::{
    AddDependencyInput, Confidence, CreateTaskInput, DependencyDirection, EffortLevel, ExecutionKind, ExecutionStatus,
    ListDependenciesInput, PLANNER_OUTCOME_REJECTED_CYCLE, PLANNER_OUTCOME_REJECTED_INVALID_BREAKDOWN,
    PLANNER_OUTCOME_REJECTED_STALE_PLAN, PLANNER_OUTCOME_REJECTED_TOO_MANY, PLANNER_OUTCOME_STAGED, ProjectPlan,
    ProjectPlanEntry, ProjectPlanGeneratedDeletions, ProjectPlanProposalPayload, ProposalKind, ProposedEdge,
    ProposedMergeOrderHint, SetProjectDesignDocInput, TaskKind, WorkItem, WorkItemPatch,
};

use crate::work::{CreateExecutionInput, SubmitWorkerProposalInput};

/// A `PopulatorSteps` double that panics if either network/LLM step is called.
/// Proves stored-project-plan consumption is purely deterministic and offline.
struct PanicSteps;

impl PopulatorSteps for PanicSteps {}

pub(super) fn plan_entry(title: &str) -> ProjectPlanEntry {
    ProjectPlanEntry {
        target_repo_remote_url: None,
        handle: None,
        id: None,
        title: title.to_owned(),
        kind: TaskKind::ProjectTask,
        deliverables: vec![format!("Deliver {title}")],
        likely_changed_files: vec!["src/lib.rs".to_owned()],
        estimated_changed_files: 1,
        estimated_changed_lines: 120,
        generated_deletions: None,
        effort: EffortLevel::Small,
        reasoning: format!("Self-contained unit for {title}."),
        description: format!("Implement {title}."),
        ordinal: None,
        deferred: false,
        human_step: None,
    }
}

/// Submit a valid `ProjectPlan` through the real proposal-apply path so the
/// `project_plan_proposals` table is populated identically to production.
fn store_project_plan(db: &WorkDb, design_task_id: &str, plan: ProjectPlan) {
    store_project_plan_with_review(db, design_task_id, plan, false);
}

pub(super) fn store_project_plan_with_review(db: &WorkDb, design_task_id: &str, plan: ProjectPlan, review: bool) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(design_task_id.to_owned())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/owner/repo/pull/1', pr_head_sha = 'sha-1' WHERE id = ?1",
            [design_task_id],
        )
        .unwrap();
    let payload = ProjectPlanProposalPayload {
        design_task_id: design_task_id.to_owned(),
        submitted_execution_id: execution.id.clone(),
        pr_url: Some("https://github.com/owner/repo/pull/1".to_owned()),
        pr_head_sha: Some("sha-1".to_owned()),
        plan,
        continues: vec![],
    };
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: design_task_id,
                kind: ProposalKind::ProjectPlan,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: &execution.id,
            },
            crate::work::ProposalApplyFlags::default().with_background_coordinator(review),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome.proposal.state,
        boss_protocol::ProposalState::Applied,
        "expected project plan submission to apply cleanly, got {:?}",
        outcome.proposal
    );
}

#[tokio::test]
async fn stored_project_plan_materialises_tasks_edges_and_hints_without_network_or_llm() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);

    // Unset the design-doc pointer to prove stored-plan materialisation does
    // not depend on fetching a markdown file from GitHub.
    db.set_project_design_doc(SetProjectDesignDocInput {
        project_id: project_id.clone(),
        design_doc_path: None,
        design_doc_branch: None,
        design_doc_repo_remote_url: None,
        unset: true,
    })
    .unwrap();

    let mut storage = plan_entry("Add storage schema");
    storage.handle = Some("storage".to_owned());
    storage.effort = EffortLevel::Medium;
    storage.generated_deletions = Some(ProjectPlanGeneratedDeletions {
        lines: 400,
        paths: vec!["Cargo.lock".to_owned()],
    });
    storage.likely_changed_files = vec!["src/schema.rs".to_owned(), "Cargo.lock (delete)".to_owned()];
    storage.estimated_changed_files = 2;

    let mut handler = plan_entry("Wire engine handler");
    handler.handle = Some("handler".to_owned());

    let mut spike = plan_entry("Investigate future optimisation");
    spike.kind = TaskKind::Investigation;
    spike.deferred = true;
    spike.effort = EffortLevel::Trivial;

    let plan = ProjectPlan {
        entries: vec![storage, handler, spike],
        // Mix handle (`storage`) and title (`Wire engine handler`) endpoints.
        edges: vec![ProposedEdge {
            dependent: "Wire engine handler".to_owned(),
            prerequisite: "storage".to_owned(),
        }],
        merge_order_hints: vec![ProposedMergeOrderHint {
            task_a: "handler".to_owned(),
            task_b: "Investigate future optimisation".to_owned(),
            reason: "Both edit engine wiring.".to_owned(),
        }],
        confidence: Confidence::High,
        notes: "Three bounded units covering storage, handler, and a deferred investigation.".to_owned(),
    };
    store_project_plan(&db, &design_id, plan);

    let publisher = RecordingPublisher::default();
    let outcome = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &publisher,
    )
    .await;

    assert_eq!(
        outcome,
        PopulateOutcome::Staged {
            created: 3,
            edges: 1,
            skipped: 0,
            low_confidence: false,
        }
    );

    let tasks: Vec<_> = db
        .list_tasks(&product_id, Some(&project_id), None, false)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind != TaskKind::Design)
        .collect();
    assert_eq!(tasks.len(), 3);

    let storage_task = tasks.iter().find(|t| t.name == "Add storage schema").unwrap();
    let handler_task = tasks.iter().find(|t| t.name == "Wire engine handler").unwrap();
    let spike_task = tasks
        .iter()
        .find(|t| t.name == "Investigate future optimisation")
        .unwrap();

    let storage_task = match db.get_work_item(&storage_task.id).unwrap() {
        WorkItem::Task(task) => task,
        other => panic!("expected Task, got {other:?}"),
    };
    assert_eq!(storage_task.kind, TaskKind::ProjectTask);
    assert_eq!(storage_task.effort_level, Some(EffortLevel::Medium));
    assert!(!storage_task.autostart);
    assert!(!storage_task.deferred);
    assert_eq!(storage_task.effort_matched_rule.as_deref(), Some("project-plan"));
    assert_eq!(
        storage_task.effort_reasons.as_deref(),
        Some("Self-contained unit for Add storage schema.")
    );
    assert!(
        storage_task.description.contains("Major deliverables:"),
        "description should carry deliverables: {}",
        storage_task.description
    );
    assert!(
        storage_task
            .description
            .contains("Expected implementation footprint (from the design):"),
        "description should carry footprint brief: {}",
        storage_task.description
    );
    assert!(
        !storage_task.description.contains("[effort-classification]"),
        "effort audit footer must be stripped into columns: {}",
        storage_task.description
    );

    let spike_task = match db.get_work_item(&spike_task.id).unwrap() {
        WorkItem::Task(task) => task,
        other => panic!("expected Task, got {other:?}"),
    };
    assert_eq!(spike_task.kind, TaskKind::Investigation);
    assert!(spike_task.deferred);
    assert!(!spike_task.autostart);

    // Dependency edge: handler depends on storage.
    let deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: handler_task.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(deps.prerequisites.len(), 1);
    assert_eq!(deps.prerequisites[0].prerequisite_id, storage_task.id);
    assert_eq!(deps.prerequisites[0].relation, "blocks");

    // Soft merge-order hint between handler and spike.
    let spike_deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: spike_task.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(spike_deps.prerequisites.len(), 1);
    assert_eq!(spike_deps.prerequisites[0].prerequisite_id, handler_task.id);
    assert_eq!(spike_deps.prerequisites[0].relation, "merge_order");

    // Audit row records deterministic model tag and raw output.
    let run = db.live_planner_run_for_project(&project_id).unwrap().unwrap();
    assert_eq!(run.outcome, PLANNER_OUTCOME_STAGED);
    assert_eq!(run.model.as_deref(), Some(PLANNER_MODEL_PROJECT_PLAN));
    assert!(run.raw_output.is_some());
    assert_eq!(
        run.notes.as_deref(),
        Some("Three bounded units covering storage, handler, and a deferred investigation.")
    );
    assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);
    assert_eq!(publisher.work_items_created_len().await, Some(3));
    assert_eq!(publisher.attentions_created().await, 1);

    // Second run is idempotent.
    let second = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert_eq!(second, PopulateOutcome::SkippedAlreadyPopulated);
}

#[tokio::test]
async fn stored_project_plan_wires_edges_to_existing_tasks() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);

    let existing = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Existing foundation")
                .build(),
        )
        .unwrap();

    let plan = ProjectPlan {
        entries: vec![plan_entry("Build feature on foundation")],
        edges: vec![ProposedEdge {
            dependent: "Build feature on foundation".to_owned(),
            prerequisite: existing.id.clone(),
        }],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Depends on pre-existing foundation task.".to_owned(),
    };
    store_project_plan(&db, &design_id, plan);

    // Without `--force`, pre-seeded refusal still fires.
    let refused = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert_eq!(
        refused,
        PopulateOutcome::SkippedPreSeeded {
            existing: 1,
            tasks: vec![format!("{} ({})", existing.name, existing.id)],
        }
    );

    // With `--force`, the new task is created and wired to `existing`.
    let staged = Populator::run_operator(
        &db,
        &PanicSteps,
        &project_id,
        DEFAULT_MAX_TASKS,
        true,
        &RecordingPublisher::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        staged,
        PopulateOutcome::Staged {
            created: 1,
            edges: 1,
            skipped: 0,
            low_confidence: false,
        }
    );

    let feature_task = db
        .list_tasks(&product_id, Some(&project_id), None, false)
        .unwrap()
        .into_iter()
        .find(|t| t.name == "Build feature on foundation")
        .unwrap();
    let deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: feature_task.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(deps.prerequisites.len(), 1);
    assert_eq!(deps.prerequisites[0].prerequisite_id, existing.id);
    assert_eq!(deps.prerequisites[0].relation, "blocks");
}

#[tokio::test]
async fn stored_project_plan_force_dedups_matching_titles_and_wires_edges_to_existing_row() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);

    // Store while the title is still free; the existing row appears afterward,
    // as when an operator adds or renames a task after plan submission.
    let plan = ProjectPlan {
        entries: vec![plan_entry("Existing foundation"), plan_entry("Build feature")],
        edges: vec![ProposedEdge {
            dependent: "Build feature".to_owned(),
            prerequisite: "Existing foundation".to_owned(),
        }],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Deduplicate the foundation entry onto the existing row.".to_owned(),
    };
    store_project_plan(&db, &design_id, plan);

    let existing = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Existing foundation")
                .build(),
        )
        .unwrap();

    // The second edge names the existing task by id. Point it at the real row
    // now that it exists, keeping the first edge on the title alias.
    let plan = ProjectPlan {
        entries: vec![plan_entry("Existing foundation"), plan_entry("Build feature")],
        edges: vec![
            ProposedEdge {
                dependent: "Build feature".to_owned(),
                prerequisite: "Existing foundation".to_owned(),
            },
            ProposedEdge {
                dependent: "Build feature".to_owned(),
                prerequisite: existing.id.clone(),
            },
        ],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Deduplicate the foundation entry onto the existing row.".to_owned(),
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET plan_json = ?1 WHERE design_task_id = ?2",
            rusqlite::params![serde_json::to_string(&plan).unwrap(), design_id],
        )
        .unwrap();

    let staged = Populator::run_operator(
        &db,
        &PanicSteps,
        &project_id,
        DEFAULT_MAX_TASKS,
        true,
        &RecordingPublisher::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        staged,
        PopulateOutcome::Staged {
            created: 1,
            edges: 1,
            skipped: 1,
            low_confidence: false,
        }
    );

    let tasks: Vec<_> = db
        .list_tasks(&product_id, Some(&project_id), None, false)
        .unwrap()
        .into_iter()
        .filter(|task| task.kind != TaskKind::Design)
        .collect();
    assert_eq!(tasks.len(), 2, "the title match must dedup, not insert");
    assert_eq!(
        tasks.iter().filter(|task| task.name == "Existing foundation").count(),
        1
    );

    let feature = tasks.iter().find(|task| task.name == "Build feature").unwrap();
    let deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: feature.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(deps.prerequisites.len(), 1);
    assert_eq!(deps.prerequisites[0].prerequisite_id, existing.id);
}

#[tokio::test]
async fn stored_project_plan_force_preview_and_apply_reject_cycle_through_deduped_existing_edges() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);

    let prerequisite = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Existing prerequisite")
                .build(),
        )
        .unwrap();

    let plan = ProjectPlan {
        entries: vec![plan_entry("Foundation")],
        edges: vec![ProposedEdge {
            dependent: prerequisite.id.clone(),
            prerequisite: "Foundation".to_owned(),
        }],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "The existing prerequisite precedes the planned foundation.".to_owned(),
    };
    store_project_plan(&db, &design_id, plan);

    let foundation = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Foundation")
                .build(),
        )
        .unwrap();
    db.add_dependency(AddDependencyInput {
        dependent: foundation.id.clone(),
        prerequisite: prerequisite.id.clone(),
        relation: None,
    })
    .unwrap();

    // Existing `Foundation -> Existing prerequisite` closes a cycle with the
    // stored edge `Existing prerequisite -> Foundation` after force dedup.
    // The preview must reject it instead of reporting Valid.
    let preview = Populator::preview(&db, &PanicSteps, &project_id, DEFAULT_MAX_TASKS, true)
        .await
        .unwrap();
    match preview {
        PreviewOutcome::Terminal { outcome, message } => {
            assert!(matches!(outcome, PopulateOutcome::RejectedBadGraph { .. }));
            assert!(
                message.contains("dependency cycle"),
                "unexpected preview message: {message}"
            );
            assert!(
                message.contains(&format!("bossctl work project-plan {design_id}")),
                "preview cycle rejection should direct the operator to inspect the stored plan: {message}"
            );
            assert!(
                !message.contains("boss propose project-plan"),
                "preview cycle rejection must not ask for an impossible post-merge proposal submission: {message}"
            );
        }
        other => panic!("expected preview cycle rejection, got {other:?}"),
    }

    let outcome = Populator::run_operator(
        &db,
        &PanicSteps,
        &project_id,
        DEFAULT_MAX_TASKS,
        true,
        &RecordingPublisher::default(),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, PopulateOutcome::RejectedBadGraph { .. }));
    assert_eq!(project_task_count(&db, &product_id, &project_id), 2);
    let runs = db.list_planner_runs_for_project(&project_id).unwrap();
    assert_eq!(runs[0].outcome, PLANNER_OUTCOME_REJECTED_CYCLE);
    let attention = populate_attention_member(&db, &product_id, &design_id);
    let body = attention.proposed_description.as_deref().unwrap_or_default();
    assert!(
        body.contains(&format!("bossctl work project-plan {design_id}")),
        "cycle rejection should direct the operator to inspect the stored plan: {body}"
    );
    assert!(
        !body.contains("boss propose project-plan"),
        "cycle rejection must not ask for an impossible post-merge proposal submission: {body}"
    );
}

#[tokio::test]
async fn stored_project_plan_force_rejects_design_task_title_collision() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);
    let design_name = match db.get_work_item(&design_id).unwrap() {
        WorkItem::Task(task) => task.name,
        other => panic!("expected design Task, got {other:?}"),
    };

    store_project_plan(
        &db,
        &design_id,
        ProjectPlan {
            entries: vec![plan_entry("Originally unique")],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "One entry.".to_owned(),
        },
    );
    let colliding_plan = ProjectPlan {
        entries: vec![plan_entry(&design_name)],
        edges: vec![],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Collides with the design task after submission.".to_owned(),
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET plan_json = ?1 WHERE design_task_id = ?2",
            rusqlite::params![serde_json::to_string(&colliding_plan).unwrap(), design_id],
        )
        .unwrap();

    let outcome = Populator::run_operator(
        &db,
        &PanicSteps,
        &project_id,
        DEFAULT_MAX_TASKS,
        true,
        &RecordingPublisher::default(),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, PopulateOutcome::RejectedBadGraph { .. }));
    assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
    let runs = db.list_planner_runs_for_project(&project_id).unwrap();
    assert_eq!(runs[0].outcome, PLANNER_OUTCOME_REJECTED_CYCLE);
}

#[tokio::test]
async fn stored_project_plan_for_a_different_design_pr_is_rejected_without_llm_fallback() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);
    store_project_plan(
        &db,
        &design_id,
        ProjectPlan {
            entries: vec![plan_entry("Task A")],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "One entry.".to_owned(),
        },
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/owner/repo/pull/2' WHERE id = ?1",
            [&design_id],
        )
        .unwrap();

    let outcome = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert_eq!(outcome, PopulateOutcome::RejectedStalePlan);
    assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
    let runs = db.list_planner_runs_for_project(&project_id).unwrap();
    assert_eq!(runs[0].outcome, PLANNER_OUTCOME_REJECTED_STALE_PLAN);
    let attention = populate_attention_member(&db, &product_id, &design_id);
    let body = attention.proposed_description.as_deref().unwrap_or_default();
    assert!(body.contains("pull/1"), "attention should name submitted PR: {body}");
    assert!(body.contains("pull/2"), "attention should name current PR: {body}");
    assert!(
        body.contains(&format!("bossctl work project-plan {design_id}")),
        "stale-plan rejection should tell the operator how to inspect the stored plan: {body}"
    );
    assert!(
        !body.contains("boss propose project-plan"),
        "stale-plan rejection must not ask for an impossible post-merge proposal submission: {body}"
    );
}

#[tokio::test]
async fn stored_project_plan_on_the_same_pr_accepts_a_changed_head_sha() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);
    store_project_plan(
        &db,
        &design_id,
        ProjectPlan {
            entries: vec![plan_entry("Task A")],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "One entry.".to_owned(),
        },
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'sha-2' WHERE id = ?1", [&design_id])
        .unwrap();

    let outcome = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert_eq!(
        outcome,
        PopulateOutcome::Staged {
            created: 1,
            edges: 0,
            skipped: 0,
            low_confidence: false,
        }
    );
}

#[tokio::test]
async fn stored_project_plan_preview_is_read_only_and_offline() {
    let db = open();
    let (_product_id, project_id, design_id) = seed(&db);

    let plan = ProjectPlan {
        entries: vec![plan_entry("Task one"), plan_entry("Task two")],
        edges: vec![ProposedEdge {
            dependent: "Task two".to_owned(),
            prerequisite: "Task one".to_owned(),
        }],
        merge_order_hints: vec![],
        confidence: Confidence::Low,
        notes: "Two tasks with low confidence.".to_owned(),
    };
    store_project_plan(&db, &design_id, plan);

    let preview = Populator::preview(&db, &PanicSteps, &project_id, DEFAULT_MAX_TASKS, false)
        .await
        .unwrap();
    match preview {
        PreviewOutcome::Valid { output, low_confidence } => {
            assert!(low_confidence);
            assert_eq!(output.tasks.len(), 2);
            assert_eq!(output.edges.len(), 1);
        }
        other => panic!("expected PreviewOutcome::Valid, got {other:?}"),
    }

    assert!(db.live_planner_run_for_project(&project_id).unwrap().is_none());
    assert_eq!(db.list_planner_runs_for_project(&project_id).unwrap().len(), 0);
}

#[tokio::test]
async fn stored_project_plan_over_cap_fails_loudly_without_llm_fallback() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);

    let plan = ProjectPlan {
        entries: vec![plan_entry("Task A"), plan_entry("Task B")],
        edges: vec![],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Two tasks.".to_owned(),
    };
    store_project_plan(&db, &design_id, plan);

    let outcome = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        1,
        &RecordingPublisher::default(),
    )
    .await;
    assert_eq!(outcome, PopulateOutcome::RejectedTooMany { count: 2, max: 1 });
    assert_eq!(project_task_count(&db, &product_id, &project_id), 0);

    let runs = db.list_planner_runs_for_project(&project_id).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome, PLANNER_OUTCOME_REJECTED_TOO_MANY);
    assert_eq!(runs[0].model.as_deref(), Some(PLANNER_MODEL_PROJECT_PLAN));
    assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);
}

#[tokio::test]
async fn stored_project_plan_invalid_graph_or_footprint_fails_loudly_without_llm_fallback() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);

    let plan = ProjectPlan {
        entries: vec![plan_entry("Task A"), plan_entry("Task B")],
        edges: vec![],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Two tasks.".to_owned(),
    };
    store_project_plan(&db, &design_id, plan);

    // Corrupt stored plan JSON with a cycle to verify re-validation rejects
    // loudly and never falls back to LLM document parsing.
    let cyclic_plan = ProjectPlan {
        entries: vec![plan_entry("Task A"), plan_entry("Task B")],
        edges: vec![
            ProposedEdge {
                dependent: "Task A".to_owned(),
                prerequisite: "Task B".to_owned(),
            },
            ProposedEdge {
                dependent: "Task B".to_owned(),
                prerequisite: "Task A".to_owned(),
            },
        ],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Cyclic.".to_owned(),
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET plan_json = ?1 WHERE design_task_id = ?2",
            rusqlite::params![serde_json::to_string(&cyclic_plan).unwrap(), design_id],
        )
        .unwrap();

    let outcome = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert!(matches!(outcome, PopulateOutcome::RejectedBadGraph { .. }));
    assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
    let runs = db.list_planner_runs_for_project(&project_id).unwrap();
    assert_eq!(runs[0].outcome, PLANNER_OUTCOME_REJECTED_CYCLE);
    let attention = populate_attention_member(&db, &product_id, &design_id);
    let graph_body = attention.proposed_description.as_deref().unwrap_or_default();
    assert!(
        graph_body.contains(&format!("bossctl work project-plan {design_id}")),
        "stored-plan graph rejection should direct the operator to inspect the stored plan: {graph_body}"
    );
    assert!(
        !graph_body.contains("boss propose project-plan"),
        "stored-plan graph rejection must not ask for an impossible post-merge proposal submission: {graph_body}"
    );

    // Now corrupt with an oversized footprint (over the planning target).
    let mut oversized = plan_entry("Too big");
    oversized.estimated_changed_files = boss_protocol::PR_FILE_TARGET as usize + 5;
    let bad_footprint_plan = ProjectPlan {
        entries: vec![oversized],
        edges: vec![],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Oversized.".to_owned(),
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET plan_json = ?1 WHERE design_task_id = ?2",
            rusqlite::params![serde_json::to_string(&bad_footprint_plan).unwrap(), design_id],
        )
        .unwrap();

    let outcome = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert!(matches!(outcome, PopulateOutcome::RejectedInvalidBreakdown { .. }));
    assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
    let runs = db.list_planner_runs_for_project(&project_id).unwrap();
    assert_eq!(runs[0].outcome, PLANNER_OUTCOME_REJECTED_INVALID_BREAKDOWN);
    let item = db.get_work_item(&design_id).unwrap();
    assert!(matches!(item, WorkItem::Task(_)));
    let groups = db
        .list_attention_groups(&product_id, None, Some(&design_id), Some("followup"), None)
        .unwrap();
    let members = db.list_attentions_for_group(&groups[0].id).unwrap();
    let body = members
        .last()
        .and_then(|attention| attention.proposed_description.as_deref())
        .unwrap_or_default();
    assert!(
        body.contains(&format!("bossctl work project-plan {design_id}")),
        "stored-plan breakdown rejection should direct the operator to inspect the stored plan: {body}"
    );
    assert!(
        !body.contains("boss propose project-plan"),
        "stored-plan breakdown rejection must not ask for an impossible post-merge proposal submission: {body}"
    );
}
#[tokio::test]
async fn stored_plan_human_step_creates_human_driven_task_with_bidirectional_deps_and_never_dispatches() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);
    // The design has already produced this plan; keep its own row from
    // becoming the project's first-incomplete execution in the fixture.
    db.update_work_item(
        &design_id,
        WorkItemPatch {
            autostart: Some(false),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let mut early_setup = ProjectPlanEntry {
        target_repo_remote_url: None,
        id: None,
        handle: Some("apple-setup".to_owned()),
        title: "Create Apple app record and profile".to_owned(),
        kind: TaskKind::ProjectTask,
        deliverables: vec![],
        likely_changed_files: vec![],
        estimated_changed_files: 0,
        estimated_changed_lines: 0,
        generated_deletions: None,
        effort: EffortLevel::Small,
        reasoning: "Required before signing works.".to_owned(),
        description: "Checklist:\n- Create app record\n- Create provisioning profile".to_owned(),
        ordinal: Some(0),
        deferred: false,
        human_step: Some(boss_protocol::ProjectPlanHumanStep {
            action: "Create the App Store Connect app record and provisioning profile.".to_owned(),
            why_required: "The TestFlight pipeline ships inert without signing assets.".to_owned(),
            why_human: "Requires Apple Developer sign-in and credential export.".to_owned(),
            done_when: "Both exist in Apple Developer and App Store Connect.".to_owned(),
        }),
    };

    let mut code = plan_entry("Add TestFlight workflow");
    code.handle = Some("workflow".to_owned());

    let mut late_setup = early_setup.clone();
    late_setup.handle = Some("bk-setup".to_owned());
    late_setup.title = "Add Buildkite secrets and pipeline".to_owned();
    late_setup.ordinal = Some(2);
    late_setup.human_step = Some(boss_protocol::ProjectPlanHumanStep {
        action: "Add four Buildkite secrets and create the pipeline.".to_owned(),
        why_required: "Workflow cannot run without secrets and pipeline registration.".to_owned(),
        why_human: "Requires Buildkite admin access.".to_owned(),
        done_when: "Four secrets and the pipeline exist.".to_owned(),
    });
    early_setup.ordinal = Some(0);

    let mut standalone = plan_entry("Add release notes");
    standalone.handle = Some("release-notes".to_owned());

    let plan = ProjectPlan {
        entries: vec![early_setup, code, late_setup, standalone],
        edges: vec![
            ProposedEdge {
                dependent: "workflow".to_owned(),
                prerequisite: "apple-setup".to_owned(),
            },
            ProposedEdge {
                dependent: "bk-setup".to_owned(),
                prerequisite: "workflow".to_owned(),
            },
        ],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "Early setup gates workflow; pipeline setup depends on workflow; release notes can start immediately."
            .to_owned(),
    };
    store_project_plan(&db, &design_id, plan);

    let outcome = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert!(
        matches!(outcome, PopulateOutcome::Staged { created: 4, .. }),
        "{outcome:?}"
    );

    let tasks = db.list_tasks(&product_id, Some(&project_id), None, false).unwrap();
    // `list_tasks` omits the optional `human_driven` column; re-read through
    // `get_work_item` to inspect the full persisted rows.
    let by_name = |name: &str| {
        let id = &tasks.iter().find(|t| t.name == name).unwrap().id;
        match db.get_work_item(id).unwrap() {
            WorkItem::Task(task) => task,
            other => panic!("expected Task, got {other:?}"),
        }
    };
    let apple = by_name("Create Apple app record and profile");
    let workflow = by_name("Add TestFlight workflow");
    let bk = by_name("Add Buildkite secrets and pipeline");
    let standalone = by_name("Add release notes");

    assert!(apple.human_driven);
    assert!(!apple.autostart);
    assert!(
        apple
            .description
            .contains("Action: Create the App Store Connect app record")
    );
    assert!(
        apple
            .description
            .contains("Why required: The TestFlight pipeline ships inert")
    );
    assert!(
        apple
            .description
            .contains("Why human: Requires Apple Developer sign-in")
    );
    assert!(apple.description.contains("Done when: Both exist"));
    assert!(!apple.description.contains("Expected implementation footprint"));

    assert!(!workflow.human_driven);
    assert!(bk.human_driven);
    assert!(!bk.autostart);

    let workflow_deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: workflow.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(workflow_deps.prerequisites.len(), 1);
    assert_eq!(workflow_deps.prerequisites[0].prerequisite_id, apple.id);

    let bk_deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: bk.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(bk_deps.prerequisites.len(), 1);
    assert_eq!(bk_deps.prerequisites[0].prerequisite_id, workflow.id);

    // Early setup has no prerequisites so it is not held back.
    let apple_deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: apple.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert!(apple_deps.prerequisites.is_empty());

    // Staged tasks start with autostart off, so no execution exists yet. Apply
    // the same release patch the owner's Release action uses, then reconcile
    // executions. The human rows must still be skipped; only the code row
    // without a human prerequisite gets an execution.
    for task in [&apple, &workflow, &bk, &standalone] {
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                autostart: Some(true),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    }
    db.reconcile_product_executions(&product_id).unwrap();
    assert!(db.list_executions(Some(&apple.id)).unwrap().is_empty());
    assert!(db.list_executions(Some(&bk.id)).unwrap().is_empty());
    let standalone_executions = db.list_executions(Some(&standalone.id)).unwrap();
    assert_eq!(standalone_executions.len(), 1);
    let workflow_before = db.list_executions(Some(&workflow.id)).unwrap();
    assert_eq!(workflow_before.len(), 1);
    assert_eq!(workflow_before[0].status, ExecutionStatus::WaitingDependency);

    // Completing the early human step releases only the code that depends on
    // it; the later human step still never dispatches.
    db.update_work_item_as_actor(
        &apple.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..WorkItemPatch::default()
        },
        "human",
    )
    .unwrap();
    db.update_work_item_as_actor(
        &apple.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            completion_summary: Some("Apple app record and profile are ready.".to_owned()),
            human_driven: Some(true),
            ..WorkItemPatch::default()
        },
        "human",
    )
    .unwrap();
    match db.get_work_item(&apple.id).unwrap() {
        WorkItem::Task(task) => assert_eq!(task.status, boss_protocol::TaskStatus::Done),
        other => panic!("expected Task, got {other:?}"),
    }
    assert!(
        db.gating_prereqs_for(&workflow.id).unwrap().is_empty(),
        "done human prerequisite must not gate the workflow"
    );
    db.reconcile_product_executions(&product_id).unwrap();
    let workflow_after = db.list_executions(Some(&workflow.id)).unwrap();
    assert_eq!(workflow_after.len(), 1);
    assert_eq!(workflow_after[0].status, ExecutionStatus::Ready);
    assert!(db.list_executions(Some(&bk.id)).unwrap().is_empty());
}

#[tokio::test]
async fn stored_plan_human_steps_are_omitted_when_the_flag_is_off() {
    let db = open();
    let (product_id, project_id, design_id) = seed(&db);

    let mut setup = plan_entry("Create Apple app record");
    setup.handle = Some("apple-setup".to_owned());
    setup.human_step = Some(boss_protocol::ProjectPlanHumanStep {
        action: "Create app record.".to_owned(),
        why_required: "Uploads need it.".to_owned(),
        why_human: "Requires Apple sign-in.".to_owned(),
        done_when: "The app record exists.".to_owned(),
    });
    let mut secrets = setup.clone();
    secrets.title = "Add signing secrets".to_owned();
    secrets.handle = Some("secrets".to_owned());
    let mut code = plan_entry("Add release workflow");
    code.handle = Some("workflow".to_owned());
    let mut script = plan_entry("Add signing script");
    script.handle = Some("script".to_owned());
    let edge = |dependent: &str, prerequisite: &str| ProposedEdge {
        dependent: dependent.to_owned(),
        prerequisite: prerequisite.to_owned(),
    };
    // script -> two human steps -> workflow, naming one step by title.
    let plan = ProjectPlan {
        entries: vec![script, setup, secrets, code],
        edges: vec![
            edge("apple-setup", "script"),
            edge("Add signing secrets", "Create Apple app record"),
            edge("workflow", "secrets"),
        ],
        merge_order_hints: vec![],
        confidence: Confidence::High,
        notes: "A stored human step must not become worker work after the kill switch.".to_owned(),
    };
    store_project_plan(&db, &design_id, plan);
    db.set_project_plan_human_steps(false).unwrap();

    let outcome = Populator::run(
        &db,
        &PanicSteps,
        &ctx(&product_id, &project_id, &design_id),
        DEFAULT_MAX_TASKS,
        &RecordingPublisher::default(),
    )
    .await;
    assert!(
        matches!(outcome, PopulateOutcome::Staged { created: 2, .. }),
        "{outcome:?}"
    );
    let tasks = db.list_tasks(&product_id, Some(&project_id), None, false).unwrap();
    let code_task = tasks
        .iter()
        .find(|task| task.name == "Add release workflow")
        .expect("code task should still materialise");
    assert!(
        tasks
            .iter()
            .all(|task| task.name != "Create Apple app record" && task.name != "Add signing secrets")
    );
    let script_task = tasks
        .iter()
        .find(|task| task.name == "Add signing script")
        .expect("code task should still materialise");
    let deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: code_task.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    let prerequisites: Vec<&str> = deps
        .prerequisites
        .iter()
        .map(|dep| dep.prerequisite_id.as_str())
        .collect();
    assert_eq!(
        prerequisites,
        [script_task.id.as_str()],
        "ordering through the omitted steps is kept"
    );
}
