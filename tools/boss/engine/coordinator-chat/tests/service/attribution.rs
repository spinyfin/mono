//! Thread filters end to end: durable before any archive write, on the wire
//! once, and absent from everything the app reads back.

use super::*;
use boss_engine_coordinator_chat::{ActiveThreadFilter, ThreadFilterGate};

fn filter(thread_id: &str) -> ActiveThreadFilter {
    ActiveThreadFilter {
        thread_id: thread_id.to_owned(),
        title: "Cache".to_owned(),
        linked: Vec::new(),
    }
}

async fn send(service: &ChatService, thread_id: &str) {
    service
        .handle_with_acceptance(
            CoordinatorChatOperation::Send {
                text: "hello".into(),
                client_message_id: "cm-1".into(),
                attachments: Vec::new(),
                active_thread_id: Some(thread_id.to_owned()),
            },
            Some(filter(thread_id)),
            Box::new(|| {}),
        )
        .await
        .unwrap();
}

async fn queued_send_survives_restart(headers_enabled: bool) {
    let wire_text = if headers_enabled {
        format!("{}\nhello", filter("thread-a").wire_header())
    } else {
        "hello".to_owned()
    };
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, &wire_text)),
        says(prompt_response(3, "end_turn")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    let config = || {
        harness.config_with(
            harness.host_pid(),
            ServiceTuning {
                thread_filter_gate: ThreadFilterGate::new(move || headers_enabled),
                ..tuning()
            },
        )
    };

    // No session yet, so the send stays queued.
    let first = ChatService::start(config()).await.unwrap();
    wait_live(&first).await;
    send(&first, "thread-a").await;
    assert_eq!(
        first.thread_bindings().await.unwrap().by_pending_message["cm-1"],
        "thread-a"
    );
    first.shutdown().await;

    let second = ChatService::start(config()).await.unwrap();
    send(&second, "thread-b").await;
    assert_eq!(
        second.thread_bindings().await.unwrap().by_pending_message["cm-1"],
        "thread-a"
    );
    second.shutdown().await;

    harness.establish_session().await;
    let third = ChatService::start(config()).await.unwrap();
    let done = wait_fetch(&third, "the turn to end", |fetched| turns_ended(fetched) == 1).await;
    assert_eq!(texts(&done, CoordinatorChatMessageRole::Operator), ["hello"]);
    send(&third, "thread-b").await;
    let snapshot = third.attribution_snapshot().await.unwrap();
    let bound: Vec<_> = snapshot
        .turns
        .iter()
        .filter_map(|turn| turn.active_thread_id.as_deref())
        .collect();
    assert_eq!(bound, ["thread-a"]);
    let queued = harness
        .intent_log()
        .into_iter()
        .filter(|kind| matches!(kind, IntentRecordKind::Queued { .. }))
        .count();
    assert_eq!(queued, 1);
    third.shutdown().await;
}

#[tokio::test]
async fn a_queued_filtered_send_recovers_and_dispatches_with_one_header() {
    queued_send_survives_restart(true).await;
}

#[tokio::test]
async fn disabling_threads_drops_the_header_from_an_already_queued_send() {
    queued_send_survives_restart(false).await;
}
