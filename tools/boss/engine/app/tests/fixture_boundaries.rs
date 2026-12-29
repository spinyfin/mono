//! Shared recipes must accept production and fixture service identities in one binary.
use boss_engine_app_test_support::{probe_helpers, session_fixtures};
use boss_protocol::{FrontendEvent, FrontendEventEnvelope};
use session_fixtures::FixtureSession;
use std::sync::Arc;

struct ProductionSession(boss_rpc_session_queue::session_queue::SessionSink);

#[async_trait::async_trait]
impl FixtureSession for ProductionSession {
    async fn next(&self) -> Option<FrontendEventEnvelope> {
        self.0.next_laned().await.map(|(_, envelope)| envelope)
    }
    fn close(&self) {
        self.0.close();
    }
    fn complete_response_delivery(&self, request: Option<&str>, delivered: bool) {
        self.0.complete_response_delivery(request, delivered);
    }
}

#[tokio::test]
async fn response_recipe_accepts_production_and_fixture_sessions() {
    let (shutdown, _receiver) = tokio::sync::oneshot::channel();
    let metrics = Arc::new(boss_metrics::Registry::new());
    boss_rpc_session_queue::frontend_metrics::register_metrics(&metrics);
    let production = ProductionSession(boss_rpc_session_queue::session_queue::SessionSink::new(
        shutdown, metrics,
    ));
    let fixture = boss_engine_app_fixtures::session_adapter::Session(boss_engine_app_fixtures::make_session_sink());
    production.0.enqueue(session_fixtures::response_envelope("production"));
    fixture.0.enqueue(session_fixtures::response_envelope("fixture"));
    for session in [&production as &dyn FixtureSession, &fixture] {
        assert!(matches!(probe_helpers::sole_response(session).await,
            FrontendEvent::ProductsList { products } if products.is_empty()));
    }
}

#[tokio::test]
async fn fixture_response_acknowledgement_reaches_the_original_queue() {
    let sink = boss_engine_app_fixtures::make_session_sink();
    let delivered = sink.enqueue_response_awaiting_delivery(session_fixtures::response_envelope("ack"));
    let session = boss_engine_app_fixtures::session_adapter::Session(sink);
    let response = session.next().await.unwrap();
    assert_eq!(response.request_id.as_deref(), Some("ack"));
    session.complete_response_delivery(response.request_id.as_deref(), true);
    assert!(delivered.await.unwrap());
    session.close();
    assert!(session.next().await.is_none());
}
