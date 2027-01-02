//! Ticking a checklist item in a task description, through the real request
//! handler: saved, refused when it cannot be placed, and quiet towards a
//! running worker.

use super::super::*;
use boss_engine_runtime::test_support::*;
use boss_protocol::{WorkItemBinding, WorkItemPatch, WorkerEvent};
use boss_work_db::WorkDb;

const SEEN: &str = "Set it up.\n\n- [ ] Create the account\n- [ ] Paste the key\n";
const SECOND_ITEM_LINE: u32 = 4;

fn task(state: &TestServer) -> String {
    let product = create_test_product_with_repo(&state.work_db, "Checklist", Some("git@example.com:checklist.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id, "Set up the account");
    describe(state, &chore.id, SEEN);
    chore.id
}

fn describe(state: &TestServer, id: &str, description: &str) {
    state
        .work_db
        .update_work_item(
            id,
            WorkItemPatch {
                description: Some(description.into()),
                ..Default::default()
            },
        )
        .unwrap();
}

fn stored(db: &WorkDb, id: &str) -> String {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task.description,
        other => panic!("expected a task, got {other:?}"),
    }
}

async fn send(state: &TestServer, request_id: &str, request: FrontendRequest) -> FrontendEvent {
    let sink = make_session_sink();
    dispatch_request(
        state.dispatch_ctx(&sink, "session-checklist", request_id),
        request,
        false,
    )
    .await;
    let envelope = sink.next().await.expect("the request is answered");
    assert_eq!(envelope.request_id.as_deref(), Some(request_id));
    envelope.payload
}

async fn tick(state: &TestServer, id: &str) -> FrontendEvent {
    let request = FrontendRequest::SetDescriptionChecklistItem {
        id: id.to_owned(),
        line: SECOND_ITEM_LINE,
        checked: true,
        seen_description: SEEN.to_owned(),
    };
    send(state, "tick", request).await
}

fn refusal(reply: FrontendEvent) -> String {
    match reply {
        FrontendEvent::WorkError { message } => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_tick_is_written_into_the_description_and_survives_a_restart() {
    let (state, _dir) = test_server_state();
    let id = task(&state);
    let ticked = SEEN.replace("- [ ] Paste", "- [x] Paste");

    match tick(&state, &id).await {
        FrontendEvent::WorkItemUpdated {
            item: WorkItem::Task(task) | WorkItem::Chore(task),
        } => assert_eq!(task.description, ticked),
        other => panic!("expected the updated task, got {other:?}"),
    }

    let reopened = WorkDb::open(state.work_db.path().to_path_buf()).unwrap();
    assert_eq!(stored(&reopened, &id), ticked);
}

#[tokio::test]
async fn a_tick_follows_its_item_through_an_edit_made_elsewhere() {
    let (state, _dir) = test_server_state();
    let id = task(&state);
    describe(&state, &id, &format!("Read this first.\n\n{SEEN}"));

    assert!(matches!(tick(&state, &id).await, FrontendEvent::WorkItemUpdated { .. }));

    assert_eq!(
        stored(&state.work_db, &id),
        format!("Read this first.\n\n{}", SEEN.replace("- [ ] Paste", "- [x] Paste"))
    );
}

#[tokio::test]
async fn a_tick_on_an_item_reworded_since_it_was_shown_is_refused() {
    let (state, _dir) = test_server_state();
    let id = task(&state);
    let edited = SEEN.replace("Paste the key", "Paste the key into the vault");
    describe(&state, &id, &edited);

    let message = refusal(tick(&state, &id).await);

    assert!(message.starts_with("The description changed"), "{message}");
    assert_eq!(stored(&state.work_db, &id), edited);
}

#[tokio::test]
async fn turning_the_switch_off_refuses_the_tick() {
    let (state, _dir) = test_server_state();
    let id = task(&state);
    state.feature_flags.set("description_checklist_ticking", false).unwrap();

    let message = refusal(tick(&state, &id).await);

    assert_eq!(message, "Ticking checklist items is turned off.");
    assert_eq!(stored(&state.work_db, &id), SEEN);
}

#[tokio::test(start_paused = true)]
async fn a_tick_sends_nothing_to_the_worker_running_the_task() {
    const SLOT: u8 = 4;
    let (state, _dir) = test_server_state();
    let id = task(&state);
    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                status: Some("active".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let run_id = request_manual_execution(&state.work_db, id.clone()).id;
    let runner = install_live_tmux_delivery(&state, &run_id, SLOT, "boss-4");
    state.live_worker_states.register_spawn(
        SLOT,
        &run_id,
        "claude-opus-4-7",
        9999,
        Some(WorkItemBinding {
            work_item_id: id.clone(),
            work_item_name: "Set up the account".into(),
            execution_id: run_id.clone(),
        }),
    );
    // Parked, so anything queued for it would be written straight away.
    state.live_worker_states.apply_event(
        SLOT,
        &WorkerEvent::Stop {
            session_id: "test-sess".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
    );

    assert!(matches!(tick(&state, &id).await, FrontendEvent::WorkItemUpdated { .. }));
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;

    assert_eq!(state.pending_probe_count(&run_id), 0);
    assert!(runner.stdin().is_empty(), "nothing is pasted: {:?}", runner.calls());

    // Control: an ordinary edit of the same task does reach this worker.
    let edit = FrontendRequest::UpdateWorkItem {
        id: id.clone(),
        patch: Box::new(WorkItemPatch {
            description: Some("Do something else instead.".into()),
            ..Default::default()
        }),
    };
    send(&state, "edit", edit).await;
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    let pasted = String::from_utf8(runner.stdin().concat()).unwrap();
    assert!(
        pasted.contains("[task-update]"),
        "{pasted:?} calls={:?}",
        runner.calls()
    );
}
