//! Thread filters end to end: durable before any archive write, on the wire
//! once, and absent from everything the app reads back.

use super::*;
use boss_engine_coordinator_chat::{ActiveThreadFilter, ThreadFilterGate};

#[tokio::test]
async fn keyed_notice_is_zero_token_and_idempotent_after_replay() {
    let harness = Harness::start(&session_setup(), &[]).await;
    let first = harness.start_service().await;
    wait_live(&first).await;
    let item = first
        .append_notice_once(
            "completion".into(),
            boss_protocol::CoordinatorChatNoticeKind::Info,
            "Work finished.".into(),
        )
        .await
        .unwrap();
    assert_eq!(
        first
            .append_notice_once(
                "completion".into(),
                boss_protocol::CoordinatorChatNoticeKind::Info,
                "Duplicate delivery".into()
            )
            .await
            .unwrap(),
        item
    );
    first.shutdown().await;
    let recovered = harness.start_service().await;
    wait_live(&recovered).await;
    assert_eq!(
        recovered
            .append_notice_once(
                "completion".into(),
                boss_protocol::CoordinatorChatNoticeKind::Info,
                "Duplicate after restart".into()
            )
            .await
            .unwrap(),
        item
    );
    let intents = harness.intent_log();
    assert_eq!(
        intents
            .iter()
            .filter(|kind| matches!(kind, IntentRecordKind::Notice { .. }))
            .count(),
        1
    );
    assert!(
        !intents
            .iter()
            .any(|kind| matches!(kind, IntentRecordKind::Queued { .. }))
    );
    recovered.shutdown().await;
}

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
                queue_only: false,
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
    let first_diag = harness.conn_diag.track_service("first", &first);
    wait_live(&first).await;
    send(&first, "thread-a").await;
    assert_eq!(
        first.thread_bindings().await.unwrap().by_pending_message["cm-1"],
        "thread-a"
    );
    first_diag.shutdown(&first).await;

    let second = ChatService::start(config()).await.unwrap();
    let second_diag = harness.conn_diag.track_service("second", &second);
    send(&second, "thread-b").await;
    assert_eq!(
        second.thread_bindings().await.unwrap().by_pending_message["cm-1"],
        "thread-a"
    );
    second_diag.shutdown(&second).await;

    harness.establish_session().await;
    let third = ChatService::start(config()).await.unwrap();
    let third_diag = harness.conn_diag.track_service("third", &third);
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
    third_diag.shutdown(&third).await;
}

#[tokio::test]
async fn a_queued_filtered_send_recovers_and_dispatches_with_one_header() {
    queued_send_survives_restart(true).await;
}

#[tokio::test]
async fn disabling_threads_drops_the_header_from_an_already_queued_send() {
    queued_send_survives_restart(false).await;
}

#[tokio::test]
async fn cancelling_a_filtered_draft_clears_its_binding_and_resend_uses_the_new_filter() {
    let rebind_wire = format!("{}\nrebind draft", filter("thread-b").wire_header());
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "long turn")),
        says(tool_call("toolu_1", "touch x")),
        says(permission_request(0, "toolu_1", "touch x")),
        expects(permission_cancelled(0)),
        expects(cancel_notification()),
        says(prompt_response(3, "cancelled")),
        expects(prompt_request(4, &rebind_wire)),
        says(prompt_response(4, "end_turn")),
        expects(prompt_request(5, "unfiltered draft")),
        says(prompt_response(5, "end_turn")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;

    service
        .send_operator_message("long turn".to_owned(), "cm-a".to_owned())
        .await
        .unwrap();
    wait_fetch(&service, "the permission request", |fetched| {
        pending_permission(fetched).is_some()
    })
    .await;

    for (cm_id, text) in [("cm-b", "rebind draft"), ("cm-c", "unfiltered draft")] {
        service
            .handle_with_acceptance(
                CoordinatorChatOperation::Send {
                    text: text.into(),
                    client_message_id: cm_id.into(),
                    attachments: Vec::new(),
                    active_thread_id: Some("thread-a".into()),
                    queue_only: false,
                },
                Some(filter("thread-a")),
                Box::new(|| {}),
            )
            .await
            .unwrap();
    }
    let pending = service.thread_bindings().await.unwrap().by_pending_message;
    assert_eq!(pending.get("cm-b").map(String::as_str), Some("thread-a"));
    assert_eq!(pending.get("cm-c").map(String::as_str), Some("thread-a"));

    let stopped = service.cancel().await.unwrap();
    assert!(stopped.cancelled_turn);
    assert_eq!(stopped.returned_to_composer.len(), 2);
    assert!(service.thread_bindings().await.unwrap().by_pending_message.is_empty());

    // Resend cm-b under a different filter, and cm-c under no filter.
    service
        .handle_with_acceptance(
            CoordinatorChatOperation::Send {
                text: "rebind draft".into(),
                client_message_id: "cm-b".into(),
                attachments: Vec::new(),
                active_thread_id: Some("thread-b".into()),
                queue_only: false,
            },
            Some(filter("thread-b")),
            Box::new(|| {}),
        )
        .await
        .unwrap();
    service
        .handle_with_acceptance(
            CoordinatorChatOperation::Send {
                text: "unfiltered draft".into(),
                client_message_id: "cm-c".into(),
                attachments: Vec::new(),
                active_thread_id: None,
                queue_only: false,
            },
            None,
            Box::new(|| {}),
        )
        .await
        .unwrap();

    wait_fetch(&service, "both resent drafts to finish", |fetched| {
        turns_ended(fetched) == 3
    })
    .await;
    let snapshot = service.attribution_snapshot().await.unwrap();
    let cm_b = snapshot
        .turns
        .iter()
        .find(|turn| turn.client_message_id.as_deref() == Some("cm-b"))
        .expect("cm-b turn");
    assert_eq!(cm_b.active_thread_id.as_deref(), Some("thread-b"));
    let cm_c = snapshot
        .turns
        .iter()
        .find(|turn| turn.client_message_id.as_deref() == Some("cm-c"))
        .expect("cm-c turn");
    assert_eq!(cm_c.active_thread_id, None);
    service.shutdown().await;
}
