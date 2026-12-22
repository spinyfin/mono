use super::*;
pub(super) use boss_engine_test_support::frontend::forbidden;
use serde_json::Value;

pub(super) fn snapshot(state: &ServerState) -> Vec<String> {
    boss_engine_test_support::frontend::snapshot(&state.work_db)
}

pub(super) async fn child_requests(state: Arc<ServerState>, requests: &[Value]) -> Vec<Value> {
    child_requests_with_identity(state, requests, true).await
}

async fn child_requests_with_identity(state: Arc<ServerState>, requests: &[Value], identity: bool) -> Vec<Value> {
    boss_engine_test_support::frontend::child_requests(requests, identity, move |stream, pid| async move {
        handle_frontend_connection(stream, state, pid).await.unwrap();
    })
    .await
}
