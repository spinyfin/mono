//! `FrontendRequest` handlers — topic subscribe/unsubscribe.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. Pure structural move — no
//! behavioural change. See [`super::Dispatch`] for the per-request
//! context every handler receives.

use super::*;

pub(super) async fn handle_subscribe(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::Subscribe { topics } = req else {
        unreachable!()
    };
    // Conversation topics are app-only, independent of worker RPC tiering.
    // The broker trims topic names, so compare the trimmed name.
    let conversation = topics.iter().map(|topic| topic.trim()).find(|topic| {
        *topic == boss_protocol::TOPIC_COORDINATOR_CHAT || boss_protocol::worker_conversation_topic_run(topic).is_some()
    });
    if let Some(topic) = conversation
        && !coordinator_chat::is_app_session(&server_state, &session_id).await
    {
        let message = format!("subscribe: only the app session may subscribe to {topic}");
        send_response(&sink, &request_id, FrontendEvent::Error { message });
        return;
    }
    {
        let wants_decisions = topics.iter().any(|topic| topic.trim() == decision_notifications::TOPIC);
        let topics = server_state.topic_broker.subscribe(&session_id, &topics).await;
        if wants_decisions {
            server_state
                .topic_broker
                .refresh_decisions(&server_state.work_db, true)
                .await;
        }
        // A pane-capture topic is a request to watch: start (or join) the
        // run's capture. Only newly added topics count, so a repeat
        // subscribe does not start a second one.
        for run_id in topics
            .iter()
            .filter_map(|topic| boss_protocol::pane_capture_topic_run(topic))
        {
            server_state.pane.viewers.viewer_joined(&server_state, run_id).await;
        }
        for run_id in topics
            .iter()
            .filter_map(|topic| boss_protocol::worker_conversation_topic_run(topic))
        {
            worker_conversation::follow(&server_state, run_id);
        }
        send_response(
            &sink,
            &request_id,
            FrontendEvent::Subscribed {
                topics,
                current_revision: server_state.current_work_revision(),
            },
        );
    }
}

pub(super) async fn handle_unsubscribe(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::Unsubscribe { topics } = req else {
        unreachable!()
    };
    {
        let topics = server_state.topic_broker.unsubscribe(&session_id, &topics).await;
        if topics
            .iter()
            .any(|topic| boss_protocol::pane_capture_topic_run(topic).is_some())
        {
            server_state.pane.viewers.viewers_may_have_left().await;
        }
        send_response(&sink, &request_id, FrontendEvent::Unsubscribed { topics });
    }
}
