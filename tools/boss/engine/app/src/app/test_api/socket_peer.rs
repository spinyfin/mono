//! Socket peer adapters over the shared confinement fixtures.
use super::super::ServerState;
use serde_json::Value;
use std::sync::Arc;

pub use boss_engine_test_support::frontend::forbidden;

/// Send from a real child through the production frontend connection handler.
pub(in crate::app) async fn child_requests(state: Arc<ServerState>, requests: &[Value]) -> Vec<Value> {
    boss_engine_test_support::frontend::child_requests(requests, true, move |stream, pid| async move {
        super::super::frontend_connection::handle_frontend_connection(stream, state, pid)
            .await
            .unwrap();
    })
    .await
}

pub(in crate::app) fn snapshot(state: &ServerState) -> Vec<String> {
    boss_engine_test_support::frontend::snapshot(&state.work_db)
}
