use super::*;
use boss_protocol::{EngineToAppRequest, GitHubAuthStateDto};
use std::time::Duration;

fn topic_envelope(topic: &str, revision: u64) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push_with_revision(
        revision,
        FrontendEvent::TopicEvent {
            topic: topic.to_owned(),
            revision,
            origin_session_id: "test".to_owned(),
            origin_request_id: None,
            event: TopicEventPayload::WorkInvalidated {
                reason: "test".to_owned(),
                product_id: None,
                item_ids: vec![],
                class: boss_protocol::InvalidationClass::Structural,
            },
        },
    )
}

fn response_envelope(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::response(request_id.to_owned(), FrontendEvent::ProductsList { products: vec![] })
}

/// A priority-lane envelope: the small engine→app control push
/// (`EngineRequest`) that `send_to_app` issues and blocks on. Used to
/// exercise the priority lane independently of the bulk lane.
fn engine_request_envelope(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push(FrontendEvent::EngineRequest {
        request_id: request_id.to_owned(),
        request: EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
            run_id: "run-test".into(),
            slot_id: 1,
        }),
    })
}

fn topic_of(env: &FrontendEventEnvelope) -> Option<String> {
    topic_event_topic(&env.payload)
}

pub(super) fn make_session_sink() -> Arc<SessionSink> {
    let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
    Arc::new(SessionSink::new(shutdown_tx, crate::frontend_metrics::test_registry()))
}

mod session_sink_queue;

mod session_snapshot_queue;

#[test]
fn negotiated_interleaving_is_active_after_connection() {
    let interleave = session_flow::Interleave::default();
    assert!(!interleave.active());
    interleave.negotiate();
    assert!(interleave.active());
}
