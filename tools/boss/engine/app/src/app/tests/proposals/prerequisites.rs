// Prerequisite question answer and dependency redispatch regressions.
use super::*;
mod project;
use serde_json::{Value, json};

fn prerequisites_of(state: &ServerState, task_id: &str) -> Vec<String> {
    state
        .work_db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: task_id.into(),
            direction: Some(boss_protocol::DependencyDirection::Prereqs),
        })
        .unwrap()
        .prerequisites
        .into_iter()
        .map(|edge| edge.prerequisite_id)
        .collect()
}

fn chore_named(state: &ServerState, product_id: &str, name: &str) -> Vec<boss_protocol::Task> {
    state
        .work_db
        .list_tasks(product_id, None, None, false)
        .unwrap()
        .into_iter()
        .filter(|task| task.name == name)
        .collect()
}

const PREREQUISITE_NAME: &str = "Fix the retention-cleanup fixture race";

#[tokio::test]
async fn prerequisite_answer_preserves_project_membership_and_dependency() {
    let (state, _dir, _, task_id) = parked_task_with_question(prerequisite_question_payload()).await;
    let original = question_task(&state, &task_id);
    let unrelated = boss_engine_runtime::test_support::create_test_chore_manual(
        &state.work_db,
        original.product_id.clone(),
        PREREQUISITE_NAME,
    );
    let project = state
        .work_db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&original.product_id)
                .name("Shared fixture repair")
                .no_design_task(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    state
        .work_db
        .update_work_item(
            &task_id,
            boss_protocol::WorkItemPatch {
                project_id: Some(project.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();

    assert!(matches!(
        answer_question(&state, &task_id, true).await,
        FrontendEvent::WorkItemUpdated { .. }
    ));
    let members = state
        .work_db
        .list_tasks(&original.product_id, Some(&project.id), None, false)
        .unwrap();
    let prerequisite = members.iter().find(|t| t.name == PREREQUISITE_NAME).unwrap();
    assert_eq!(prerequisite.kind, boss_protocol::TaskKind::ProjectTask);
    assert_eq!(prerequisite.project_id.as_deref(), Some(project.id.as_str()));
    assert!(prerequisite.ordinal.is_some());
    assert_ne!(prerequisite.id, unrelated.id);
    let boss_work_db::WorkItem::Chore(unchanged) = state.work_db.get_work_item(&unrelated.id).unwrap() else {
        panic!("standalone candidate must remain a chore");
    };
    assert!(unchanged.project_id.is_none());
    assert!(members.iter().any(|t| t.id == task_id));
    assert_eq!(prerequisites_of(&state, &task_id), vec![prerequisite.id.clone()]);
    let tree = state.work_db.get_work_tree(&original.product_id).unwrap();
    assert!(tree.tasks.iter().any(|t| t.id == prerequisite.id));
    assert!(tree.dependencies.iter().any(|edge| edge.dependent_id == task_id
        && edge.prerequisite_id == prerequisite.id
        && edge.relation == "blocks"));
    assert!(
        state
            .work_db
            .gating_prereqs_for(&task_id)
            .unwrap()
            .contains(&prerequisite.id)
    );
    state
        .work_db
        .update_work_item(
            &prerequisite.id,
            boss_protocol::WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(question_task(&state, &task_id).status, boss_protocol::TaskStatus::Todo);
    assert!(
        state
            .work_db
            .list_executions(Some(&task_id))
            .unwrap()
            .iter()
            .any(|e| e.status == boss_protocol::ExecutionStatus::Ready)
    );
}

#[tokio::test]
async fn prerequisite_question_reads_like_the_yes_no_question_and_carries_the_proposed_task() {
    let (state, _dir, _, task_id) = parked_task_with_question(prerequisite_question_payload()).await;
    let task = question_task(&state, &task_id);
    assert!(task.status == boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let question = task.operator_question.unwrap();
    assert_eq!(
        question.text,
        "Create prerequisite task 'Fix the retention-cleanup fixture race'? This task will wait for it."
    );
    assert_eq!(
        question.explanation,
        "CI cannot go green until the fixture is fixed on main."
    );
    assert_eq!(
        question.answer_type,
        boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
            name: PREREQUISITE_NAME.into(),
            brief: "The shared fixture races retention cleanup. Fix it on main.".into(),
            file_count_bypass: None,
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        }
    );
}

#[tokio::test]
async fn prerequisite_yes_creates_chore_edge_and_note_then_redispatches_when_it_completes() {
    let (state, _dir, old_execution, task_id) = parked_task_with_question(prerequisite_question_payload()).await;
    let original = question_task(&state, &task_id);
    let answer = answer_question(&state, &original.short_id.unwrap().to_string(), true).await;
    let FrontendEvent::WorkItemUpdated {
        item: boss_work_db::WorkItem::Task(task),
    } = answer
    else {
        panic!("expected updated task: {answer:?}");
    };

    // The task left Needs Attention and is parked behind its dependency.
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    assert!(task.operator_question.is_none());
    assert!(
        task.autostart,
        "the dependency cascade only redispatches an autostart task"
    );
    let history = state.work_db.list_operator_questions(&task_id).unwrap();
    assert_eq!(history[0].status, boss_protocol::OperatorQuestionStatus::Answered);

    // One new chore, in the same product, carrying the proposed brief, with normal dispatch.
    let created = chore_named(&state, &task.product_id, PREREQUISITE_NAME);
    assert_eq!(created.len(), 1);
    let prerequisite = &created[0];
    assert_eq!(prerequisite.kind, boss_protocol::TaskKind::Chore);
    assert!(prerequisite.project_id.is_none());
    assert_eq!(prerequisite.product_id, task.product_id);
    assert_eq!(
        prerequisite.description,
        "The shared fixture races retention cleanup. Fix it on main."
    );
    assert!(prerequisite.autostart);
    assert_eq!(prerequisite.status, boss_protocol::TaskStatus::Todo);

    // The `blocks` edge: the answered task depends on the new one.
    assert_eq!(prerequisites_of(&state, &task_id), vec![prerequisite.id.clone()]);

    // The brief records the approval.
    let timestamp = chrono::DateTime::from_timestamp(history[0].answered_at.as_ref().unwrap().parse().unwrap(), 0)
        .unwrap()
        .format("%Y-%m-%d %H:%M UTC")
        .to_string();
    assert_eq!(
        task.description,
        format!(
            "Original brief\n\n---\n\n## Prerequisite approved by the repo owner ({timestamp})\n\n\
- **Prerequisite task:** {PREREQUISITE_NAME} (`{}`)\n\
- **Why this task cannot proceed without it:** CI cannot go green until the fixture is fixed on main.\n\
- **Asked by run:** `{old_execution}`\n\n\
The repo owner approved this. The prerequisite task was created and scheduled for dispatch. This task now depends on it (a `blocks` dependency): it stays parked until the prerequisite is done, and it is then dispatched again. When you resume, assume the prerequisite's change is on `main`; do not redo its work here.\n",
            prerequisite.id
        )
    );

    // A repeated answer, by either selector, changes nothing.
    for selector in [&history[0].question.id, &task_id] {
        assert!(matches!(
            answer_question(&state, selector, true).await,
            FrontendEvent::WorkItemUpdated { .. }
        ));
    }
    assert_eq!(chore_named(&state, &task.product_id, PREREQUISITE_NAME).len(), 1);
    assert_eq!(prerequisites_of(&state, &task_id), vec![prerequisite.id.clone()]);
    assert_eq!(question_task(&state, &task_id).description, task.description);
    assert!(matches!(answer_question(&state, &task_id, false).await,
        FrontendEvent::OperatorQuestionError { error: boss_protocol::OperatorQuestionError::Conflict {
            state, answer: Some(boss_protocol::OperatorAnswer::YesNo { value: true })
        }} if state == "answered"));

    // While the prerequisite is open the task is not dispatched ...
    let executions_before = state.work_db.list_executions(Some(&task_id)).unwrap();
    assert!(
        executions_before
            .iter()
            .all(|e| e.status != boss_protocol::ExecutionStatus::Ready)
    );

    // ... and when it completes the existing dependency machinery redispatches it.
    state
        .work_db
        .update_work_item(
            &prerequisite.id,
            boss_protocol::WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let redispatched = question_task(&state, &task_id);
    assert_eq!(redispatched.status, boss_protocol::TaskStatus::Todo);
    assert!(
        state
            .work_db
            .list_executions(Some(&task_id))
            .unwrap()
            .iter()
            .any(|e| e.status == boss_protocol::ExecutionStatus::Ready),
        "the prerequisite completing mints a ready execution for the parked task"
    );
}

#[tokio::test]
async fn prerequisite_yes_links_an_equivalent_open_task_instead_of_duplicating_it() {
    let (state, _dir, _, task_id) = parked_task_with_question(prerequisite_question_payload()).await;
    let product_id = question_task(&state, &task_id).product_id;
    // A finished task of the same name does not count; an open one, however
    // it is spelled, does.
    let finished =
        boss_engine_runtime::test_support::create_test_chore(&state.work_db, product_id.clone(), PREREQUISITE_NAME);
    state
        .work_db
        .update_work_item(
            &finished.id,
            boss_protocol::WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let open = state
        .work_db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product_id.clone())
                .name("  fix the Retention-Cleanup fixture race ")
                .description("Existing brief")
                .force_duplicate(true)
                .build(),
        )
        .unwrap();

    let FrontendEvent::WorkItemUpdated {
        item: boss_work_db::WorkItem::Task(task),
    } = answer_question(&state, &task_id, true).await
    else {
        panic!("expected updated task");
    };
    assert_eq!(prerequisites_of(&state, &task_id), vec![open.id.clone()]);
    assert_eq!(
        state
            .work_db
            .list_tasks(&product_id, None, None, false)
            .unwrap()
            .iter()
            .filter(|t| t.name.trim().eq_ignore_ascii_case(PREREQUISITE_NAME))
            .count(),
        2,
        "the finished task and the existing open one; nothing new was created"
    );
    let boss_work_db::WorkItem::Chore(open_after) = state.work_db.get_work_item(&open.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(open_after.description, "Existing brief");
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    assert!(
        task.description.contains(
            "An equivalent open task already existed, so this task now links to it instead of creating a duplicate."
        ),
        "the brief says the existing task was reused: {}",
        task.description
    );
}

#[tokio::test]
async fn prerequisite_yes_enables_dispatch_on_a_backlog_candidate_and_skips_a_human_blocked_one() {
    let (state, _dir, _, task_id) = parked_task_with_question(prerequisite_question_payload()).await;
    let product_id = question_task(&state, &task_id).product_id;
    let blocked = boss_engine_runtime::test_support::create_test_chore_manual(
        &state.work_db,
        product_id.clone(),
        PREREQUISITE_NAME,
    );
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&blocked.id],
        )
        .unwrap();
    let backlog = state
        .work_db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product_id.clone())
                .name(PREREQUISITE_NAME)
                .autostart(false)
                .force_duplicate(true)
                .build(),
        )
        .unwrap();
    assert!(!backlog.autostart);

    let FrontendEvent::WorkItemUpdated {
        item: boss_work_db::WorkItem::Task(task),
    } = answer_question(&state, &task_id, true).await
    else {
        panic!("expected updated task");
    };
    assert_eq!(prerequisites_of(&state, &task_id), vec![backlog.id.clone()]);
    let boss_work_db::WorkItem::Chore(linked) = state.work_db.get_work_item(&backlog.id).unwrap() else {
        panic!("expected chore");
    };
    assert!(linked.autostart, "the linked backlog task is made dispatchable");
    assert!(
        state
            .work_db
            .list_executions(Some(&backlog.id))
            .unwrap()
            .iter()
            .any(|e| e.status == boss_protocol::ExecutionStatus::Ready)
    );
    assert!(task.description.contains("it has been scheduled for dispatch"));
}

#[tokio::test]
async fn revision_prerequisite_answers_redispatch_only_after_completion() {
    for deduplicate in [false, true] {
        let (state, _dir, asking_execution, revision_id) =
            parked_task_with_question_kind(prerequisite_question_payload(), true).await;
        let revision = question_task(&state, &revision_id);
        let existing = deduplicate.then(|| {
            let chore = boss_engine_runtime::test_support::create_test_chore_manual(
                &state.work_db,
                revision.product_id.clone(),
                PREREQUISITE_NAME,
            );
            state
                .work_db
                .update_work_item(
                    &chore.id,
                    boss_protocol::WorkItemPatch {
                        status: Some("in_review".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            chore
        });
        assert!(matches!(
            answer_question(&state, &revision_id, true).await,
            FrontendEvent::WorkItemUpdated { .. }
        ));
        let chores = chore_named(&state, &revision.product_id, PREREQUISITE_NAME);
        assert_eq!(chores.len(), 1);
        let prerequisite = &chores[0];
        if let Some(existing) = existing {
            assert_eq!(prerequisite.id, existing.id);
        }
        assert!(
            state
                .work_db
                .list_executions(Some(&revision_id))
                .unwrap()
                .iter()
                .any(|e| e.id == asking_execution && e.status == boss_protocol::ExecutionStatus::Failed)
        );
        for status in ["in_review", "done"] {
            let parked = question_task(&state, &revision_id);
            assert_eq!(parked.status, boss_protocol::TaskStatus::Blocked);
            assert_eq!(parked.blocked_reason.as_deref(), Some("dependency"));
            assert!(parked.operator_question.is_none());
            assert!(
                state
                    .work_db
                    .list_executions(Some(&revision_id))
                    .unwrap()
                    .iter()
                    .all(|e| e.status != boss_protocol::ExecutionStatus::Ready)
            );
            state
                .work_db
                .update_work_item(
                    &prerequisite.id,
                    boss_protocol::WorkItemPatch {
                        status: Some(status.into()),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        assert_eq!(
            question_task(&state, &revision_id).status,
            boss_protocol::TaskStatus::Todo
        );
        assert!(
            state
                .work_db
                .list_executions(Some(&revision_id))
                .unwrap()
                .iter()
                .any(|e| e.id != asking_execution
                    && e.status == boss_protocol::ExecutionStatus::Ready
                    && e.kind == boss_protocol::ExecutionKind::RevisionImplementation)
        );
    }
}

#[tokio::test]
async fn prerequisite_dedup_skips_manual_gates_and_restarts_terminal_executions() {
    for gated in [false, true] {
        let (state, _dir, _, task_id) = parked_task_with_question(prerequisite_question_payload()).await;
        let product_id = question_task(&state, &task_id).product_id;
        for (deferred, human_driven) in [(true, false), (false, true)] {
            state
                .work_db
                .create_chore(
                    boss_protocol::CreateChoreInput::builder()
                        .product_id(&product_id)
                        .name(PREREQUISITE_NAME)
                        .deferred(deferred)
                        .human_driven(human_driven)
                        .autostart(false)
                        .force_duplicate(true)
                        .build(),
                )
                .unwrap();
        }
        let candidate = state
            .work_db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(&product_id)
                    .name(PREREQUISITE_NAME)
                    .autostart(false)
                    .force_duplicate(true)
                    .build(),
            )
            .unwrap();
        let prior = state
            .work_db
            .request_execution(
                boss_protocol::RequestExecutionInput::builder()
                    .work_item_id(&candidate.id)
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
                [&prior.id],
            )
            .unwrap();
        let gate = boss_engine_runtime::test_support::create_test_chore_manual(
            &state.work_db,
            product_id,
            "Upstream dependency",
        );
        if gated {
            state
                .work_db
                .add_dependency(boss_protocol::AddDependencyInput {
                    dependent: candidate.id.clone(),
                    prerequisite: gate.id.clone(),
                    relation: None,
                })
                .unwrap();
        }
        assert!(matches!(
            answer_question(&state, &task_id, true).await,
            FrontendEvent::WorkItemUpdated { .. }
        ));
        assert_eq!(prerequisites_of(&state, &task_id), vec![candidate.id.clone()]);
        let executions = state.work_db.list_executions(Some(&candidate.id)).unwrap();
        assert!(executions.iter().any(|e| e.id != prior.id
            && e.status
                == if gated {
                    boss_protocol::ExecutionStatus::WaitingDependency
                } else {
                    boss_protocol::ExecutionStatus::Ready
                }));
        if gated {
            state
                .work_db
                .update_work_item(
                    &gate.id,
                    boss_protocol::WorkItemPatch {
                        status: Some("done".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert!(
                state
                    .work_db
                    .list_executions(Some(&candidate.id))
                    .unwrap()
                    .iter()
                    .any(|e| e.id != prior.id && e.status == boss_protocol::ExecutionStatus::Ready)
            );
        }
    }
}

/// A prerequisite in the revision's own chain keeps the `in_review` release.
#[tokio::test]
async fn same_chain_revision_prerequisite_satisfies_at_in_review() {
    use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
    let (state, _dir) = test_server_state_with_fakes();
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, "RevisionPrereq", Some("git@example.com:rev/prereq.git"));
    let root = create_test_chore_manual(db, product.id.clone(), "Chain root chore");
    let set = |id: &str, status: &str| {
        db.update_work_item(
            id,
            boss_protocol::WorkItemPatch {
                status: Some(status.into()),
                ..Default::default()
            },
        )
        .unwrap();
    };
    db.update_work_item(
        &root.id,
        boss_protocol::WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/example/repo/pull/1".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let revision = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(root.id.as_str())
                .description("Fix failing CI")
                .autostart(false)
                .build(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        )
        .unwrap();
    // Same-chain stacking keeps the in_review relaxation.
    let sibling = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(root.id.as_str())
                .description("Address review findings")
                .autostart(false)
                .build(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        )
        .unwrap();
    set(&revision.id, "in_review");
    assert!(
        db.gating_prereqs_for(&sibling.id).unwrap().is_empty(),
        "an in_review revision in the same chain does not gate the next writer"
    );
}

#[tokio::test]
async fn prerequisite_no_records_the_declined_path_and_redispatches() {
    let (state, _dir, old_execution, task_id) = parked_task_with_question(prerequisite_question_payload()).await;
    let before = question_task(&state, &task_id);
    let tasks_before = state
        .work_db
        .list_tasks(&before.product_id, None, None, false)
        .unwrap()
        .len();
    assert!(matches!(
        answer_question(&state, &task_id, false).await,
        FrontendEvent::WorkItemUpdated { .. }
    ));
    let task = question_task(&state, &task_id);
    assert_eq!(task.status, boss_protocol::TaskStatus::Todo);
    assert!(task.autostart);
    assert!(task.blocked_reason.is_none());
    assert!(task.operator_question.is_none());
    assert!(
        task.description
            .starts_with("Original brief\n\n---\n\n## Recorded answer (")
    );
    assert!(task.description.contains("- **Answer:** No\n"));
    assert!(
        task.description
            .contains("Create prerequisite task 'Fix the retention-cleanup fixture race'? This task will wait for it.")
    );
    assert!(task.description.contains("grants no authorization"));
    assert!(task.description.contains(&format!("`{old_execution}`")));
    assert!(prerequisites_of(&state, &task_id).is_empty());
    assert_eq!(
        state
            .work_db
            .list_tasks(&before.product_id, None, None, false)
            .unwrap()
            .len(),
        tasks_before,
        "a No creates nothing"
    );
    assert!(
        state
            .work_db
            .list_executions(Some(&task_id))
            .unwrap()
            .iter()
            .any(|e| e.status == boss_protocol::ExecutionStatus::Ready && e.id != old_execution),
        "No mints a ready execution so the next worker takes the declined path"
    );
}

#[tokio::test]
async fn racing_prerequisite_approvals_create_one_task_and_one_edge() {
    let (state, _dir, _, task_id) = parked_task_with_question(prerequisite_question_payload()).await;
    let yes = boss_protocol::OperatorAnswer::YesNo { value: true };
    let outcomes: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| state.work_db.answer_operator_question(&task_id, yes.clone())))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| o.as_ref().unwrap().prerequisite_work_item_id.is_some())
            .count(),
        1,
        "exactly one racer performed the approval"
    );
    let product_id = question_task(&state, &task_id).product_id;
    assert_eq!(chore_named(&state, &product_id, PREREQUISITE_NAME).len(), 1);
    assert_eq!(prerequisites_of(&state, &task_id).len(), 1);
}

const FILE_COUNT_SPLIT_NAME: &str = "Extract the first capability";

pub(super) fn file_count_split_payload() -> Value {
    file_count_split_payload_with(48, 30, None)
}

fn file_count_split_payload_with(files: u32, limit: u32, clunky: Option<&str>) -> Value {
    let mut spec = json!({"files": files, "limit": limit});
    if let Some(reason) = clunky {
        spec["split_clunky_reason"] = json!(reason);
    }
    let explanation = if clunky.is_some() {
        format!(
            "Context:\nThe change is {files} files against a limit of {limit}.\nSplit:\nLand the first capability as its own PR, then finish the rest.\nBypass limit:\nKeep one PR with a one-time exception.\nRecommendation:\nI recommend Split because the first PR is a coherent cut."
        )
    } else {
        format!(
            "Context:\nThe change is {files} files against a limit of {limit}.\nRecommendation:\nLand the first capability as its own PR, then finish the rest."
        )
    };
    json!({"outcome":"blocked", "summary": format!("The change is {files} files against a limit of {limit}"), "question":{
        "answer_type":{"kind":"create_prerequisite_task",
            "name": FILE_COUNT_SPLIT_NAME,
            "brief":"Land the first capability as its own PR. The remainder stays on this task.",
            "file_count_bypass": spec},
        "explanation": explanation
    }})
}

fn no_coherent_split_payload() -> Value {
    json!({"outcome":"blocked", "summary":"The change is 48 files against a limit of 30", "question":{
        "answer_type":{"kind":"create_prerequisite_task",
            "name":"",
            "brief":"",
            "file_count_bypass":{"files":48,"limit":30}},
        "explanation":"Context:\nThe change is one generated tree.\nWhy no split:\nStorage and protocol share generated types that cannot land separately.\nYes:\nKeep one PR with a one-time exception.\nNo:\nGo find a split along a capability boundary.\nRecommendation:\nYes, because the generated tree is one unit."
    }})
}

#[tokio::test]
async fn over_limit_split_creates_the_prerequisite_with_no_question() {
    let (state, _dir, old_execution, task_id) = parked_task_with_question(file_count_split_payload()).await;
    let task = question_task(&state, &task_id);
    assert!(
        task.operator_question.is_none(),
        "an over-limit split must not open a question"
    );
    assert!(
        state.work_db.list_operator_questions(&task_id).unwrap().is_empty(),
        "an over-limit split must not store a question row"
    );
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    let created = chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME);
    assert_eq!(created.len(), 1);
    assert_eq!(prerequisites_of(&state, &task_id), vec![created[0].id.clone()]);
    assert!(task.description.contains("Over-limit change split automatically"));
    assert!(task.description.contains(&old_execution));
    assert!(
        !task.description.contains("Bypass limit"),
        "an over-limit split must not offer a file-count bypass: {}",
        task.description
    );
    assert!(
        state
            .work_db
            .list_executions(Some(&task_id))
            .unwrap()
            .iter()
            .all(|e| e.status != boss_protocol::ExecutionStatus::Ready)
    );
}

#[tokio::test]
async fn near_limit_clunky_split_above_allowance_asks_split_or_bypass() {
    let (state, _dir, _, task_id) =
        parked_task_with_question(file_count_split_payload_with(34, 30, Some("shared generated types"))).await;
    let task = question_task(&state, &task_id);
    let question = task.operator_question.expect("near-limit clunky must ask");
    assert!(question.text.contains("34-file"));
    assert!(question.text.contains("4 files (13%)"));
    assert!(question.text.contains("shared generated types"));
    assert!(question.text.contains(FILE_COUNT_SPLIT_NAME));
    assert!(question.answer_type.near_limit_clunky_bypass().is_some());
    assert_eq!(
        question
            .answer_type
            .option_labels()
            .map(|labels| (labels.yes.as_str(), labels.no.as_str())),
        Some(("Split", "Bypass limit"))
    );
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).is_empty());
}

#[tokio::test]
async fn near_limit_named_answers_apply_split_or_scoped_bypass() {
    for choice in ["Split", "Bypass limit"] {
        let (state, _dir, old_execution, task_id) =
            parked_task_with_question(file_count_split_payload_with(34, 30, Some("shared generated types"))).await;
        let response = call_with_peer(
            &state,
            None,
            FrontendRequest::AnswerOperatorQuestion {
                suppress_start: false,
                id: task_id.clone(),
                answer: boss_protocol::OperatorAnswer::MultipleChoice { value: choice.into() },
            },
        )
        .await;
        assert!(
            matches!(response, FrontendEvent::WorkItemUpdated { .. }),
            "{response:?}"
        );
        let task = question_task(&state, &task_id);
        let created = chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME);
        if choice == "Split" {
            assert_eq!(created.len(), 1);
            assert_eq!(prerequisites_of(&state, &task_id), vec![created[0].id.clone()]);
            assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
            assert!(!task.description.contains("BYPASS_CHANGE_FILE_COUNT"));
        } else {
            assert!(created.is_empty());
            assert!(task.description.contains("## Repo owner approval"));
            assert!(
                task.description.contains("up to 34 files (repository limit 30)"),
                "{}",
                task.description
            );
            assert!(task.description.contains("BYPASS_CHANGE_FILE_COUNT"));
            assert!(
                state
                    .work_db
                    .list_executions(Some(&task_id))
                    .unwrap()
                    .iter()
                    .any(|e| e.id != old_execution && !e.status.is_terminal())
            );
        }
    }
}

#[tokio::test]
async fn near_limit_clean_split_above_allowance_creates_the_prerequisite_with_no_question() {
    let (state, _dir, _, task_id) = parked_task_with_question(file_count_split_payload_with(34, 30, None)).await;
    let task = question_task(&state, &task_id);
    assert!(task.operator_question.is_none());
    assert!(state.work_db.list_operator_questions(&task_id).unwrap().is_empty());
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).len(), 1);
    assert!(
        task.file_count_allowance.is_none(),
        "34 files is outside the small-overage allowance"
    );
}

#[tokio::test]
async fn near_limit_boundary_clunky_split_asks_split_or_bypass() {
    let (state, _dir, _, task_id) =
        parked_task_with_question(file_count_split_payload_with(36, 30, Some("shared generated types"))).await;
    let task = question_task(&state, &task_id);
    let question = task.operator_question.expect("36 files is still near the limit");
    assert!(question.text.contains("36-file"));
    assert!(question.text.contains("6 files (20%)"));
    assert!(question.answer_type.near_limit_clunky_bypass().is_some());
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).is_empty());
}

#[tokio::test]
async fn small_overage_counts_are_allowed_and_recorded_without_a_split() {
    for (files, clunky) in [(31, None), (33, Some("shared generated types"))] {
        let (state, _dir, execution, task_id) = live_chore_execution();
        prepare_workspace_teardown(&state, &execution);
        let (proposal, _) = submitted(
            call_with_peer(
                &state,
                Some(std::process::id() as libc::pid_t),
                submit_request(
                    &execution,
                    ProposalKind::RunDone,
                    file_count_split_payload_with(files, 30, clunky),
                ),
            )
            .await,
        );
        assert_eq!(proposal.state, ProposalState::Applied);
        let reason = proposal.decision_reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("Small-overage allowance recorded"),
            "{files} files must take the allowance path: {reason}"
        );
        assert!(reason.contains(&format!("{files} / 30 files")), "{reason}");
        assert!(
            reason.contains("BYPASS_CHANGE_FILE_COUNT=Small-overage allowance:"),
            "the worker must receive the exact bypass directive: {reason}"
        );
        assert!(
            proposal.payload_json.contains("file_count_allowance"),
            "the stored payload must carry the non-terminal marker: {}",
            proposal.payload_json
        );

        let task = question_task(&state, &task_id);
        assert!(task.operator_question.is_none(), "no owner question for {files} files");
        assert!(
            chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).is_empty(),
            "no prerequisite split for {files} files"
        );
        let allowance = task
            .file_count_allowance
            .as_ref()
            .unwrap_or_else(|| panic!("{files} files must record an allowance"));
        assert_eq!(allowance.files, files);
        assert_eq!(allowance.limit, 30);
        assert_eq!(
            allowance.summary,
            format!("{files} / 30 files: within small-overage allowance")
        );
        let recorded_rows: i64 = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_item_file_count_allowances WHERE work_item_id = ?1",
                [&task_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recorded_rows, 1, "the allowance must be durable on the work item");
        state
            .feature_flags
            .set("file_count_small_overage_allowance", false)
            .unwrap();
        assert!(
            crate::app::proposals::Accepted::rederive(&state, &state.work_db, proposal.clone()).is_none(),
            "restart must not finalize a durable acknowledgement after flag-off"
        );
        let (replayed, duplicate) = submitted(
            call_with_peer(
                &state,
                Some(std::process::id() as libc::pid_t),
                submit_request(
                    &execution,
                    ProposalKind::RunDone,
                    file_count_split_payload_with(files, 30, clunky),
                ),
            )
            .await,
        );
        assert!(duplicate);
        assert_eq!(replayed.id, proposal.id);
        assert_eq!(state.work_db.execution_run_done_outcome(&execution).unwrap(), None);
        let stored = state
            .work_db
            .list_executions(Some(&task_id))
            .unwrap()
            .into_iter()
            .find(|item| item.id == execution)
            .unwrap();
        assert!(
            !stored.status.is_terminal(),
            "the allowance acknowledgement must leave the worker running to push"
        );
    }
}

#[tokio::test]
async fn small_overage_no_coherent_split_is_allowed_without_a_question() {
    let (state, _dir, execution, task_id) = live_chore_execution();
    prepare_workspace_teardown(&state, &execution);
    let payload = json!({"outcome":"blocked", "summary":"The 31-file change is one generated tree", "question":{
        "answer_type":{"kind":"create_prerequisite_task",
            "name":"",
            "brief":"",
            "file_count_bypass":{"files":31,"limit":30}},
        "explanation":"Context:\nThe change is one generated tree.\nWhy no split:\nThe generated files cannot land separately.\nYes:\nKeep one PR.\nNo:\nGo find a split.\nRecommendation:\nYes, because the generated tree is one unit."
    }});
    let (proposal, _) = submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, payload),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    assert!(
        proposal
            .decision_reason
            .as_deref()
            .unwrap_or_default()
            .contains("Small-overage allowance recorded"),
        "{}",
        proposal.decision_reason.as_deref().unwrap_or_default()
    );
    let task = question_task(&state, &task_id);
    assert!(task.operator_question.is_none());
    assert_eq!(
        task.file_count_allowance.as_ref().map(|allowance| allowance.files),
        Some(31)
    );
    assert!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).is_empty());
}

#[tokio::test]
async fn small_overage_revision_growth_past_the_band_takes_the_split_path() {
    let (state, _dir, execution, revision_id) =
        parked_task_with_question_route(file_count_split_payload_with(31, 30, None), true, None).await;
    let revision = question_task(&state, &revision_id);
    assert_eq!(
        revision.file_count_allowance.as_ref().map(|a| a.files),
        Some(31),
        "the first in-band revision report records the allowance on the revision"
    );
    let root_id = revision.parent_task_id.clone().expect("revision has a chain root");
    assert_eq!(
        question_task(&state, &root_id)
            .file_count_allowance
            .as_ref()
            .map(|a| a.files),
        Some(31),
        "the allowance rolls up to the PR-owning chain root"
    );

    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(
                &execution,
                ProposalKind::RunDone,
                file_count_split_payload_with(34, 30, None),
            ),
        )
        .await,
    );

    let revision = question_task(&state, &revision_id);
    assert_eq!(revision.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(revision.blocked_reason.as_deref(), Some("dependency"));
    assert!(
        revision.file_count_allowance.is_none(),
        "an out-of-band observation clears the revision allowance"
    );
    assert!(
        question_task(&state, &root_id).file_count_allowance.is_none(),
        "an out-of-band observation clears the PR root allowance"
    );
    assert_eq!(
        chore_named(&state, &revision.product_id, FILE_COUNT_SPLIT_NAME).len(),
        1,
        "34 files must take the existing prerequisite split path"
    );
}

#[tokio::test]
async fn small_overage_kill_switch_restores_the_split_path() {
    let (state, _dir, execution, task_id) = live_chore_execution();
    prepare_workspace_teardown(&state, &execution);
    state
        .feature_flags
        .set("file_count_small_overage_allowance", false)
        .unwrap();
    let (proposal, _) = submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(
                &execution,
                ProposalKind::RunDone,
                file_count_split_payload_with(31, 30, None),
            ),
        )
        .await,
    );
    assert!(
        !proposal.payload_json.contains("file_count_allowance"),
        "flag-off payloads must not retain the allowance marker: {}",
        proposal.payload_json
    );
    let task = question_task(&state, &task_id);
    assert!(task.file_count_allowance.is_none());
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).len(), 1);
    assert!(state.work_db.list_operator_questions(&task_id).unwrap().is_empty());
    let allowance_rows: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM work_item_file_count_allowances", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(allowance_rows, 0, "the kill switch must write no allowance rows");
}

#[tokio::test]
async fn no_coherent_split_asks_whether_to_keep_one_pr() {
    let (state, _dir, _, task_id) = parked_task_with_question(no_coherent_split_payload()).await;
    let task = question_task(&state, &task_id);
    let question = task.operator_question.expect("no coherent split must ask");
    assert_eq!(
        question.text,
        "This 48-file change (limit 30) has no coherent split. Keep it in one PR?"
    );
    assert!(question.answer_type.no_coherent_split().is_some());
    assert!(question.answer_type.option_labels().is_none());
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).is_empty());
}

#[tokio::test]
async fn over_limit_split_on_ci_failure_keeps_the_domain_hold() {
    let (state, _dir, execution, task_id) = live_chore_execution();
    prepare_workspace_teardown(&state, &execution);
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure', blocked_detail = 'build failed'
             WHERE id = ?1",
            rusqlite::params![task_id],
        )
        .unwrap();
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, file_count_split_payload()),
        )
        .await,
    );
    let task = question_task(&state, &task_id);
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("ci_failure"));
    let created = chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME);
    assert_eq!(prerequisites_of(&state, &task_id), vec![created[0].id.clone()]);
    assert_eq!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).len(), 1);
    assert!(task.description.contains("Over-limit change split automatically"));
    assert!(state.work_db.list_operator_questions(&task_id).unwrap().is_empty());
}

#[tokio::test]
async fn over_limit_split_on_a_terminal_parent_does_not_reopen_it() {
    let (state, _dir, execution, task_id) = live_chore_execution();
    prepare_workspace_teardown(&state, &execution);
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'done', blocked_reason = NULL WHERE id = ?1",
            rusqlite::params![task_id],
        )
        .unwrap();
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, file_count_split_payload()),
        )
        .await,
    );
    let task = question_task(&state, &task_id);
    assert_eq!(task.status, boss_protocol::TaskStatus::Done);
    assert!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).is_empty());
    let finished = state
        .work_db
        .list_executions(Some(&task_id))
        .unwrap()
        .into_iter()
        .find(|item| item.id == execution)
        .unwrap();
    assert!(finished.status.is_terminal(), "{:?}", finished.status);
}

#[tokio::test]
async fn auto_apply_error_still_terminalizes_the_execution() {
    let (state, _dir, execution, task_id) = live_chore_execution();
    prepare_workspace_teardown(&state, &execution);
    let other = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let foreign = state
        .work_db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&other.id)
                .name("Other product project")
                .no_design_task(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET project_id = ?2, description = ?3 WHERE id = ?1",
            rusqlite::params![task_id, foreign.id, "x".repeat(501)],
        )
        .unwrap();
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, file_count_split_payload()),
        )
        .await,
    );
    let task = question_task(&state, &task_id);
    assert!(chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).is_empty());
    let finished = state
        .work_db
        .list_executions(Some(&task_id))
        .unwrap()
        .into_iter()
        .find(|item| item.id == execution)
        .unwrap();
    assert!(finished.status.is_terminal(), "{:?}", finished.status);
    assert_eq!(task.description, "x".repeat(501));
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(task.operator_question.is_some());
    // Repair the invalid project so the stored question can carry out Yes.
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET project_id = NULL WHERE id = ?1", [&task_id])
        .unwrap();
    assert!(matches!(
        answer_question(&state, &task_id, true).await,
        FrontendEvent::WorkItemUpdated { .. }
    ));
    let created = chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME);
    assert_eq!(created.len(), 1);
    assert_eq!(prerequisites_of(&state, &task_id), vec![created[0].id.clone()]);
}

const LINK_PR_URL: &str = "https://github.com/acme/widget/pull/9";
const LINK_OWNER_NAME: &str = "Land the wiring";

fn bind_pr(state: &ServerState, task_id: &str, url: &str) {
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            rusqlite::params![task_id, url],
        )
        .unwrap();
}

fn link_question_payload(existing_pr: &str) -> Value {
    json!({"outcome":"blocked", "summary":"Need the other PR first", "question":{
        "answer_type":{"kind":"link_prerequisite_task", "existing_pr": existing_pr},
        "explanation":"The other change is already in review."
    }})
}

async fn parked_asking_task_with_pr_owner() -> (Arc<ServerState>, tempfile::TempDir, String, String, String) {
    let (state, dir, execution, task_id) = live_chore_execution();
    prepare_workspace_teardown(&state, &execution);
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'project_task', description = 'Original brief' WHERE id = ?1",
            rusqlite::params![task_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET kind = 'task_implementation' WHERE id = ?1",
            rusqlite::params![execution],
        )
        .unwrap();
    }
    let product_id = question_task(&state, &task_id).product_id;
    let owner =
        boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product_id, LINK_OWNER_NAME);
    bind_pr(&state, &owner.id, LINK_PR_URL);
    (state, dir, execution, task_id, owner.id)
}

#[tokio::test]
async fn create_question_that_names_a_bound_pr_is_stored_as_a_link() {
    let (state, _dir, execution, task_id, owner_id) = parked_asking_task_with_pr_owner().await;
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(
                &execution,
                ProposalKind::RunDone,
                json!({"outcome":"blocked", "summary":"Need the other PR first", "question":{
                    "answer_type":{"kind":"create_prerequisite_task",
                        "name":"Land hook wiring",
                        "brief": format!("Finish {LINK_PR_URL} on main.")},
                    "explanation":"The other change is already in review."
                }}),
            ),
        )
        .await,
    );
    let question = question_task(&state, &task_id).operator_question.unwrap();
    assert_eq!(
        question.text,
        "Wait for 'Land the wiring' (acme/widget#9)? This task will wait for it."
    );
    match question.answer_type {
        boss_protocol::OperatorAnswerType::LinkPrerequisiteTask {
            work_item_id,
            name,
            pr_url,
            ..
        } => {
            assert_eq!(work_item_id, owner_id);
            assert_eq!(name, LINK_OWNER_NAME);
            assert_eq!(pr_url.as_deref(), Some(LINK_PR_URL));
        }
        other => panic!("expected a stored link question, got {other:?}"),
    }
}

#[tokio::test]
async fn link_yes_parks_behind_the_named_owner_without_creating() {
    let (state, _dir, execution, task_id, owner_id) = parked_asking_task_with_pr_owner().await;
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, link_question_payload(LINK_PR_URL)),
        )
        .await,
    );
    let question = question_task(&state, &task_id).operator_question.unwrap();
    assert_eq!(
        question.text,
        "Wait for 'Land the wiring' (acme/widget#9)? This task will wait for it."
    );
    let task = match answer_question(&state, &task_id, true).await {
        FrontendEvent::WorkItemUpdated {
            item: boss_work_db::WorkItem::Task(task),
        } => task,
        other => panic!("expected updated task, got {other:?}"),
    };
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(prerequisites_of(&state, &task_id), vec![owner_id.clone()]);
    assert_eq!(chore_named(&state, &task.product_id, LINK_OWNER_NAME).len(), 1);
    assert!(
        task.description
            .contains("This task now waits for the named existing task.")
    );
    assert!(!task.description.contains("instead of creating a duplicate"));
}

#[tokio::test]
async fn link_no_leaves_the_named_owner_untouched() {
    let (state, _dir, execution, task_id, owner_id) = parked_asking_task_with_pr_owner().await;
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, link_question_payload(LINK_PR_URL)),
        )
        .await,
    );
    let task = match answer_question(&state, &task_id, false).await {
        FrontendEvent::WorkItemUpdated {
            item: boss_work_db::WorkItem::Task(task),
        } => task,
        other => panic!("expected updated task, got {other:?}"),
    };
    assert!(prerequisites_of(&state, &task_id).is_empty());
    assert_eq!(chore_named(&state, &task.product_id, LINK_OWNER_NAME).len(), 1);
    assert_eq!(owner_id, chore_named(&state, &task.product_id, LINK_OWNER_NAME)[0].id);
    assert!(task.description.contains("The repo owner recorded this decline"));
}

#[tokio::test]
async fn link_question_for_an_unbound_pr_is_rejected() {
    let (state, _dir, execution, task_id) = live_chore_execution();
    prepare_workspace_teardown(&state, &execution);
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'project_task', description = 'Original brief' WHERE id = ?1",
            rusqlite::params![task_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET kind = 'task_implementation' WHERE id = ?1",
            rusqlite::params![execution],
        )
        .unwrap();
    }
    let (proposal, _) = submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, link_question_payload(LINK_PR_URL)),
        )
        .await,
    );
    assert_eq!(proposal.state, boss_protocol::ProposalState::Rejected);
    let reason = proposal.decision_reason.expect("rejected link must name why");
    assert!(reason.contains("no open task owns the pull request"), "{reason}");
    assert!(question_task(&state, &task_id).operator_question.is_none());
}

#[tokio::test]
async fn worker_pr_created_refuses_non_default_base_without_binding() {
    struct ParentBranch;
    impl boss_work_db::PrStateChecker for ParentBranch {
        fn check(&self, _: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
            Ok(boss_work_db::PrOpenState::Open)
        }
        fn base_verdict(&self, _: &str) -> anyhow::Result<boss_work_db::PrBaseVerdict> {
            Ok(boss_work_db::PrBaseVerdict::Refused(
                boss_github::require_default_branch(Some("feature/parent"), Some("main")).unwrap_err(),
            ))
        }
    }
    let fx = WorkerFixture::with_state(test_server_state_with_pr_state_checker(Arc::new(ParentBranch)));
    let response = submit(
        &fx,
        ProposalKind::PrCreated,
        json!({"pr_url":"https://github.com/o/r/pull/1"}),
    )
    .await;
    let FrontendEvent::ProposalRejected { error } = response else {
        panic!("{response:?}")
    };
    assert!(format!("{error:?}").contains("feature/parent"));
    let item = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap();
    let boss_work_db::WorkItem::Chore(task) = item else {
        panic!("expected chore")
    };
    assert!(task.pr_url.is_none());
}

#[tokio::test]
async fn accepted_pr_created_replay_survives_base_lookup_outage() {
    struct Once(std::sync::atomic::AtomicUsize);
    impl boss_work_db::PrStateChecker for Once {
        fn check(&self, _: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
            Ok(boss_work_db::PrOpenState::Open)
        }
        fn base_verdict(&self, _: &str) -> anyhow::Result<boss_work_db::PrBaseVerdict> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                anyhow::bail!("GitHub unavailable");
            }
            Ok(boss_work_db::PrBaseVerdict::DefaultBranch)
        }
    }
    let checker = Arc::new(Once(std::sync::atomic::AtomicUsize::new(0)));
    let fx = WorkerFixture::with_state(test_server_state_with_pr_state_checker(checker.clone()));
    for _ in 0..2 {
        let response = call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::PrCreated,
                json!({"pr_url": "https://github.com/o/r/pull/42"}),
                "published",
            ),
        )
        .await;
        assert!(
            matches!(response, FrontendEvent::ProposalSubmitted { .. }),
            "{response:?}"
        );
    }
    assert_eq!(checker.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}
