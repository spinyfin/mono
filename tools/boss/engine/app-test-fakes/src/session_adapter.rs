//! Queue adapter for shared response recipes.
boss_execution_fixture_recipes::session_sink_adapter!(boss_rpc_session_queue, Session, {
    let metrics = std::sync::Arc::new(boss_metrics::Registry::new());
    boss_rpc_session_queue::frontend_metrics::register_metrics(&metrics);
    metrics
});
