//! Unit tests for the pause-bypass authoritative re-check refusal in
//! `apply_work_item_patch_from`: when `launch_from_board_move` refuses a stale
//! pause generation before any status write (covering the TOCTOU window after
//! `handle_move_work_item_on_board`'s pre-check), the card's status and
//! `last_status_actor` remain untouched, no execution is left behind, and the
//! client receives `WorkItemRefused` rather than `WorkItemUpdated`.

use super::*;
use crate::app::work_items::{BoardDragPauseBypass, apply_work_item_patch_from};
use boss_engine_dispatch::coordinator::DispatchPauseOrigin;
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_protocol::{PauseReason, TaskStatus, WorkItem, WorkItemPatch};

fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-pause-bypass-recheck")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must send a response").payload;
    assert!(
        sink.next().await.is_none(),
        "handler must send exactly one response, got a second",
    );
    response
}

/// Drive the authoritative pause-bypass re-check refusal path directly:
/// `apply_work_item_patch_from` runs `launch_from_board_move` before any
/// status write and refuses because the observed pause generation is stale.
/// Asserts that status and `last_status_actor` are untouched, no execution
/// row is created, and the client receives `WorkItemRefused`.
#[tokio::test]
async fn pause_bypass_recheck_refuses_before_status_write_and_answers_work_item_refused() {
    let (server_state, _dir) = test_server_state();
    let product = create_test_product_with_repo(
        &server_state.work_db,
        "PauseBypassRecheck",
        Some("git@example.com:pause/recheck.git"),
    );
    let chore = create_test_chore_manual(&server_state.work_db, product.id.clone(), "Held chore");
    assert_eq!(chore.status, TaskStatus::Todo);

    // Active operator pause with a known generation.
    let live_gen = 1_700_000_000_u64;
    server_state.execution_coordinator.pause_dispatch(
        live_gen,
        DispatchPauseOrigin::Operator,
        PauseReason::new("test: operator pause for recheck").unwrap(),
    );

    // Observed generation is older than the live one — the re-check inside
    // `launch_from_board_move` must refuse before any status write. Calling
    // `apply_work_item_patch_from` directly (rather than
    // `handle_move_work_item_on_board`) skips the board-handler pre-check so
    // this exercises the authoritative pre-mutation refusal itself.
    let sink = make_session_sink();
    let ctx = dispatch(&server_state, &sink);
    let patch = WorkItemPatch::builder().status("active").build();
    apply_work_item_patch_from(
        ctx,
        chore.id.clone(),
        patch,
        Some(BoardDragPauseBypass {
            observed_pause_since_epoch_s: Some(1_600_000_000),
        }),
        true,
        "board_drop:set_status",
    )
    .await;

    let response = sole_response(&sink).await;
    match response {
        FrontendEvent::WorkItemRefused { id, code, message, .. } => {
            assert_eq!(id, chore.id);
            assert_eq!(code, boss_protocol::BoardRefusalCode::PauseOverrideRefused);
            assert!(
                message.to_lowercase().contains("changed")
                    || message.to_lowercase().contains("pause")
                    || message.to_lowercase().contains("force"),
                "refusal must name the pause/generation problem, got: {message}"
            );
        }
        other => panic!("expected WorkItemRefused after re-check refusal, got: {other:?}"),
    }

    let item = server_state
        .work_db
        .get_work_item(&chore.id)
        .expect("chore still exists");
    let (status, last_status_actor) = match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => (t.status, t.last_status_actor),
        other => panic!("expected task/chore, got {other:?}"),
    };
    assert_eq!(
        status,
        TaskStatus::Todo,
        "re-check refusal must leave the card at its previous status, not stranded in active"
    );
    assert_eq!(
        last_status_actor, chore.last_status_actor,
        "refusal before admission must preserve the original status author"
    );

    let executions = server_state
        .work_db
        .list_executions(Some(&chore.id))
        .expect("list executions");
    assert!(
        executions.is_empty(),
        "a re-check-refused force drag must create no execution row; got {executions:?}"
    );

    let events = boss_dispatch_reader::read_current(&server_state.dispatch_event_root)
        .expect("read dispatch events")
        .events;
    let transition = events
        .iter()
        .find(|e| e.stage == "status_transition")
        .unwrap_or_else(|| panic!("expected a status_transition event, got: {events:?}"));
    assert_eq!(
        transition.details.get("status_reverted"),
        Some(&serde_json::Value::Bool(false)),
        "pre-mutation refusal never writes status, so status_reverted is false; got {:?}",
        transition.details
    );
}
