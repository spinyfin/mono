//! Test-only fixture facade above `boss_engine_app::app::test_api` and
//! `boss_engine_app_test_support`.
//!
//! Owns fake credentials, `TestServer` fixture constructors, recipe
//! forwarding, worker/proposal helper-trait adapters, socket-peer confinement
//! helpers, and suite preludes so `boss_engine_app`'s `app_test_support`
//! library carries no fixture-recipe, `engine-test-support`, or `tempfile`
//! normal dependencies.

mod fixtures;
mod proposal_support;
mod runtime_inputs;
mod service_adapters;
mod test_server;
pub mod worker_prelude;

pub use boss_engine_app::app::test_api::*;
pub use boss_engine_app_test_fakes::{proposal_fakes, session_adapter};
pub use boss_engine_app_test_support::credentials::MemoryCredentialStore;
pub use boss_engine_app_test_support::session_fixtures::*;
pub use runtime_inputs::{IncomingHookEvent, hook_event, set_worker_spawn_time};
pub use service_adapters::{always_succeeds_cube, always_succeeds_runner};
pub use session_adapter::make_session_sink;

pub mod probe_helpers {
    pub use boss_engine_app_test_support::probe_helpers::*;
    pub async fn sole_response(
        sink: &boss_rpc_session_queue::session_queue::SessionSink,
    ) -> boss_protocol::FrontendEvent {
        boss_engine_app_test_support::probe_helpers::sole_response(&crate::session_adapter::Session(sink)).await
    }
}
pub use fixtures::*;
pub use proposal_support::{proposal_fixtures, proposal_prelude, proposal_probes, proposal_server};
pub use test_server::{
    TestServer, attach_coordinator_to_registered_app, coordinator_chat, coordinator_handoff, coordinator_history,
    deliver_authorization, fakes_pr_detector_overrides, forward_chat_service_events, handle_frontend_connection,
    maybe_rotate_coordinator_for_context_size_at, serve_frontend_connection, sessions, source_collector_overrides,
    spawn_startup_history_import, test_credentials, test_server_state, test_server_state_with_credentials,
    test_server_state_with_fakes, test_server_state_with_fakes_and_pr_detector,
    test_server_state_with_fakes_pr_detector_and_verifier, test_server_state_with_flag_registries,
    test_server_state_with_overrides, test_server_state_with_pr_state_checker, test_server_state_with_source_collector,
};

pub mod background_confinement {
    pub use boss_engine_test_support::frontend::forbidden;
    use std::sync::Arc;

    pub async fn child_requests(
        server: Arc<crate::TestServer>,
        requests: &[serde_json::Value],
    ) -> Vec<serde_json::Value> {
        let inner = server.as_inner().clone();
        boss_engine_test_support::frontend::child_requests(requests, true, move |stream, pid| {
            let inner = inner.clone();
            async move {
                boss_engine_app::app::test_api::handle_frontend_connection(stream, inner, pid)
                    .await
                    .unwrap();
            }
        })
        .await
    }

    pub fn snapshot(server: &crate::TestServer) -> Vec<String> {
        boss_engine_test_support::frontend::snapshot(&server.work_db)
    }
}

pub mod tmux_stub {
    pub use boss_engine_app_test_support::tmux_stub::*;

    pub fn install_teardown(server: &crate::TestServer, execution_id: &str, pane_pid: i64) {
        boss_engine_app_test_support::tmux_stub::install_teardown(server, execution_id, pane_pid);
    }

    pub fn seed_teardown(server: &crate::TestServer) -> String {
        boss_engine_app_test_support::tmux_stub::seed_teardown(server)
    }
}

pub use boss_execution_contracts::ExecutionPublisher;
pub use boss_rpc_session_queue::session_queue::*;

pub use boss_engine_runtime::merge_poller;
pub use boss_execution_fixture_recipes::stub_host_adapter;
pub use service_adapters::{handoff_config, has_live_status_slot};

pub use boss_engine_completion::{CompletionFixtureExt, SourcePacketCollectorFixtureExt};
pub use boss_engine_runtime::{
    CoordinatorFixtureExt, LiveWorkerFixtureExt, RunCostFixtureExt, SessionQueueFixtureExt, SessionSinkFixtureExt,
    WorkerPoolFixtureExt, frontend_metrics,
};
