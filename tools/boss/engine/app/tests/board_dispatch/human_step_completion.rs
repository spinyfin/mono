use super::*;
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_protocol::{
    AddDependencyInput, BoardColumn, BoardDropTarget, CreateChoreInput, FrontendRequest, TaskStatus, WorkItem,
    WorkItemPatch,
};
use boss_work_db::WorkDbTestCreators;

fn task(state: &TestServer, id: &str) -> boss_protocol::Task {
    match state.work_db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected leaf, got {other:?}"),
    }
}

#[tokio::test]
async fn app_done_completes_human_step_and_releases_waiting_cards() {
    for board_drag in [true, false] {
        let (state, _dir) = test_server_state_with_fakes();
        let product =
            create_test_product_with_repo(&state.work_db, "Human steps", Some("git@example.com:human/steps.git"));
        let human = state
            .work_db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("Reconnect network")
                    .human_driven(true)
                    .build(),
            )
            .unwrap();
        let waiting: Vec<_> = (0..4)
            .map(|index| {
                let waiting =
                    create_test_chore_manual(&state.work_db, product.id.clone(), &format!("Continue work {index}"));
                state
                    .work_db
                    .add_dependency(AddDependencyInput {
                        dependent: waiting.id.clone(),
                        prerequisite: human.id.clone(),
                        relation: None,
                    })
                    .unwrap();
                assert_eq!(task(&state, &waiting.id).status, TaskStatus::Blocked);
                waiting
            })
            .collect();
        let sink = make_session_sink();
        state.register_app_session("human-app".into(), sink.clone()).await;
        let ctx = state.dispatch_ctx(&sink, "human-app", "complete-step");
        let request = if board_drag {
            FrontendRequest::MoveWorkItemOnBoard {
                id: human.id.clone(),
                target: BoardDropTarget::new(BoardColumn::Done, None),
                bypass_dispatch_pause: false,
                observed_pause_since_epoch_s: None,
                explicit_status: None,
            }
        } else {
            FrontendRequest::UpdateWorkItem {
                id: human.id.clone(),
                patch: Box::new(WorkItemPatch::builder().status("done").build()),
            }
        };
        route(ctx, request).await;
        let completed = task(&state, &human.id);
        assert_eq!(completed.status, TaskStatus::Done);
        assert_eq!(completed.completion_summary.as_deref(), Some("Marked done in the app"));
        assert!(completed.completed_at.is_some());
        assert_eq!(completed.last_status_actor, "human");
        for waiting in waiting {
            assert!(state.work_db.gating_prereqs_for(&waiting.id).unwrap().is_empty());
            let released = task(&state, &waiting.id);
            assert_eq!(released.status, TaskStatus::Todo);
            assert!(released.blocked_reason.is_none());
        }
    }
}

#[tokio::test]
async fn non_app_updates_and_app_with_kill_switch_off_still_require_summary() {
    for (registered_app, worker) in [(false, false), (false, true), (true, false), (true, true)] {
        let (state, _dir) = test_server_state_with_fakes();
        let product =
            create_test_product_with_repo(&state.work_db, "Human steps", Some("git@example.com:human/steps.git"));
        let human = state
            .work_db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("Confirm network")
                    .human_driven(true)
                    .build(),
            )
            .unwrap();
        let sink = make_session_sink();
        if registered_app {
            state.register_app_session("caller".into(), sink.clone()).await;
            if !worker {
                state.feature_flags.set("app_human_step_completion", false).unwrap();
            }
        }
        let peer_pid = worker.then_some(std::process::id() as libc::pid_t);
        if let Some(pid) = peer_pid {
            state.worker_registry.register(pid, "worker-run");
        }
        // Exercise the shared update handler even if the outer worker RPC gate
        // would reject this request earlier.
        work_items::handle_update_work_item(
            state.dispatch_ctx_with_peer(&sink, "caller", "refused-step", peer_pid),
            FrontendRequest::UpdateWorkItem {
                id: human.id.clone(),
                patch: Box::new(WorkItemPatch::builder().status("done").build()),
            },
        )
        .await;
        sink.close();
        let response = sink.next().await.unwrap();
        match response.payload {
            FrontendEvent::WorkError { message } => assert!(message.contains("completion summary"), "{message}"),
            other => panic!("expected summary refusal, got {other:?}"),
        }
        let unchanged = task(&state, &human.id);
        assert_eq!(unchanged.status, TaskStatus::Todo);
        assert!(unchanged.completion_summary.is_none());
        assert!(unchanged.completed_at.is_none());
    }
}
