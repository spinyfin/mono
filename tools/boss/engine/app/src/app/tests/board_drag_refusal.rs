//! A refused board drag is answered with a structured `WorkItemRefused`
//! (machine-readable code + plain-language reason + optional next step), not
//! a bare error string, so the app can show it next to the dragged card.

use super::*;
use crate::app::projects::handle_reorder_project_tasks;
use crate::app::work_items::{handle_move_work_item_on_board, handle_update_work_item};
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED;
use boss_protocol::{
    BoardColumn, BoardDropTarget, BoardRefusalAction, BoardRefusalCode, FrontendRequest, TaskStatus, WorkItem,
    WorkItemPatch,
};

/// Like `test_server_state_with_fakes`, with the PR open/merged/closed probe
/// answering `pr_state` for every PR.
fn state_with_pr_state(pr_state: boss_work_db::PrOpenState) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_pr_state_checker(Arc::new(boss_work_db::FakePrStateChecker::always(pr_state)))
}

fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-board-drag-refusal")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let envelope = sink.next().await.expect("handler must send a response");
    assert_eq!(
        envelope.request_id.as_deref(),
        Some("req-board-drag-refusal"),
        "the response must carry the request's id so the app can correlate it"
    );
    assert!(sink.next().await.is_none(), "handler must send exactly one response");
    envelope.payload
}

fn drop_on(id: &str, column: BoardColumn) -> FrontendRequest {
    FrontendRequest::MoveWorkItemOnBoard {
        id: id.to_owned(),
        target: BoardDropTarget::new(column, None),
        bypass_dispatch_pause: false,
        observed_pause_since_epoch_s: None,
        explicit_status: None,
    }
}

/// The motivating case: an item that already owns a PR is dragged to Doing.
/// Dispatch refuses a fresh implementation run, the engine rolls the status
/// back, and the reply names the PR and points at revisions.
#[tokio::test]
async fn drag_to_doing_of_item_with_bound_pr_is_refused_with_code_and_reason() {
    let (state, _dir) = state_with_pr_state(boss_work_db::PrOpenState::Open);
    let product = create_test_product_with_repo(
        &state.work_db,
        "BoardDragRefusal",
        Some("git@example.com:board/drag-refusal.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Post-merge follow-up");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                pr_url: Some("https://github.com/example/repo/pull/3163".to_owned()),
                ..Default::default()
            },
        )
        .expect("bind a PR");

    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;

    match sole_response(&sink).await {
        FrontendEvent::WorkItemRefused {
            id,
            code,
            message,
            suggested_action,
        } => {
            assert_eq!(id, chore.id);
            assert_eq!(code, BoardRefusalCode::BoundPr);
            assert_eq!(
                message,
                "This item already has a PR (#3163). To change it, add a revision."
            );
            assert_eq!(suggested_action, Some(BoardRefusalAction::AddRevision));
        }
        other => panic!("expected WorkItemRefused, got {other:?}"),
    }

    match state.work_db.get_work_item(&chore.id).expect("get") {
        WorkItem::Task(t) | WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Todo, "the refused drag must roll the status back")
        }
        other => panic!("expected chore, got {other:?}"),
    }
}

/// A drop that names something that is not a card is refused with a code too,
/// instead of a bare error.
#[tokio::test]
async fn drop_of_unknown_item_is_refused_as_not_a_card() {
    let (state, _dir) = test_server_state_with_fakes();
    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on("task_missing", BoardColumn::Doing)).await;
    match sole_response(&sink).await {
        FrontendEvent::WorkItemRefused { code, message, .. } => {
            assert_eq!(code, BoardRefusalCode::NotACard);
            assert!(!message.is_empty());
        }
        other => panic!("expected WorkItemRefused, got {other:?}"),
    }
}

/// A repo-less item dragged to Doing is refused up front with the missing-repo
/// code and a sentence naming the item by title, not by internal id.
#[tokio::test]
async fn drag_to_doing_without_a_repo_is_refused_in_plain_language() {
    let (state, _dir) = test_server_state_with_fakes();
    let product =
        create_test_product_with_repo(&state.work_db, "NoRepoBoard", Some("git@example.com:board/no-repo.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Needs a home");
    // Clear the product default so the chore resolves to no repo.
    state
        .work_db
        .update_work_item(
            &product.id,
            WorkItemPatch {
                repo_remote_url: Some(String::new()),
                ..Default::default()
            },
        )
        .expect("clear product repo");

    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;

    match sole_response(&sink).await {
        FrontendEvent::WorkItemRefused { code, message, .. } => {
            assert_eq!(code, BoardRefusalCode::MissingRepo);
            assert!(message.contains("Needs a home"), "must name the item, got: {message}");
            assert!(
                !message.contains(&chore.id),
                "must not leak the internal id, got: {message}"
            );
        }
        other => panic!("expected WorkItemRefused, got {other:?}"),
    }
}

/// Only board gestures get the structured refusal: a plain `UpdateWorkItem`
/// (the CLI's path) is still answered with a `WorkError`.
#[tokio::test]
async fn plain_update_work_item_refusal_stays_a_work_error() {
    let (state, _dir) = test_server_state_with_fakes();
    let product = create_test_product_with_repo(
        &state.work_db,
        "UpdateCompat",
        Some("git@example.com:board/update-compat.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Already has a PR");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                pr_url: Some("https://github.com/example/repo/pull/3164".to_owned()),
                ..Default::default()
            },
        )
        .expect("bind a PR");

    let sink = make_session_sink();
    let req = FrontendRequest::UpdateWorkItem {
        id: chore.id.clone(),
        patch: Box::new(WorkItemPatch::builder().status("active").build()),
    };
    handle_update_work_item(dispatch(&state, &sink), req).await;

    match sole_response(&sink).await {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, "Work already has a bound PR; use a revision to change it");
        }
        other => panic!("expected WorkError for a non-board caller, got {other:?}"),
    }
}

fn bind_pr(state: &Arc<ServerState>, id: &str, status: Option<&str>) {
    let mut patch = WorkItemPatch::builder()
        .pr_url("https://github.com/example/repo/pull/3170")
        .build();
    patch.status = status.map(str::to_owned);
    state.work_db.update_work_item(id, patch).expect("bind a PR");
}

/// A merged item (status `done`) can't take a revision, so its bound-PR
/// refusal must not offer one and must not tell the user to add one.
#[tokio::test]
async fn drag_of_merged_item_to_doing_offers_no_revision() {
    let (state, _dir) = test_server_state_with_fakes();
    let product =
        create_test_product_with_repo(&state.work_db, "MergedBoard", Some("git@example.com:board/merged.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Already shipped");
    bind_pr(&state, &chore.id, Some("done"));

    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;

    match sole_response(&sink).await {
        FrontendEvent::WorkItemRefused {
            code,
            message,
            suggested_action,
            ..
        } => {
            assert_eq!(code, BoardRefusalCode::BoundPrNotRevisable);
            assert_eq!(suggested_action, None, "a merged PR cannot take a revision");
            assert!(message.contains("#3170"), "must name the PR, got: {message}");
            assert!(!message.contains("add a revision"), "got: {message}");
        }
        other => panic!("expected WorkItemRefused, got {other:?}"),
    }
}

/// Drag an item with a bound PR (still `todo`) to Doing under a probe that
/// reports `pr_state`, and return the refusal.
async fn bound_pr_refusal(
    pr_state: boss_work_db::PrOpenState,
) -> (Option<BoardRefusalAction>, BoardRefusalCode, String) {
    let (state, _dir) = state_with_pr_state(pr_state);
    let product = create_test_product_with_repo(&state.work_db, "ProbeBoard", Some("git@example.com:board/probe.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Probed");
    bind_pr(&state, &chore.id, None);
    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;
    match sole_response(&sink).await {
        FrontendEvent::WorkItemRefused {
            code,
            message,
            suggested_action,
            ..
        } => (suggested_action, code, message),
        other => panic!("expected WorkItemRefused, got {other:?}"),
    }
}

/// A closed-unmerged PR cannot take a revision, so no revision is offered.
#[tokio::test]
async fn drag_of_item_with_closed_unmerged_pr_offers_no_revision() {
    let (action, code, message) = bound_pr_refusal(boss_work_db::PrOpenState::ClosedUnmerged).await;
    assert_eq!(code, BoardRefusalCode::BoundPrNotRevisable);
    assert_eq!(action, None);
    assert!(
        message.contains("#3170") && message.contains("closed"),
        "got: {message}"
    );
    assert!(!message.contains("add a revision"), "got: {message}");
}

/// A merged PR whose card has not reached Done yet (cached status is not
/// Done) is still not revisable: the live probe is what says so.
#[tokio::test]
async fn drag_of_merged_pr_item_not_yet_done_offers_no_revision() {
    let (action, code, message) = bound_pr_refusal(boss_work_db::PrOpenState::Merged).await;
    assert_eq!(code, BoardRefusalCode::BoundPrNotRevisable);
    assert_eq!(action, None);
    assert!(message.contains("merged"), "got: {message}");
    assert!(!message.contains("add a revision"), "got: {message}");
}

/// A probe that errors (GitHub unreachable) leaves the state unknown: the
/// refusal says the item can't be run again, offers no revision, and the
/// status patch is rolled back.
#[tokio::test]
async fn bound_pr_refusal_with_failing_probe_offers_no_action_and_rolls_back() {
    struct FailingChecker;
    impl boss_work_db::PrStateChecker for FailingChecker {
        fn check(&self, _pr_url: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
            anyhow::bail!("gh unreachable")
        }
    }
    let (state, _dir) = test_server_state_with_pr_state_checker(Arc::new(FailingChecker));
    let product = create_test_product_with_repo(&state.work_db, "FailBoard", Some("git@example.com:board/fail.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Unprobed");
    bind_pr(&state, &chore.id, None);
    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;
    match sole_response(&sink).await {
        FrontendEvent::WorkItemRefused {
            code,
            message,
            suggested_action,
            ..
        } => {
            assert_eq!(code, BoardRefusalCode::BoundPr);
            assert_eq!(suggested_action, None);
            assert!(message.contains("so it can't be run again"), "got: {message}");
        }
        other => panic!("expected WorkItemRefused, got {other:?}"),
    }
    match state.work_db.get_work_item(&chore.id).expect("chore") {
        WorkItem::Chore(task) | WorkItem::Task(task) => assert_ne!(task.status, TaskStatus::Active),
        other => panic!("unexpected item {other:?}"),
    }
}

/// An open PR is the one case that offers the revision action.
#[tokio::test]
async fn drag_of_item_with_open_pr_offers_add_revision() {
    let (action, code, _) = bound_pr_refusal(boss_work_db::PrOpenState::Open).await;
    assert_eq!(code, BoardRefusalCode::BoundPr);
    assert_eq!(action, Some(BoardRefusalAction::AddRevision));
}

/// An explicit-status board request is refused with the same structured
/// result as a drop, not a bare `WorkError`.
#[tokio::test]
async fn refused_explicit_status_board_request_returns_work_item_refused() {
    let (state, _dir) = state_with_pr_state(boss_work_db::PrOpenState::Open);
    let product = create_test_product_with_repo(
        &state.work_db,
        "ExplicitRefused",
        Some("git@example.com:board/explicit.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Has a PR");
    bind_pr(&state, &chore.id, None);

    let sink = make_session_sink();
    let req = FrontendRequest::MoveWorkItemOnBoard {
        id: chore.id.clone(),
        target: BoardDropTarget::new(BoardColumn::Backlog, None),
        bypass_dispatch_pause: false,
        observed_pause_since_epoch_s: None,
        explicit_status: Some(TaskStatus::Active),
    };
    handle_move_work_item_on_board(dispatch(&state, &sink), req).await;

    match sole_response(&sink).await {
        FrontendEvent::WorkItemRefused { id, code, .. } => {
            assert_eq!(id, chore.id);
            assert_eq!(code, BoardRefusalCode::BoundPr);
        }
        other => panic!("expected WorkItemRefused, got {other:?}"),
    }
}

/// A blocked card dropped on its own column is a reorder, but an explicit
/// status choice still unblocks it.
#[tokio::test]
async fn explicit_status_unblocks_a_blocked_card_in_its_own_column() {
    let (state, _dir) = test_server_state_with_fakes();
    let product = create_test_product_with_repo(
        &state.work_db,
        "ExplicitUnblock",
        Some("git@example.com:board/unblock.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Stuck");
    state
        .work_db
        .update_work_item(&chore.id, WorkItemPatch::builder().status("blocked").build())
        .expect("block");

    let sink = make_session_sink();
    let req = FrontendRequest::MoveWorkItemOnBoard {
        id: chore.id.clone(),
        target: BoardDropTarget::new(BoardColumn::Backlog, None),
        bypass_dispatch_pause: false,
        observed_pause_since_epoch_s: None,
        explicit_status: Some(TaskStatus::Todo),
    };
    handle_move_work_item_on_board(dispatch(&state, &sink), req).await;

    match sole_response(&sink).await {
        FrontendEvent::WorkItemUpdated {
            item: WorkItem::Task(t) | WorkItem::Chore(t),
        } => assert_eq!(t.status, TaskStatus::Todo),
        other => panic!("expected WorkItemUpdated, got {other:?}"),
    }
}

/// A rejected Move Up/Down reorder (the ordering names a task that is not in
/// the project) is a coded refusal on the moved card; the CLI form (no moved
/// card) stays a plain `WorkError`.
#[tokio::test]
async fn rejected_reorder_is_refused_with_code_on_the_moved_card() {
    let (state, _dir) = test_server_state_with_fakes();
    let product = create_test_product_with_repo(
        &state.work_db,
        "ReorderRefused",
        Some("git@example.com:board/reorder.git"),
    );
    let project = state
        .work_db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product.id.clone(),
            name: "P".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .expect("project");

    let reorder = |moved_task_id: Option<String>| FrontendRequest::ReorderProjectTasks {
        project_id: project.id.clone(),
        task_ids: vec!["task_not_in_project".to_owned()],
        moved_task_id,
    };

    let sink = make_session_sink();
    handle_reorder_project_tasks(
        dispatch(&state, &sink).into_catalog(),
        reorder(Some("task_moved".to_owned())),
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::WorkItemRefused { id, code, message, .. } => {
            assert_eq!(id, "task_moved");
            assert_eq!(code, BoardRefusalCode::ReorderRejected);
            assert!(!message.contains("task_not_in_project"), "got: {message}");
        }
        other => panic!("expected WorkItemRefused, got {other:?}"),
    }

    let sink = make_session_sink();
    handle_reorder_project_tasks(dispatch(&state, &sink).into_catalog(), reorder(None)).await;
    match sole_response(&sink).await {
        FrontendEvent::WorkError { .. } => {}
        other => panic!("expected WorkError for a non-board caller, got {other:?}"),
    }
}

#[tokio::test]
async fn board_drag_on_bounced_todo_with_pr_restores_in_review_and_starts_review() {
    let (state, _dir) = state_with_pr_state(boss_work_db::PrOpenState::Open);
    let product = create_test_product_with_repo(
        &state.work_db,
        "BouncedBoard",
        Some("git@example.com:board/bounced.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Bounced with PR");
    bind_pr(&state, &chore.id, Some("todo"));
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET autostart = 0, dispatch_failed_reason = 'no_eligible_host',
                              dispatch_failed_error = 'local quarantined', dispatch_failed_at = '1000'
             WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();

    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;
    match sole_response(&sink).await {
        FrontendEvent::WorkItemUpdated { item } => {
            let boss_protocol::WorkItem::Chore(task) = item else {
                panic!("expected chore");
            };
            assert_eq!(task.status, boss_protocol::TaskStatus::InReview);
            assert!(task.dispatch_failed_reason.is_none());
        }
        other => panic!("expected WorkItemUpdated, got {other:?}"),
    }

    let executions = state.work_db.list_executions(Some(&chore.id)).unwrap();
    assert!(
        executions
            .iter()
            .any(|e| e.kind == boss_protocol::ExecutionKind::PrReview && !e.status.is_terminal()),
        "expected a non-terminal PrReview execution, got {executions:#?}"
    );
}

/// A bounced review card with a churn-guard stop on it and a review pool
/// with every slot it can ever have in use. `reuse` leaves a reviewer
/// execution already queued for the card.
async fn bounced_review_with_a_full_review_pool(
    reuse: bool,
) -> (Arc<ServerState>, tempfile::TempDir, boss_protocol::Task) {
    let (state, dir) = state_with_pr_state(boss_work_db::PrOpenState::Open);
    let product = create_test_product_with_repo(&state.work_db, "ReviewFull", Some("git@example.com:board/review.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id, "interrupted review");
    bind_pr(&state, &chore.id, Some("todo"));
    if reuse {
        state
            .work_db
            .request_pr_review(
                &chore.id,
                &boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open),
            )
            .unwrap();
    }

    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET autostart = 0, dispatch_failed_reason = 'no_eligible_host',
     dispatch_failed_error = 'unavailable', dispatch_failed_at = '1000' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    state.work_db.file_churn_guard_parked_attention(
        &chore.id,
        "review_recovery",
        1,
        &[],
        "terminal reviewer executions",
    );
    let pool = state.execution_coordinator.review_worker_pool();
    let mut count = 0;
    while pool
        .claim_worker_force(&format!("occupied-review-{count}"), None)
        .await
        .is_some()
    {
        count += 1;
    }
    assert_eq!(pool.capacity().await, pool.hard_cap());
    (state, dir, chore)
}

/// The owner restarts a review card the churn guard stopped while every
/// review slot is busy. The start is not dropped: the card leaves Backlog,
/// the guard's stop is lifted, and one reviewer execution waits for a slot.
/// Nothing is created only to be cancelled.
#[tokio::test]
async fn bounced_review_at_a_full_pool_queues_and_lifts_the_churn_guard_stop() {
    for reuse in [false, true] {
        let (state, _dir, chore) = bounced_review_with_a_full_review_pool(reuse).await;
        let sink = make_session_sink();
        handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;
        let FrontendEvent::WorkItemUpdated {
            item: WorkItem::Chore(after),
        } = sole_response(&sink).await
        else {
            panic!("expected the start to be accepted and queued")
        };
        assert_eq!(after.status, TaskStatus::InReview);
        assert!(after.dispatch_failed_reason.is_none(), "the stop must be lifted");
        assert!(after.dispatch_failed_error.is_none());

        // The kicked queue pass may hold the row briefly before it finds the
        // pool full and puts it back.
        let mut executions = state.work_db.list_executions(Some(&chore.id)).unwrap();
        for _ in 0..200 {
            if executions
                .iter()
                .all(|e| e.status == boss_protocol::ExecutionStatus::Ready)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            executions = state.work_db.list_executions(Some(&chore.id)).unwrap();
        }
        assert_eq!(executions.len(), 1, "no throwaway execution: {executions:#?}");
        assert_eq!(executions[0].status, boss_protocol::ExecutionStatus::Ready);
        assert_eq!(
            executions[0].dispatch_wait_reason.as_deref(),
            Some(DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED)
        );

        // A review slot frees and the queued reviewer takes it.
        let pool = state.execution_coordinator.review_worker_pool();
        let claim = pool
            .claims()
            .await
            .into_iter()
            .find(|claim| claim.execution_id == "occupied-review-0")
            .expect("the occupant holds a slot");
        assert!(
            pool.release_worker_if_execution(&claim.worker_id, "occupied-review-0", None)
                .await
        );
        let _ = state.execution_coordinator.drain_ready_queue_for_test().await;
        let mut status = state.work_db.get_execution(&executions[0].id).unwrap().status;
        for _ in 0..200 {
            if status != boss_protocol::ExecutionStatus::Ready {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            status = state.work_db.get_execution(&executions[0].id).unwrap().status;
        }
        assert_ne!(
            status,
            boss_protocol::ExecutionStatus::Ready,
            "the queued reviewer must leave the queue once a slot frees"
        );
    }
}

/// When the pool is full and the start cannot be queued either, the move is
/// refused and everything the card carried is preserved.
#[tokio::test]
async fn bounced_review_full_pool_refusal_preserves_status_and_failure_fields() {
    for reuse in [false, true] {
        let (state, _dir, chore) = bounced_review_with_a_full_review_pool(reuse).await;
        state
            .work_db
            .connect()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_queue BEFORE UPDATE OF explicit_start_queued ON work_executions
             BEGIN SELECT RAISE(ABORT, 'queue unavailable'); END;",
            )
            .unwrap();
        let sink = make_session_sink();
        handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;
        assert!(matches!(
            sole_response(&sink).await,
            FrontendEvent::WorkItemRefused { .. }
        ));
        let WorkItem::Chore(after) = state.work_db.get_work_item(&chore.id).unwrap() else {
            panic!("expected chore")
        };
        assert_eq!(after.status, TaskStatus::Todo);
        assert!(!after.autostart);
        assert_eq!(after.dispatch_failed_reason.as_deref(), Some("no_eligible_host"));
        assert_eq!(after.dispatch_failed_error.as_deref(), Some("unavailable"));
        assert_eq!(after.dispatch_failed_at.as_deref(), Some("1000"));
        let open_attention: i64 = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_attention_items
             WHERE work_item_id = ?1 AND kind = ?2 AND status = 'open'",
                rusqlite::params![chore.id, boss_work_db::CHURN_GUARD_PARKED_ATTENTION_KIND],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(open_attention, 1, "refused admission must preserve churn attention");
        let executions = state.work_db.list_executions(Some(&chore.id)).unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(
            executions[0].status,
            if reuse {
                boss_protocol::ExecutionStatus::Ready
            } else {
                boss_protocol::ExecutionStatus::Cancelled
            },
            "refusal must restore a reused row and cancel a newly minted row"
        );
    }
}

#[tokio::test]
async fn moving_review_card_with_queued_reviewer_to_doing_retains_board_move_behavior() {
    let (state, _dir) = state_with_pr_state(boss_work_db::PrOpenState::Open);
    let product =
        create_test_product_with_repo(&state.work_db, "QueuedReview", Some("git@example.com:board/review.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id, "queued reviewer");
    bind_pr(&state, &chore.id, Some("in_review"));
    state
        .work_db
        .request_pr_review(
            &chore.id,
            &boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open),
        )
        .unwrap();
    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Doing)).await;
    let FrontendEvent::WorkItemUpdated {
        item: WorkItem::Chore(task),
    } = sole_response(&sink).await
    else {
        panic!("expected accepted board move")
    };
    assert_eq!(task.status, TaskStatus::Active);
}

/// A card held in Merging only by a standing request can be dragged back to
/// Review: the request is withdrawn and the card's status does not change.
#[tokio::test]
async fn drag_of_held_merge_request_to_review_withdraws_it() {
    let (state, _temp) = state_with_pr_state(boss_work_db::PrOpenState::Open);
    let product = create_test_product_with_repo(&state.work_db, "Held", Some("git@github.com:example/repo.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Held merge request");
    bind_pr(&state, &chore.id, Some("in_review"));
    state
        .work_db
        .record_merge_intent(&chore.id, "https://github.com/example/repo/pull/3170", Some("head"))
        .expect("record the request");
    assert!(state.work_db.merge_request_withdrawable(&chore.id).unwrap());

    let sink = make_session_sink();
    handle_move_work_item_on_board(dispatch(&state, &sink), drop_on(&chore.id, BoardColumn::Review)).await;

    let FrontendEvent::WorkItemUpdated {
        item: WorkItem::Chore(item),
    } = sole_response(&sink).await
    else {
        panic!("expected the updated chore");
    };
    assert_eq!(item.status, TaskStatus::InReview);
    assert_eq!(item.merge_queue_state, None);
    assert!(!state.work_db.merge_request_withdrawable(&chore.id).unwrap());
}
