use crate::app::test_api::proposal_prelude::*;

#[tokio::test]
async fn hook_accept_overflow_is_counted_once_and_does_not_rearm_after_staging() {
    use boss_engine_completion::codex_unobserved_command::MAX_COMMANDS_PER_EXECUTION;
    use boss_engine_runtime::events_socket::{HookDecodeQueue, IncomingHookEvent};
    let (state, _dir, execution_id, _) = live_chore_execution();
    for id in 0..MAX_COMMANDS_PER_EXECUTION {
        state
            .inner
            .background
            .staged_unobserved_commands
            .record(&execution_id, &format!("command-{id}"));
    }
    let incoming = IncomingHookEvent::resolve(
        &boss_engine_driver::CodexDriver::default(),
        boss_protocol::WorkerEvent::Notification {
            session_id: "parent".into(),
            message: format!(
                "{}over-cap command",
                boss_engine_driver::codex::UNOBSERVED_COMMAND_MARKER
            ),
        },
        Some(execution_id.clone()),
        None,
        None,
    );
    let mut queue = HookDecodeQueue::default();
    crate::app::events_accept::dispatch_hook_events(&state.inner, incoming.clone(), queue.reserve()).await;
    assert_eq!(
        state.metrics.counter_value("codex.unobserved_command_overflow"),
        Some(1)
    );
    assert!(
        state
            .inner
            .background
            .staged_unobserved_commands
            .consume_unresolved(&execution_id)
    );
    // Model a Stop consuming Codex's flag between staging and native fanout.
    crate::app::worker_events::dispatch_staged_worker_event_fanout(&state.inner, &incoming).await;
    assert!(
        !state
            .inner
            .background
            .staged_unobserved_commands
            .consume_unresolved(&execution_id)
    );
    assert_eq!(
        state.metrics.counter_value("codex.unobserved_command_overflow"),
        Some(1)
    );
}
