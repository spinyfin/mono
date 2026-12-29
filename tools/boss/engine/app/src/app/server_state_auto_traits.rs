//! `ServerState` is declared `Send` and `Sync` here, so that the compiler
//! does not have to work it out again for every trait method that holds one.
//!
//! This exists for build time only. Left to infer the two traits, rustc proves
//! them by walking every field of `ServerState` and everything those fields
//! contain. A plain `async fn` pays for that walk once, because the result is
//! cached for the whole crate. An `#[async_trait]` method cannot use that
//! cache: its future has to be `Send` under the method's own lifetime bounds,
//! so each such method repeated the walk, two thousand trait queries at a
//! time. That was close to half of this crate's compile time as a library and
//! about a third of its test build. With the traits declared, the proof for
//! `ServerState` is one step wherever it is asked for.
//!
//! How to measure this again:
//! `tools/boss/docs/investigations/engine-app-compile-cost-2026-12-28.md`.

use super::ServerState;

// SAFETY: a struct is `Send` when all of its fields are, and `Sync` likewise.
// That is the whole rule the compiler applies when it infers the two traits,
// and `server_state_fields!` below makes it apply the same rule: it names
// every field, the compiler rejects the list if a field is missing, and each
// field is passed to a function that only accepts `Send + Sync` values. A
// field that is not safe to share therefore fails the build here, as it would
// have failed at the first `tokio::spawn` before. A field that refers back to
// `ServerState` (`_self_weak`) is checked on the assumption that these impls
// hold, which is also how the inferred traits treat a cycle.
unsafe impl Send for ServerState {}
unsafe impl Sync for ServerState {}

/// Checks at compile time that every field of `ServerState` is `Send + Sync`.
///
/// Add a new field here with the same `#[cfg]` it has on the struct. The
/// pattern has no `..`, so a field left out is a compile error.
macro_rules! server_state_fields {
    ($($(#[$cfg:meta])? $field:ident),* $(,)?) => {
        const _: fn(&ServerState) = |state| {
            fn send_and_sync<T: ?Sized + Send + Sync>(_: &T) {}
            let ServerState { $($(#[$cfg])? $field),* } = state;
            $($(#[$cfg])? send_and_sync($field);)*
        };
    };
}

server_state_fields! {
    read_admission,
    live_read_admission,
    work_db,
    hub_stream,
    spoke_turns,
    execution_coordinator,
    completion_handler,
    cube_client,
    publisher,
    merge_probe,
    ci_observations,
    ci_log_reader,
    pr_status_refresh_budget,
    direct_merge_executor,
    dispatch_events,
    dispatch_event_root,
    topic_broker,
    event_bus,
    worker_registry,
    propose_runs,
    frontend_socket_path,
    propose_agent_program,
    live_worker_states,
    hold_registry,
    wait_registry,
    accepted_hook_seq,
    teardown_registry,
    spawn_health,
    driver_quota,
    progression_launch_backoff,
    merge_detection_stall,
    ci_stall,
    bedrock_throttle,
    outstanding_approval_prompts,
    review_guide_reenqueue,
    post_bind_startup,
    background_startup,
    coordinator,
    pane,
    tmux,
    background,
    published_queued_dispatch,
    live_status_manager,
    #[cfg(any(test, feature = "test-support"))]
    grok_teardown_settle_window_override,
    #[cfg(any(test, feature = "test-support"))]
    grok_teardown_lookup_budget_override,
    #[cfg(any(test, feature = "test-support"))]
    grok_teardown_first_poll_budget_override,
    #[cfg(any(test, feature = "test-support"))]
    grok_lookup_gate,
    #[cfg(any(test, feature = "test-support"))]
    grok_first_poll_gate,
    #[cfg(any(test, feature = "test-support"))]
    grok_teardown_settle_diag,
    #[cfg(any(test, feature = "test-support"))]
    grok_ingest_gate,
    agent_jsonl_progress_manager,
    acp_workers,
    dispatcher_stats,
    transcript_path_cache,
    agy_background_tasks,
    hung_workers,
    hung_probe_states,
    run_cost_capture,
    design_docs,
    pr_diff,
    pr_files,
    pr_file_contents,
    design_doc_revalidation,
    guidance_fetches,
    org_recheck,
    editorial_deny_tracker,
    post_hoc_interception_warned,
    deferred_native_boundaries,
    native_control_watches,
    anthropic_api_key,
    cube_resolution_error,
    utility_model,
    worker_pool_size,
    automation_pool_size,
    review_pool_size,
    syspolicyd_health,
    boot_id,
    work_revision,
    work_tree_loads,
    live_worker_board_projection,
    app_pid,
    boss_pid,
    converging_terminal_runs,
    app_session,
    selected_product,
    usage_page_cache,
    conversation_redactor,
    app_channel_health,
    ipc_logger,
    _self_weak,
    feature_flags,
    capability_registry,
    pr_state_checker,
    settings,
    metrics,
    attachment_store,
    capture,
    evidence_port,
    tracker_registry,
    github_auth,
    trunk_token_store,
    trunk_client,
    tracker_credential_resolver,
    pr_reconciler_kick,
    sweep_host,
    unpark_reconciler,
    max_review_cycles,
    control_token,
    shutdown_trigger,
    timer_wheel,
    driver_availability,
    condition_since_tracker,
}
