//! Session sinks and wire envelopes for isolated app tests.
use crate::prelude::*;
use boss_rpc_session_queue::frontend_metrics;
pub fn make_session_sink() -> Arc<SessionSink> {
    let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
    Arc::new(SessionSink::new(shutdown_tx, frontend_metrics::test_registry()))
}

pub fn topic_envelope(topic: &str, revision: u64) -> FrontendEventEnvelope {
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

pub fn response_envelope(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::response(request_id.to_owned(), FrontendEvent::ProductsList { products: vec![] })
}

pub fn engine_request_envelope(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push(FrontendEvent::EngineRequest {
        request_id: request_id.to_owned(),
        request: EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
            run_id: "run-test".into(),
            slot_id: 1,
        }),
    })
}
