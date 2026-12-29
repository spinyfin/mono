//! Queue adapter for shared response recipes.
use boss_engine_app_test_support::session_fixtures::FixtureSession;
use boss_rpc_session_queue::{frontend_metrics, session_queue::SessionSink};
use std::sync::Arc;

pub fn make_session_sink() -> Arc<SessionSink> {
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let metrics = Arc::new(boss_metrics::Registry::new());
    frontend_metrics::register_metrics(&metrics);
    Arc::new(SessionSink::new(shutdown_tx, metrics))
}

pub struct Session<S = Arc<SessionSink>>(pub S);
#[async_trait::async_trait]
impl<S: std::ops::Deref<Target = SessionSink> + Send + Sync> FixtureSession for Session<S> {
    async fn next(&self) -> Option<boss_protocol::FrontendEventEnvelope> {
        self.0.next_laned().await.map(|(_, envelope)| envelope)
    }
    fn close(&self) {
        self.0.close();
    }
    fn complete_response_delivery(&self, request: Option<&str>, delivered: bool) {
        self.0.complete_response_delivery(request, delivered);
    }
}
