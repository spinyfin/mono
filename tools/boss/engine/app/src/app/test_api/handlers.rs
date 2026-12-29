//! Production request-handler and helper wrappers for independent app suites.
//!
//! Functions stay `pub(super)` in their private production modules and are
//! exposed here via thin forwarding wrappers (`wrap_rpc!` or `pub [async] fn`).
//! Non-function items (types, traits, constants) that cannot be wrapped are
//! declared `pub` inside their private production module (unreachable outside
//! `test_api`) and re-exported with `pub use`.

macro_rules! wrap_rpc {
    ($mod:ident { $($fn:ident),+ $(,)? }) => {
        pub mod $mod {
            use super::super::Dispatch;
            use boss_protocol::FrontendRequest;
            $(
                pub async fn $fn(ctx: Dispatch, req: FrontendRequest) {
                    crate::app::$mod::$fn(ctx, req).await
                }
            )+
        }
    };
}

wrap_rpc!(attachments {
    handle_submit_attachment,
    handle_list_attachments,
    handle_list_attachments_for_work_item,
});
pub mod context {
    use super::super::Dispatch;
    use anyhow::Result;
    use boss_protocol::FrontendRequest;
    use boss_work_db::{Task, WorkDb};

    pub fn own_task(work_db: &WorkDb, work_item_id: &str) -> Result<Task> {
        crate::app::context::own_task(work_db, work_item_id)
    }

    pub async fn handle_get_worker_context(ctx: Dispatch, req: FrontendRequest) {
        crate::app::context::handle_get_worker_context(ctx, req).await
    }
}

pub mod pr_status {
    use super::super::Dispatch;
    use boss_protocol::FrontendRequest;

    pub use crate::app::pr_status::{
        CI_STILL_RUNNING_MESSAGE, PR_STATUS_REFRESHED_REASON, PrStatusRefreshBudget, PublishedAnnouncement,
        announce_from_publication_output, invalidate_unverified_push, parse_published_announcement,
        parse_published_head, publication_pushed_nothing, record_draft_creation,
    };

    pub fn record_first_head_publication(
        server_state: &super::super::TestServer,
        execution_id: &str,
        sha: &str,
        pr_url: Option<&str>,
    ) {
        crate::app::pr_status::first_ci_watch::record_publication(&server_state.inner, execution_id, sha, pr_url)
    }

    pub fn rearm_first_ci_watch(server_state: &super::super::TestServer) {
        crate::app::pr_status::first_ci_watch::rearm(&server_state.inner)
    }

    /// Run one first-CI watcher to completion with short bounds.
    pub async fn watch_first_ci(
        server_state: &super::super::TestServer,
        work_item_id: &str,
        pr_url: &str,
        head: &str,
        recheck: std::time::Duration,
    ) {
        use crate::app::pr_status::first_ci_watch::{Bounds, Target, watch};
        let state = &server_state.inner;
        let bounds = Bounds {
            deadline: std::time::Duration::from_secs(30),
            recheck,
            retry: recheck,
        };
        let target = Target {
            work_item_id,
            pr_url,
            head,
        };
        watch(
            &state.work_db,
            &state.ci_observations,
            state.merge_probe.as_ref(),
            &state.feature_flags,
            target,
            bounds,
        )
        .await
    }

    pub async fn handle_get_pr_status(ctx: Dispatch, req: FrontendRequest) {
        crate::app::pr_status::handle_get_pr_status(ctx, req).await
    }
    pub async fn handle_get_pr_body(ctx: Dispatch, req: FrontendRequest) {
        crate::app::pr_status::handle_get_pr_body(ctx, req).await
    }
    pub async fn handle_get_pr_checks(ctx: Dispatch, req: FrontendRequest) {
        crate::app::pr_status::handle_get_pr_checks(ctx, req).await
    }
    pub async fn handle_recheck_pr_checks(ctx: Dispatch, req: FrontendRequest) {
        crate::app::pr_status::handle_recheck_pr_checks(ctx, req).await
    }
}
wrap_rpc!(bedrock_routing { handle_set_mode });
wrap_rpc!(review {
    handle_merge_when_ready
});
wrap_rpc!(review_guide {
    handle_generate_review_guide,
    handle_get_review_guide_summary,
    handle_get_review_guide_content,
    handle_retry_review_guide,
});
wrap_rpc!(automations {
    handle_create_automation,
    handle_list_automations,
    handle_get_automation,
    handle_update_automation,
    handle_enable_automation,
    handle_disable_automation,
    handle_delete_automation,
    handle_get_automation_open_task_count,
    handle_list_editorial_actions,
    handle_list_automation_runs,
    handle_list_automation_dedup_suppressions,
    handle_list_automation_tasks,
    handle_run_automation,
    handle_create_automation_task,
});
wrap_rpc!(conflict_rules {
    handle_get_conflict_rules
});
wrap_rpc!(ci_remediation {
    handle_retry_ci_remediation
});
wrap_rpc!(metrics {
    handle_metrics_list_live
});
wrap_rpc!(proposals { handle_submit_proposal });
wrap_rpc!(planner_ops { handle_release_project });
wrap_rpc!(attentions {
    handle_action_attention_group
});

pub mod engine_meta {
    use super::super::{Dispatch, TestServer};
    use boss_protocol::FrontendRequest;

    macro_rules! wrap {
        ($($fn:ident),+ $(,)?) => {
            $(
                pub async fn $fn(ctx: Dispatch, req: FrontendRequest) {
                    crate::app::engine_meta::$fn(ctx, req).await
                }
            )+
        };
    }

    wrap!(
        handle_workspace_pool_summary,
        handle_worker_pool_summary,
        handle_get_engine_version,
        handle_get_engine_health,
        handle_get_engine_pool_config,
        handle_list_feature_flags,
        handle_set_experiment_state,
        handle_set_feature_flag,
        handle_unset_feature_flag,
        handle_register_capabilities,
        handle_get_settings,
        handle_get_offsite_backup,
        handle_set_offsite_backup,
        handle_set_setting,
        handle_kick_pr_reconcilers,
        handle_get_dispatch_concurrency,
        handle_set_dispatch_concurrency,
        handle_get_driver_quota_usage,
        handle_get_driver_traffic_split,
        handle_set_bedrock_max_workers,
        handle_sol_comparison_report,
        handle_codex_sol_percentage,
        handle_get_review_drivers,
        handle_set_review_drivers,
        handle_set_driver_pacing_override,
        handle_set_driver_traffic_split,
        handle_set_driver_traffic_level,
        handle_preview_driver_traffic_level,
        handle_set_dispatch_paused,
        handle_get_dispatch_state,
        handle_set_automation_paused,
        handle_get_automation_state,
    );

    pub fn apply_quota_availability(server: &TestServer, snapshot: &boss_protocol::DriverQuotaSnapshot) {
        crate::app::engine_meta::apply_quota_availability(&server.inner, snapshot)
    }

    pub mod flag_cleanup {
        use super::super::super::Dispatch;
        use boss_protocol::FrontendRequest;

        pub async fn handle(ctx: Dispatch, req: FrontendRequest) {
            crate::app::engine_meta::flag_cleanup::handle(ctx, req).await
        }
    }
}

pub mod hosts {
    use super::super::Dispatch;
    use boss_protocol::FrontendRequest;

    pub use crate::app::hosts::{HostProvisioner, ProvisionOutcome};

    macro_rules! wrap {
        ($($fn:ident),+ $(,)?) => {
            $(
                pub async fn $fn(ctx: Dispatch, req: FrontendRequest) {
                    crate::app::hosts::$fn(ctx, req).await
                }
            )+
        };
    }

    wrap!(
        handle_list_hosts,
        handle_get_host,
        handle_set_host_enabled,
        handle_remove_host,
        handle_add_host_tag,
        handle_remove_host_tag,
    );

    pub async fn handle_add_host_with(ctx: Dispatch, req: FrontendRequest, provisioner: &dyn HostProvisioner) {
        crate::app::hosts::handle_add_host_with(ctx, req, provisioner).await
    }
}

pub mod work_items {
    use super::super::Dispatch;
    use boss_protocol::FrontendRequest;

    macro_rules! wrap {
        ($($fn:ident),+ $(,)?) => {
            $(
                pub async fn $fn(ctx: Dispatch, req: FrontendRequest) {
                    crate::app::work_items::$fn(ctx, req).await
                }
            )+
        };
    }

    wrap!(
        handle_list_task_field_audit,
        handle_operator_question,
        handle_create_task,
        handle_create_chore,
        handle_update_work_item,
        handle_move_work_item_on_board,
        handle_create_investigation,
        handle_delete_work_item,
        handle_set_task_doc_pointer,
        handle_get_work_runtime_patch,
    );
}

pub use work_items::{handle_delete_work_item, handle_get_work_runtime_patch, handle_set_task_doc_pointer};

pub mod executions {
    use super::super::Dispatch;
    use boss_protocol::FrontendRequest;

    pub async fn handle_execution_transcript(ctx: Dispatch, req: FrontendRequest) {
        crate::app::executions::handle_execution_transcript(ctx, req).await
    }

    pub async fn handle_cancel_execution(ctx: Dispatch, req: FrontendRequest) {
        crate::app::executions::handle_cancel_execution(ctx, req).await
    }

    pub async fn handle_request_execution(ctx: Dispatch, req: FrontendRequest) {
        crate::app::executions::handle_request_execution(ctx, req).await
    }

    pub async fn read_transcript_content(
        work_db: &boss_work_db::WorkDb,
        transcript_path: &str,
    ) -> std::io::Result<String> {
        crate::app::executions::read_transcript_content(work_db, transcript_path).await
    }
}

pub mod worker_events {
    use super::super::TestServer;
    use crate::app::probes::ProbeDispatchOutcome;

    pub fn dispatch_codex_unobserved_command_on_notification(
        server: &TestServer,
        event: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) {
        crate::app::worker_events::dispatch_codex_unobserved_command_on_notification(&server.inner, event);
    }

    pub async fn dispatch_live_worker_state(
        server: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) {
        crate::app::worker_events::dispatch_live_worker_state(&server.inner, incoming).await
    }

    pub async fn dispatch_probe_now(server: &TestServer, run_id: &str) -> ProbeDispatchOutcome {
        crate::app::worker_events::dispatch_probe_now(&server.inner, run_id).await
    }

    pub async fn transcript_offset_for_run(server: &TestServer, run_id: &str) -> (Option<String>, u64) {
        crate::app::transcript_persist::transcript_offset_for_run(&server.inner, run_id).await
    }

    pub async fn converge_terminal_execution_contradiction(
        server: &TestServer,
        run_id: &str,
        event_kind: &str,
    ) -> bool {
        crate::app::worker_events::converge_terminal_execution_contradiction(&server.inner, run_id, event_kind).await
    }

    pub async fn dispatch_probe_on_stop(
        server: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) -> ProbeDispatchOutcome {
        crate::app::worker_events::dispatch_probe_on_stop(&server.inner, incoming).await
    }

    pub async fn dispatch_probe_reply_on_stop(
        server: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) {
        crate::app::worker_events::dispatch_probe_reply_on_stop(&server.inner, incoming).await
    }

    pub async fn dispatch_worker_event_fanout(
        server: &TestServer,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) {
        crate::app::worker_events::dispatch_worker_event_fanout(&server.inner, incoming).await
    }
}

pub mod spoke_projection {
    use super::super::TestServer;
    use boss_engine_driver::AgentDriver;
    use boss_engine_runtime::hub::projection::ObservationApplier;
    use std::sync::Arc;

    pub use crate::app::spoke_projection::SpokeSlotResolver;

    pub fn applier(server: &TestServer) -> Arc<dyn ObservationApplier> {
        crate::app::spoke_projection::applier(&server.inner)
    }

    pub fn start_summary_slot(server: &TestServer, slot_id: u8, run_id: &str, driver: Arc<dyn AgentDriver>) {
        crate::app::spoke_projection::start_summary_slot(&server.inner, slot_id, run_id, driver)
    }
}

pub mod spoke_probes {
    use super::super::TestServer;

    pub fn spoke_parked_for_delivery(server: &TestServer, run: &str) -> bool {
        crate::app::spoke_probes::spoke_parked_for_delivery(&server.inner, run)
    }
}

pub mod driver_availability {
    pub use crate::app::driver_availability::{quota_health_issues, traffic_split_event};
}

pub mod pane_ops {
    pub use crate::app::pane_ops::{InterruptPaneError, SendInputError, SlotOccupancy, slot_from_tmux_session_name};
}

pub mod pane_delivery {
    pub use crate::app::pane_delivery::PaneSendFailure;
}

pub mod probes {
    pub use crate::app::probes::{
        PendingProbe, ProbeDispatchOutcome, ProbeOrigin, ProbeRequeueOutcome, ReleasedReservation,
        ServerStateProbeQueuer, TaskUpdateQueued,
    };
}

pub mod approval_prompt {
    use std::time::Duration;

    pub use crate::app::approval_prompt::{
        INCOMPLETE_FAILURE_RETRY_DELAY, MAX_INCOMPLETE_FAILURE_RETRY_DELAY, UNANSWERED_APPROVAL_PROMPT_GRACE,
        UnansweredPromptOutcome, UnansweredPromptProgress,
    };

    pub fn next_incomplete_failure_retry_delay(previous: Duration) -> Duration {
        crate::app::approval_prompt::next_incomplete_failure_retry_delay(previous)
    }
}

pub mod task_update_notice {
    pub use crate::app::task_update_notice::{TaskEdit, TaskSpec, goes_back_on_the_queue_after};
}

pub mod handler_helpers {
    pub use crate::app::handler_helpers::{
        FABRICATED_PAUSE_REASON_FALLBACK, LEGACY_PAUSE_REASON_FALLBACK, METADATA_KEY_AUTOMATION_PAUSE_REASON,
        METADATA_KEY_AUTOMATION_PAUSED, METADATA_KEY_AUTOMATION_PAUSED_SINCE, METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT,
        METADATA_KEY_DISPATCH_PAUSE_ORIGIN, METADATA_KEY_DISPATCH_PAUSE_REASON, METADATA_KEY_DISPATCH_PAUSED,
        METADATA_KEY_DISPATCH_PAUSED_SINCE, TranscriptResolution,
    };

    use super::super::TestServer;
    use anyhow::Result;
    use boss_protocol::FrontendEvent;
    use boss_work_db::{TaskStatus, WorkDb, WorkItem};

    pub fn persist_live_status_disabled_slots(work_db: &WorkDb, slot_ids: &[u8]) -> Result<()> {
        crate::app::handler_helpers::persist_live_status_disabled_slots(work_db, slot_ids)
    }

    pub fn load_live_status_disabled_slots(work_db: &WorkDb) -> Vec<u8> {
        crate::app::handler_helpers::load_live_status_disabled_slots(work_db)
    }

    pub fn load_dispatch_paused_state(
        work_db: &WorkDb,
    ) -> (bool, u64, boss_execution_contracts::DispatchPauseOrigin, Option<String>) {
        crate::app::handler_helpers::load_dispatch_paused_state(work_db)
    }

    pub fn load_automation_paused_state(work_db: &WorkDb) -> (bool, u64, Option<String>) {
        crate::app::handler_helpers::load_automation_paused_state(work_db)
    }

    pub fn load_dispatch_concurrency_limit(work_db: &WorkDb) -> usize {
        crate::app::handler_helpers::load_dispatch_concurrency_limit(work_db)
    }

    pub fn duplicate_or_work_error(err: anyhow::Error) -> FrontendEvent {
        crate::app::handler_helpers::duplicate_or_work_error(err)
    }

    pub fn in_review_chore_execution(work_db: &WorkDb, item: &WorkItem) -> Option<String> {
        crate::app::handler_helpers::in_review_chore_execution(work_db, item)
    }

    pub fn active_to_todo_execution(
        work_db: &WorkDb,
        previous_status: &Option<TaskStatus>,
        item: &WorkItem,
    ) -> Option<String> {
        crate::app::handler_helpers::active_to_todo_execution(work_db, previous_status, item)
    }

    pub fn live_execution_for_task_id(work_db: &WorkDb, task_id: &str) -> Option<String> {
        crate::app::handler_helpers::live_execution_for_task_id(work_db, task_id)
    }

    pub fn build_chore_update_message(
        old_name: &str,
        new_name: &str,
        old_description: &str,
        new_description: &str,
    ) -> Option<String> {
        crate::app::handler_helpers::build_chore_update_message(old_name, new_name, old_description, new_description)
    }

    pub fn segment_to_wire(s: boss_transcript_markdown::TranscriptSegment) -> boss_protocol::TranscriptSegment {
        crate::app::handler_helpers::segment_to_wire(s)
    }

    pub fn tail_lines_from_content(contents: &str, lines: usize) -> (Vec<String>, bool) {
        crate::app::handler_helpers::tail_lines_from_content(contents, lines)
    }

    pub fn resolve_transcript_for_tail(server: &TestServer, run_id: &str) -> TranscriptResolution {
        crate::app::handler_helpers::resolve_transcript_for_tail(&server.inner, run_id)
    }

    pub fn active_chore_run_id(server: &TestServer, item: &boss_work_db::WorkItem) -> Option<String> {
        crate::app::handler_helpers::active_chore_run_id(&server.inner, item)
    }

    pub fn build_live_status_debug_report(
        server: &TestServer,
        work_db: &boss_work_db::WorkDb,
    ) -> boss_protocol::LiveStatusDebugReport {
        crate::app::handler_helpers::build_live_status_debug_report(&server.inner, work_db)
    }
}

pub mod conditions {
    use super::super::TestServer;

    pub fn build_current_conditions(server: &TestServer) -> Vec<boss_protocol::EngineCondition> {
        crate::app::conditions::build_current_conditions(&server.inner)
    }
}

pub mod process_signals {
    pub use crate::app::process_signals::{current_parent_pid, pid_is_alive, register_app_session_trust_ok};

    pub fn resolve_status_actor(server: &super::super::TestServer, peer_pid: Option<libc::pid_t>) -> &'static str {
        crate::app::process_signals::resolve_status_actor(&server.inner, peer_pid)
    }
}

pub mod probe_interrupt {
    use super::super::TestServer;
    use crate::app::probes::PendingProbe;

    pub use crate::app::probe_interrupt::InterruptingDelivery;

    pub async fn deliver_probe_interrupting(server: &TestServer, run_id: &str, probe_id: &str) -> InterruptingDelivery {
        crate::app::probe_interrupt::deliver_probe_interrupting(&server.inner, run_id, probe_id).await
    }

    pub async fn requeue_after_write_declined(
        server: &TestServer,
        run_id: &str,
        probe: PendingProbe,
        interrupt: boss_protocol::ProbeInterruptOutcome,
        attempts: u8,
        reason: &str,
    ) -> InterruptingDelivery {
        crate::app::probe_interrupt::requeue_after_write_declined(
            &server.inner,
            run_id,
            probe,
            interrupt,
            attempts,
            reason,
        )
        .await
    }
}

pub mod server {
    pub mod startup_attentions {
        use super::super::super::TestServer;

        pub async fn raise_coordinator_restart_ceiling_attention(server: &TestServer) {
            crate::app::server::startup_attentions::raise_coordinator_restart_ceiling_attention(&server.inner).await
        }

        pub async fn raise_coordinator_restart_churn_attention(server: &TestServer) {
            crate::app::server::startup_attentions::raise_coordinator_restart_churn_attention(&server.inner).await
        }

        pub async fn raise_tmux_preflight_attention(server: &TestServer, reason: &str) {
            crate::app::server::startup_attentions::raise_tmux_preflight_attention(&server.inner, reason).await
        }

        pub async fn clear_coordinator_restart_health_notices(server: &TestServer) {
            crate::app::server::startup_attentions::clear_coordinator_restart_health_notices(&server.inner).await
        }

        pub async fn clear_tmux_preflight_health_notices(server: &TestServer) {
            crate::app::server::startup_attentions::clear_tmux_preflight_health_notices(&server.inner).await
        }
    }
}
