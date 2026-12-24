//! Production request and worker-event routing exposed only to test fixtures.

use super::TestServer;
use crate::app::probe_interrupt::InterruptingDelivery;
use crate::app::probes::PendingProbe;
use crate::app::*;
use boss_engine_live_worker_state::ApplyEventOutcome;
use boss_protocol::{ProbeInterruptOutcome, WorkItemPatch};

pub use super::TestServer as ServerState;
pub use crate::app::pane_delivery::{PaneInjectOutcome, PaneInputPosture, PaneSendFailure};
pub use crate::app::pane_ops::{
    FocusPaneError, InterruptPaneError, OpenDocumentError, RevealItemError, SendInputError,
};
pub use crate::app::probes::ProbeDispatchOutcome;
pub use crate::app::{PeerClass, RpcTier};

pub mod probe_deadline {
    pub const NON_INTERRUPTING_QUEUE_TIMEOUT: std::time::Duration =
        crate::app::probe_deadline::NON_INTERRUPTING_QUEUE_TIMEOUT;
    pub const PROBE_DELIVERY_TIMEOUT: std::time::Duration = crate::app::probe_deadline::PROBE_DELIVERY_TIMEOUT;
    pub const PROBE_MAX_DELIVERY_LIFETIME: std::time::Duration =
        crate::app::probe_deadline::PROBE_MAX_DELIVERY_LIFETIME;
}
pub mod live_worker_broadcast {
    pub const LIVE_WORKER_BROADCAST_INTERVAL: std::time::Duration =
        crate::app::live_worker_broadcast::LIVE_WORKER_BROADCAST_INTERVAL;
}
pub mod probes {
    pub use crate::app::probes::{
        PROBE_UNDELIVERED_ATTENTION_KIND, ProbeOrigin, ProbeRequeueOutcome, TaskUpdateQueued,
    };
}
pub mod task_update_notice {
    pub use crate::app::task_update_notice::{TaskEdit, TaskSpec};
}
pub mod pane_ops {
    pub use crate::app::pane_ops::{RevealItemError, SendInputError};
}
pub mod readoption {
    pub const PROGRESS_INGRESS_UNRECOVERABLE_ATTENTION_KIND: &str =
        crate::app::readoption::PROGRESS_INGRESS_UNRECOVERABLE_ATTENTION_KIND;
}
pub mod tmux_teardown {
    pub use crate::app::tmux_teardown::GrokTeardownSettleDiag;
    pub use crate::app::tmux_teardown::TmuxTeardownOutcome;
    pub const GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON: &str =
        crate::app::tmux_teardown::GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON;
    pub const GROK_TEARDOWN_INGEST_FAILED_REASON: &str = crate::app::tmux_teardown::GROK_TEARDOWN_INGEST_FAILED_REASON;
}
pub mod worker_events {
    pub async fn dispatch_completion_on_stop(
        server: &super::TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
        defer_finalization: bool,
    ) {
        crate::app::native_boundary::dispatch_completion_on_stop(&server.inner, incoming, defer_finalization).await;
    }
    use super::*;
    pub async fn dispatch_worker_event_fanout(
        server_state: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) {
        crate::app::worker_events::dispatch_worker_event_fanout(&server_state.inner, incoming).await
    }

    pub fn persist_applied_semantic_progress(
        server_state: &TestServer,
        run_id: &str,
        slot_id: u8,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
        outcome: &ApplyEventOutcome,
    ) {
        crate::app::worker_events::persist_applied_semantic_progress(
            &server_state.inner,
            run_id,
            slot_id,
            incoming,
            outcome,
        )
    }

    pub async fn dispatch_live_worker_state(
        server_state: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) {
        crate::app::worker_events::dispatch_live_worker_state(&server_state.inner, incoming).await
    }

    pub async fn converge_terminal_execution_contradiction(
        server_state: &TestServer,
        run_id: &str,
        event_kind: &str,
    ) -> bool {
        crate::app::worker_events::converge_terminal_execution_contradiction(&server_state.inner, run_id, event_kind)
            .await
    }

    pub async fn dispatch_probe_on_stop(
        server_state: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) -> ProbeDispatchOutcome {
        crate::app::worker_events::dispatch_probe_on_stop(&server_state.inner, incoming).await
    }

    pub async fn dispatch_probe_on_post_tool_use(
        server_state: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) -> ProbeDispatchOutcome {
        crate::app::worker_events::dispatch_probe_on_post_tool_use(&server_state.inner, incoming).await
    }

    pub async fn dispatch_probe_now(server_state: &TestServer, run_id: &str) -> ProbeDispatchOutcome {
        crate::app::worker_events::dispatch_probe_now(&server_state.inner, run_id).await
    }

    pub async fn dispatch_probe_reply_on_stop(
        server_state: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) {
        crate::app::worker_events::dispatch_probe_reply_on_stop(&server_state.inner, incoming).await
    }
}

pub mod probe_interrupt {
    pub const INTERRUPT_NOTICE: &str = crate::app::probe_interrupt::INTERRUPT_NOTICE;
    pub const NUDGE_NOTICE: &str = crate::app::probe_interrupt::NUDGE_NOTICE;
    use super::*;
    pub async fn deliver_probe_interrupting(
        server_state: &TestServer,
        run_id: &str,
        probe_id: &str,
    ) -> InterruptingDelivery {
        crate::app::probe_interrupt::deliver_probe_interrupting(&server_state.inner, run_id, probe_id).await
    }

    pub async fn deliver_reserved_probe_interrupting(
        server_state: &TestServer,
        run_id: &str,
        slot_id: u8,
        probe: PendingProbe,
    ) -> InterruptingDelivery {
        crate::app::probe_interrupt::deliver_reserved_probe_interrupting(&server_state.inner, run_id, slot_id, probe)
            .await
    }

    pub async fn settle_unconfirmed_write(
        server_state: &TestServer,
        run_id: &str,
        slot_id: u8,
        probe: &PendingProbe,
        success_message: &'static str,
        interrupt: ProbeInterruptOutcome,
        attempts: u8,
    ) -> InterruptingDelivery {
        crate::app::probe_interrupt::settle_unconfirmed_write(
            &server_state.inner,
            run_id,
            slot_id,
            probe,
            success_message,
            interrupt,
            attempts,
        )
        .await
    }
}

pub mod probe_reply_text {
    pub fn extract_last_assistant_text(
        driver: Option<&dyn boss_engine_driver::AgentDriver>,
        chunk: &str,
    ) -> Option<String> {
        crate::app::probe_reply_text::extract_last_assistant_text(driver, chunk)
    }
}

pub mod process_signals {
    use super::*;
    pub fn resolve_status_actor(server_state: &TestServer, peer_pid: Option<libc::pid_t>) -> &'static str {
        crate::app::process_signals::resolve_status_actor(&server_state.inner, peer_pid)
    }

    pub async fn reap_worker_process_tree(tmux: &boss_tmux::Tmux, token: &str) -> anyhow::Result<()> {
        crate::app::process_signals::reap_worker_process_tree(tmux, token).await
    }
}

pub mod panes {
    use super::*;
    pub async fn handle_request_worker_pane_attach(ctx: Dispatch, req: FrontendRequest) {
        crate::app::panes::handle_request_worker_pane_attach(ctx, req).await
    }
}

pub mod executions {
    use super::*;
    pub async fn handle_probe_run(ctx: Dispatch, req: FrontendRequest) {
        crate::app::executions::handle_probe_run(ctx, req).await
    }

    pub async fn handle_probe_status(ctx: Dispatch, req: FrontendRequest) {
        crate::app::executions::handle_probe_status(ctx, req).await
    }

    pub async fn handle_reap_run(ctx: Dispatch, req: FrontendRequest) {
        crate::app::executions::handle_reap_run(ctx, req).await
    }
}

pub mod work_items {
    use super::*;
    pub fn resolve_write_actor(
        server_state: &TestServer,
        peer_pid: Option<libc::pid_t>,
        requested_priority: Option<&str>,
        current_priority: Option<&str>,
    ) -> anyhow::Result<&'static str> {
        crate::app::work_items::resolve_write_actor(&server_state.inner, peer_pid, requested_priority, current_priority)
    }

    pub fn refuse_agent_parking(server_state: &TestServer, peer_pid: Option<libc::pid_t>) -> anyhow::Result<()> {
        crate::app::work_items::refuse_agent_parking(&server_state.inner, peer_pid)
    }

    pub async fn handle_update_work_item(ctx: Dispatch, req: FrontendRequest) {
        crate::app::work_items::handle_update_work_item(ctx, req).await
    }

    pub async fn apply_work_item_patch(ctx: Dispatch, id: String, patch: WorkItemPatch) {
        crate::app::work_items::apply_work_item_patch(ctx, id, patch, None).await
    }
}

pub mod proposals {
    use super::*;
    pub async fn handle_submit_proposal(ctx: Dispatch, req: FrontendRequest) {
        crate::app::proposals::handle_submit_proposal(ctx, req).await
    }
}

pub mod transcript_persist {
    use super::*;
    pub async fn persist_transcript_and_capture_cost(
        server_state: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
        run_id: &str,
        resolved_path: Option<&str>,
        from_cache: bool,
    ) {
        crate::app::transcript_persist::persist_transcript_and_capture_cost(
            &server_state.inner,
            incoming,
            run_id,
            resolved_path,
            from_cache,
        )
        .await
    }
}

pub mod parked_delivery {
    pub const RETURN_RETRIES: u32 = crate::app::parked_delivery::RETURN_RETRIES;
    pub const TURN_START_CONFIRM_TIMEOUT: std::time::Duration = crate::app::parked_delivery::TURN_START_CONFIRM_TIMEOUT;
}

pub fn build_chore_update_message(
    old_name: &str,
    new_name: &str,
    old_description: &str,
    new_description: &str,
) -> Option<String> {
    crate::app::handler_helpers::build_chore_update_message(old_name, new_name, old_description, new_description)
}
