//! External fixtures share the production app, runtime and service identities.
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

#[tokio::test]
async fn hook_event_carries_its_inputs_into_the_runtime() {
    let event = boss_protocol::WorkerEvent::PostToolUse {
        session_id: "session-1".into(),
        tool_name: "Bash".into(),
        tool_input: Default::default(),
        tool_response: Default::default(),
    };
    let hook = boss_engine_app_fixtures::hook_event(event, Some("run-1".into()), Some("/tmp/transcript".into()));
    let hook: boss_engine_runtime::events_socket::IncomingHookEvent = hook;
    assert_eq!(hook.run_id.as_deref(), Some("run-1"));
    assert_eq!(hook.transcript_path.as_deref(), Some("/tmp/transcript"));
    assert_eq!(hook.connection.peer_pid, None);
    assert!(matches!(hook.event, boss_protocol::WorkerEvent::PostToolUse { .. }));
}

#[tokio::test]
async fn worker_controls_change_the_server_under_test() {
    let (server, _dir) = boss_engine_app_fixtures::test_server_state_with_fakes();
    let inner: &boss_engine_app::app::test_api::TestServer = server.as_inner();
    let capture: &boss_engine_runtime::run_cost::RunCostCapture = &inner.run_cost_capture;
    assert!(!capture.has_tail("run-1"));
    server
        .live_worker_states
        .register_spawn(1, "run-1".to_owned(), "model", 42, None);

    // Only the backdated spawn time puts the slot past this threshold.
    assert!(server.live_worker_states.unverified_driver_starts(100, 10).is_empty());
    boss_engine_app_fixtures::set_worker_spawn_time(&server.live_worker_states, 1, 0);
    let unverified = server.live_worker_states.unverified_driver_starts(100, 10);
    assert_eq!(unverified.len(), 1);
    assert_eq!(unverified[0].slot_id, 1);
    assert_eq!(unverified[0].silent_secs, 100);

    server.set_worker_activity(1, boss_protocol::WorkerActivity::Errored);
    let state = server.live_worker_states.get(1).expect("registered slot");
    assert_eq!(state.activity, boss_protocol::WorkerActivity::Errored);
}
