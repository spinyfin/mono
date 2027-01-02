//! Lossless conversions between `boss_protocol` worker-inspection types and
//! the `boss.client.v1.RunsService` protobuf messages.

use std::collections::BTreeMap;

use boss_protocol::{
    DispatchFailureAttempt, DispatchWaitBlocker, DispatcherStatsReport, ExperimentApplication, HostedPaneState,
    HostedPaneStatus, LaunchExperimentDirective, LaunchInstructionPayload, LaunchOptionsSummary, LaunchPromptState,
    LaunchPromptSummary, LiveStatusDebugReport, LiveStatusSlotDebug, LiveWorkerState, ProbeDeliveryState,
    ProbeResumeEvidence, QueuedDisplay, QueuedTooltipTime, ReviewGuideReenqueueSummary, TaskRuntime, TmuxAdoptionState,
    TmuxWorkerStatus, WaitBlockerRef, WorkerActivity, WorkerPoolClaimEntry, WorkerPoolEntry, WorkspacePoolEntry,
};
use boss_protocol_client_operator::v1 as proto;

use crate::runs::{
    execution_status_from_proto, execution_status_to_proto, experiments_from_proto, experiments_to_proto,
};
use crate::{ConvertError, u64_to_usize};

fn u32_to_u8(field: &'static str, value: u32) -> Result<u8, ConvertError> {
    u8::try_from(value).map_err(|_| ConvertError::OutOfRange {
        field,
        value: value as u64,
    })
}

proto_enum!(
    worker_activity_to_proto,
    worker_activity_from_proto,
    WorkerActivity,
    WorkerActivity,
    [
        Spawning,
        Working,
        WaitingForInput,
        WaitingOnWork,
        WaitOverdue,
        Idle,
        Errored,
        Terminated,
    ]
);

proto_enum!(
    tmux_adoption_state_to_proto,
    tmux_adoption_state_from_proto,
    TmuxAdoptionState,
    TmuxAdoptionState,
    [NotTmuxHosted, Adopted, SessionMissing, TokenMismatch, ProbeUnavailable,]
);

proto_enum!(
    launch_prompt_state_to_proto,
    launch_prompt_state_from_proto,
    LaunchPromptState,
    LaunchPromptState,
    [Recorded, Pruned, NotRecorded]
);

proto_enum!(
    probe_delivery_state_to_proto,
    probe_delivery_state_from_proto,
    ProbeDeliveryState,
    ProbeDeliveryState,
    [
        Queued,
        Injected,
        Consumed,
        Buffered,
        Unconfirmed,
        Replied,
        Dropped,
        Abandoned,
        Orphaned,
        InterruptFailed,
        Undeliverable,
    ]
);

proto_enum!(
    probe_resume_evidence_to_proto,
    probe_resume_evidence_from_proto,
    ProbeResumeEvidence,
    ProbeResumeEvidence,
    [Confirmed, Unconfirmed]
);

pub fn live_worker_state_to_proto(value: &LiveWorkerState) -> proto::LiveWorkerState {
    proto::LiveWorkerState {
        experiments: Some(experiments_to_proto(&value.experiments)),
        slot_id: value.slot_id as u32,
        name: value.name.clone(),
        run_id: value.run_id.clone(),
        model: value.model.clone(),
        observed_model: value.observed_model.clone(),
        driver: value.driver.clone(),
        shell_pid: value.shell_pid,
        last_event_at: value.last_event_at.clone(),
        current_tool: value.current_tool.clone(),
        last_tool_ended_at: value.last_tool_ended_at.clone(),
        activity: worker_activity_to_proto(value.activity) as i32,
        live_status: value.live_status.clone(),
        live_status_at: value.live_status_at.clone(),
        recovery_status: value.recovery_status.clone(),
        recovery_resume_at: value.recovery_resume_at,
        hung_since: value.hung_since.clone(),
        work_item_id: value.work_item_id.clone(),
        work_item_name: value.work_item_name.clone(),
        work_item_short_id: value.work_item_short_id,
        owning_work_item_id: value.owning_work_item_id.clone(),
        owning_work_item_title: value.owning_work_item_title.clone(),
        product_id: value.product_id.clone(),
        product_name: value.product_name.clone(),
        pr_url: value.pr_url.clone(),
        execution_id: value.execution_id.clone(),
        pool: value.pool.clone(),
        kind: value.kind.clone(),
        held: value.held,
        wait_reason: value.wait_reason.clone(),
        wait_expires_at: value.wait_expires_at.clone(),
        tmux_hosted: value.tmux_hosted,
        conversation_feed: value.conversation_feed,
        agent_type: value.agent_type.clone(),
        review_stage: value.review_stage.clone(),
        project_id: value.project_id.clone(),
        project_name: value.project_name.clone(),
        host_id: value.host_id.clone(),
        started_at: value.started_at.clone(),
        viewer_attach_error: value.viewer_attach_error.clone(),
    }
}

pub fn live_worker_state_from_proto(value: proto::LiveWorkerState) -> Result<LiveWorkerState, ConvertError> {
    Ok(LiveWorkerState {
        experiments: value
            .experiments
            .map(experiments_from_proto)
            .transpose()?
            .unwrap_or_default(),
        slot_id: u32_to_u8("live_worker_state.slot_id", value.slot_id)?,
        name: value.name,
        run_id: value.run_id,
        model: value.model,
        observed_model: value.observed_model,
        driver: value.driver,
        shell_pid: value.shell_pid,
        last_event_at: value.last_event_at,
        current_tool: value.current_tool,
        last_tool_ended_at: value.last_tool_ended_at,
        activity: worker_activity_from_proto(value.activity)?,
        live_status: value.live_status,
        live_status_at: value.live_status_at,
        recovery_status: value.recovery_status,
        recovery_resume_at: value.recovery_resume_at,
        hung_since: value.hung_since,
        work_item_id: value.work_item_id,
        work_item_name: value.work_item_name,
        work_item_short_id: value.work_item_short_id,
        owning_work_item_id: value.owning_work_item_id,
        owning_work_item_title: value.owning_work_item_title,
        product_id: value.product_id,
        product_name: value.product_name,
        pr_url: value.pr_url,
        execution_id: value.execution_id,
        pool: value.pool,
        kind: value.kind,
        held: value.held,
        wait_reason: value.wait_reason,
        wait_expires_at: value.wait_expires_at,
        tmux_hosted: value.tmux_hosted,
        conversation_feed: value.conversation_feed,
        agent_type: value.agent_type,
        review_stage: value.review_stage,
        project_id: value.project_id,
        project_name: value.project_name,
        host_id: value.host_id,
        started_at: value.started_at,
        viewer_attach_error: value.viewer_attach_error,
    })
}

fn hosted_pane_state_to_proto(value: &HostedPaneState) -> proto::HostedPaneState {
    let kind = match value {
        HostedPaneState::Live => proto::hosted_pane_state::Kind::Live(true),
        HostedPaneState::LiveProcessNoRegistry { evidence } => {
            proto::hosted_pane_state::Kind::LiveProcessNoRegistryEvidence(evidence.clone())
        }
        HostedPaneState::DurableOccupantNoRegistry { status } => {
            proto::hosted_pane_state::Kind::DurableOccupantNoRegistryStatus(status.clone())
        }
        HostedPaneState::OccupancyInconclusive { evidence } => {
            proto::hosted_pane_state::Kind::OccupancyInconclusiveEvidence(evidence.clone())
        }
        HostedPaneState::Husk => proto::hosted_pane_state::Kind::Husk(true),
    };
    proto::HostedPaneState { kind: Some(kind) }
}

fn hosted_pane_state_from_proto(value: proto::HostedPaneState) -> Result<HostedPaneState, ConvertError> {
    match value.kind {
        Some(proto::hosted_pane_state::Kind::Live(_)) => Ok(HostedPaneState::Live),
        Some(proto::hosted_pane_state::Kind::LiveProcessNoRegistryEvidence(evidence)) => {
            Ok(HostedPaneState::LiveProcessNoRegistry { evidence })
        }
        Some(proto::hosted_pane_state::Kind::DurableOccupantNoRegistryStatus(status)) => {
            Ok(HostedPaneState::DurableOccupantNoRegistry { status })
        }
        Some(proto::hosted_pane_state::Kind::OccupancyInconclusiveEvidence(evidence)) => {
            Ok(HostedPaneState::OccupancyInconclusive { evidence })
        }
        Some(proto::hosted_pane_state::Kind::Husk(_)) => Ok(HostedPaneState::Husk),
        None => Err(ConvertError::MissingField("hosted_pane_state.kind")),
    }
}

pub fn hosted_pane_status_to_proto(value: &HostedPaneStatus) -> proto::HostedPaneStatus {
    proto::HostedPaneStatus {
        slot_id: value.slot_id as u32,
        run_id: value.run_id.clone(),
        crew_name: value.crew_name.clone(),
        summary: value.summary.clone(),
        task_title: value.task_title.clone(),
        state: Some(hosted_pane_state_to_proto(&value.state)),
    }
}

pub fn hosted_pane_status_from_proto(value: proto::HostedPaneStatus) -> Result<HostedPaneStatus, ConvertError> {
    Ok(HostedPaneStatus {
        slot_id: u32_to_u8("hosted_pane_status.slot_id", value.slot_id)?,
        run_id: value.run_id,
        crew_name: value.crew_name,
        summary: value.summary,
        task_title: value.task_title,
        state: hosted_pane_state_from_proto(
            value
                .state
                .ok_or(ConvertError::MissingField("hosted_pane_status.state"))?,
        )?,
    })
}

pub fn tmux_worker_status_to_proto(value: &TmuxWorkerStatus) -> proto::TmuxWorkerStatus {
    proto::TmuxWorkerStatus {
        execution_id: value.execution_id.clone(),
        session_name: value.session_name.clone(),
        adoption_state: tmux_adoption_state_to_proto(value.adoption_state) as i32,
        pane_dead: value.pane_dead,
        last_output_at: value.last_output_at.clone(),
        attach_command: value.attach_command.clone(),
    }
}

pub fn tmux_worker_status_from_proto(value: proto::TmuxWorkerStatus) -> Result<TmuxWorkerStatus, ConvertError> {
    Ok(TmuxWorkerStatus {
        execution_id: value.execution_id,
        session_name: value.session_name,
        adoption_state: tmux_adoption_state_from_proto(value.adoption_state)?,
        pane_dead: value.pane_dead,
        last_output_at: value.last_output_at,
        attach_command: value.attach_command,
    })
}

pub fn task_runtime_to_proto(value: &TaskRuntime) -> proto::TaskRuntime {
    proto::TaskRuntime {
        work_item_id: value.work_item_id.clone(),
        current_run_id: value.current_run_id.clone(),
        execution_id: value.execution_id.clone(),
        execution_status: value
            .execution_status
            .as_ref()
            .map(|s| execution_status_to_proto(s) as i32),
        run_status: value.run_status.clone(),
        dispatch_retry_at: value.dispatch_retry_at.clone(),
        dispatch_wait_reason: value.dispatch_wait_reason.clone(),
        dispatch_wait_label: value.dispatch_wait_label.clone(),
        dispatch_wait_since: value.dispatch_wait_since.clone(),
        dispatch_not_before: value.dispatch_not_before.clone(),
        queued_display: value.queued_display.as_ref().map(|display| proto::QueuedDisplay {
            text: display.text.clone(),
            next_up_text: display.next_up_text.clone(),
            tooltip_times: display
                .tooltip_times
                .iter()
                .map(|time| proto::QueuedTooltipTime {
                    epoch: time.epoch,
                    label: time.label.clone(),
                })
                .collect(),
        }),
        dispatch_wait_blocker: value
            .dispatch_wait_blocker
            .as_ref()
            .map(|blocker| proto::DispatchWaitBlocker {
                work_item_id: blocker.work_item_id.clone(),
                product_id: blocker.product_id.clone(),
                short_id: blocker.short_id,
                kind: blocker.kind.clone(),
                title: blocker.title.clone(),
                pr_url: blocker.pr_url.clone(),
                pr_label: blocker.pr_label.clone(),
                state_label: blocker.state_label.clone(),
                next_actor: blocker.next_actor.clone(),
            }),
        dispatch_failures: value
            .dispatch_failures
            .iter()
            .map(|attempt| proto::DispatchFailureAttempt {
                error_text: attempt.error_text.clone(),
                happened_at: attempt.happened_at.clone(),
            })
            .collect(),
        next_actor: value.next_actor.clone(),
        wait_chain: value
            .wait_chain
            .iter()
            .map(|hop| proto::WaitBlockerRef {
                work_item_id: hop.work_item_id.clone(),
                product_id: hop.product_id.clone(),
                short_id: hop.short_id,
                kind: hop.kind.clone(),
                title: hop.title.clone(),
                status: hop.status.clone(),
                pr_url: hop.pr_url.clone(),
                pr_label: hop.pr_label.clone(),
                state_label: hop.state_label.clone(),
                next_actor: hop.next_actor.clone(),
            })
            .collect(),
    }
}

pub fn task_runtime_from_proto(value: proto::TaskRuntime) -> Result<TaskRuntime, ConvertError> {
    Ok(TaskRuntime {
        work_item_id: value.work_item_id,
        current_run_id: value.current_run_id,
        execution_id: value.execution_id,
        execution_status: value.execution_status.map(execution_status_from_proto).transpose()?,
        run_status: value.run_status,
        dispatch_retry_at: value.dispatch_retry_at,
        dispatch_wait_reason: value.dispatch_wait_reason,
        dispatch_wait_label: value.dispatch_wait_label,
        dispatch_wait_since: value.dispatch_wait_since,
        dispatch_not_before: value.dispatch_not_before,
        queued_display: value.queued_display.map(|display| QueuedDisplay {
            text: display.text,
            next_up_text: display.next_up_text,
            tooltip_times: display
                .tooltip_times
                .into_iter()
                .map(|time| QueuedTooltipTime {
                    epoch: time.epoch,
                    label: time.label,
                })
                .collect(),
        }),
        dispatch_wait_blocker: value.dispatch_wait_blocker.map(|blocker| {
            Box::new(DispatchWaitBlocker {
                work_item_id: blocker.work_item_id,
                product_id: blocker.product_id,
                short_id: blocker.short_id,
                kind: blocker.kind,
                title: blocker.title,
                pr_url: blocker.pr_url,
                pr_label: blocker.pr_label,
                state_label: blocker.state_label,
                next_actor: blocker.next_actor,
            })
        }),
        dispatch_failures: value
            .dispatch_failures
            .into_iter()
            .map(|attempt| DispatchFailureAttempt {
                error_text: attempt.error_text,
                happened_at: attempt.happened_at,
            })
            .collect(),
        next_actor: value.next_actor,
        wait_chain: value
            .wait_chain
            .into_iter()
            .map(|hop| WaitBlockerRef {
                work_item_id: hop.work_item_id,
                product_id: hop.product_id,
                short_id: hop.short_id,
                kind: hop.kind,
                title: hop.title,
                status: hop.status,
                pr_url: hop.pr_url,
                pr_label: hop.pr_label,
                state_label: hop.state_label,
                next_actor: hop.next_actor,
            })
            .collect(),
    })
}

pub fn worker_pool_entry_to_proto(value: &WorkerPoolEntry) -> proto::WorkerPoolEntry {
    proto::WorkerPoolEntry {
        name: value.name.clone(),
        capacity: value.capacity as u64,
        idle: value.idle as u64,
        claims: value
            .claims
            .iter()
            .map(|claim| proto::WorkerPoolClaimEntry {
                worker_id: claim.worker_id.clone(),
                execution_id: claim.execution_id.clone(),
                execution_status: claim.execution_status.clone(),
                work_item_id: claim.work_item_id.clone(),
                live: claim.live,
                spilled_from_pool: claim.spilled_from_pool.clone(),
            })
            .collect(),
        effective_cap: value.effective_cap.map(|cap| cap as u64),
    }
}

pub fn worker_pool_entry_from_proto(value: proto::WorkerPoolEntry) -> Result<WorkerPoolEntry, ConvertError> {
    Ok(WorkerPoolEntry {
        name: value.name,
        capacity: u64_to_usize("worker_pool_entry.capacity", value.capacity)?,
        idle: u64_to_usize("worker_pool_entry.idle", value.idle)?,
        claims: value
            .claims
            .into_iter()
            .map(|claim| WorkerPoolClaimEntry {
                worker_id: claim.worker_id,
                execution_id: claim.execution_id,
                execution_status: claim.execution_status,
                work_item_id: claim.work_item_id,
                live: claim.live,
                spilled_from_pool: claim.spilled_from_pool,
            })
            .collect(),
        effective_cap: value
            .effective_cap
            .map(|cap| u64_to_usize("worker_pool_entry.effective_cap", cap))
            .transpose()?,
    })
}

pub fn workspace_pool_entry_to_proto(value: &WorkspacePoolEntry) -> proto::WorkspacePoolEntry {
    proto::WorkspacePoolEntry {
        workspace_id: value.workspace_id.clone(),
        workspace_path: value.workspace_path.clone(),
        state: value.state.clone(),
        lease_id: value.lease_id.clone(),
        holder: value.holder.clone(),
        task: value.task.clone(),
        leased_at_epoch_s: value.leased_at_epoch_s,
        lease_expires_at_epoch_s: value.lease_expires_at_epoch_s,
        execution_id: value.execution_id.clone(),
    }
}

pub fn workspace_pool_entry_from_proto(value: proto::WorkspacePoolEntry) -> WorkspacePoolEntry {
    WorkspacePoolEntry {
        workspace_id: value.workspace_id,
        workspace_path: value.workspace_path,
        state: value.state,
        lease_id: value.lease_id,
        holder: value.holder,
        task: value.task,
        leased_at_epoch_s: value.leased_at_epoch_s,
        lease_expires_at_epoch_s: value.lease_expires_at_epoch_s,
        execution_id: value.execution_id,
    }
}

pub fn launch_prompt_summary_to_proto(value: &LaunchPromptSummary) -> proto::LaunchPromptSummary {
    proto::LaunchPromptSummary {
        launch_id: value.launch_id,
        driver: value.driver.clone(),
        model: value.model.clone(),
        transport: value.transport.clone(),
        created_at: value.created_at.clone(),
        prompt_bytes: value.prompt_bytes,
        arms: value.arms.as_ref().map(|arms| proto::ExperimentArms {
            entries: arms.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        }),
        applications: value
            .applications
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    proto::ExperimentApplication {
                        applied: v.applied,
                        reason: v.reason.clone(),
                        channel: v.channel.clone(),
                    },
                )
            })
            .collect(),
        instruction_payload: value.instruction_payload.clone(),
        instruction_payloads: value
            .instruction_payloads
            .as_ref()
            .map(|entries| proto::LaunchInstructionPayloadList {
                entries: entries
                    .iter()
                    .map(|entry| proto::LaunchInstructionPayload {
                        channel: entry.channel.clone(),
                        payload: entry.payload.clone(),
                    })
                    .collect(),
            }),
        experiment_directives: value.experiment_directives.as_ref().map(|entries| {
            proto::LaunchExperimentDirectiveList {
                entries: entries
                    .iter()
                    .map(|entry| proto::LaunchExperimentDirective {
                        experiment: entry.experiment.clone(),
                        version: entry.version.clone(),
                        directive: entry.directive.clone(),
                        channel: entry.channel.clone(),
                    })
                    .collect(),
            }
        }),
        launch_options: value.launch_options.as_ref().map(|opts| proto::LaunchOptionsSummary {
            lean_environment: opts.lean_environment,
            codex_background_terminal_timeout_ms: opts.codex_background_terminal_timeout_ms,
            skip_prepush_checkleft_gate: opts.skip_prepush_checkleft_gate,
        }),
    }
}

pub fn launch_prompt_summary_from_proto(value: proto::LaunchPromptSummary) -> LaunchPromptSummary {
    LaunchPromptSummary {
        launch_id: value.launch_id,
        driver: value.driver,
        model: value.model,
        transport: value.transport,
        created_at: value.created_at,
        prompt_bytes: value.prompt_bytes,
        arms: value
            .arms
            .map(|arms| arms.entries.into_iter().collect::<BTreeMap<_, _>>()),
        applications: value
            .applications
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    ExperimentApplication {
                        applied: v.applied,
                        reason: v.reason,
                        channel: v.channel,
                    },
                )
            })
            .collect(),
        instruction_payload: value.instruction_payload,
        instruction_payloads: value.instruction_payloads.map(|list| {
            list.entries
                .into_iter()
                .map(|entry| LaunchInstructionPayload {
                    channel: entry.channel,
                    payload: entry.payload,
                })
                .collect()
        }),
        experiment_directives: value.experiment_directives.map(|list| {
            list.entries
                .into_iter()
                .map(|entry| LaunchExperimentDirective {
                    experiment: entry.experiment,
                    version: entry.version,
                    directive: entry.directive,
                    channel: entry.channel,
                })
                .collect()
        }),
        launch_options: value.launch_options.map(|opts| LaunchOptionsSummary {
            lean_environment: opts.lean_environment,
            codex_background_terminal_timeout_ms: opts.codex_background_terminal_timeout_ms,
            skip_prepush_checkleft_gate: opts.skip_prepush_checkleft_gate,
        }),
    }
}

pub fn live_status_debug_report_to_proto(value: &LiveStatusDebugReport) -> proto::LiveStatusDebugReport {
    proto::LiveStatusDebugReport {
        engine_version: value.engine_version.clone(),
        engine_build_sha: value.engine_build_sha.clone(),
        engine_build_dirty: value.engine_build_dirty,
        engine_build_time: value.engine_build_time.clone(),
        engine_binary_fingerprint: value.engine_binary_fingerprint.clone(),
        engine_process_started_at: value.engine_process_started_at.clone(),
        anthropic_api_key_present: value.anthropic_api_key_present,
        tracked_slot_count: value.tracked_slot_count as u64,
        disabled_slot_count: value.disabled_slot_count as u64,
        review_guide_reenqueue: value.review_guide_reenqueue.as_ref().map(|summary| {
            proto::ReviewGuideReenqueueSummary {
                build: summary.build.clone(),
                count: summary.count as u64,
                pr_urls: summary.pr_urls.clone(),
            }
        }),
        dispatcher_stats: Some(proto::DispatcherStatsReport {
            hook_events_total: value.dispatcher_stats.hook_events_total,
            hook_events_dropped_missing_run_id: value.dispatcher_stats.hook_events_dropped_missing_run_id,
            hook_events_with_transcript_path_in_payload: value
                .dispatcher_stats
                .hook_events_with_transcript_path_in_payload,
            hook_events_without_transcript_path_in_payload: value
                .dispatcher_stats
                .hook_events_without_transcript_path_in_payload,
            transcript_path_persist_updated: value.dispatcher_stats.transcript_path_persist_updated,
            transcript_path_persist_noop: value.dispatcher_stats.transcript_path_persist_noop,
            transcript_path_persist_row_missing: value.dispatcher_stats.transcript_path_persist_row_missing,
            transcript_path_persist_err: value.dispatcher_stats.transcript_path_persist_err,
            transcript_path_persist_from_cache: value.dispatcher_stats.transcript_path_persist_from_cache,
            last_hook_run_id: value.dispatcher_stats.last_hook_run_id.clone(),
            last_hook_kind: value.dispatcher_stats.last_hook_kind.clone(),
            last_hook_at: value.dispatcher_stats.last_hook_at.clone(),
        }),
        slots: value
            .slots
            .iter()
            .map(|slot| proto::LiveStatusSlotDebug {
                slot_id: slot.slot_id as u32,
                task_running: slot.task_running,
                disabled: slot.disabled,
                last_trigger_kind: slot.last_trigger_kind.clone(),
                last_trigger_at: slot.last_trigger_at.clone(),
                last_real_trigger_kind: slot.last_real_trigger_kind.clone(),
                last_real_trigger_at: slot.last_real_trigger_at.clone(),
                last_synthetic_trigger_at: slot.last_synthetic_trigger_at.clone(),
                last_outcome_tag: slot.last_outcome_tag.clone(),
                last_outcome_detail: slot.last_outcome_detail.clone(),
                last_outcome_at: slot.last_outcome_at.clone(),
                last_success_at: slot.last_success_at.clone(),
                last_success_text: slot.last_success_text.clone(),
                transcript_path: slot.transcript_path.clone(),
                last_redacted_bytes: slot.last_redacted_bytes,
            })
            .collect(),
    }
}

pub fn live_status_debug_report_from_proto(
    value: proto::LiveStatusDebugReport,
) -> Result<LiveStatusDebugReport, ConvertError> {
    let stats = value
        .dispatcher_stats
        .ok_or(ConvertError::MissingField("live_status_debug_report.dispatcher_stats"))?;
    let review_guide_reenqueue = value
        .review_guide_reenqueue
        .map(|summary| {
            Ok(ReviewGuideReenqueueSummary {
                build: summary.build,
                count: u64_to_usize("review_guide_reenqueue.count", summary.count)?,
                pr_urls: summary.pr_urls,
            })
        })
        .transpose()?;
    let slots = value
        .slots
        .into_iter()
        .map(|slot| {
            Ok(LiveStatusSlotDebug {
                slot_id: u32_to_u8("live_status_slot_debug.slot_id", slot.slot_id)?,
                task_running: slot.task_running,
                disabled: slot.disabled,
                last_trigger_kind: slot.last_trigger_kind,
                last_trigger_at: slot.last_trigger_at,
                last_real_trigger_kind: slot.last_real_trigger_kind,
                last_real_trigger_at: slot.last_real_trigger_at,
                last_synthetic_trigger_at: slot.last_synthetic_trigger_at,
                last_outcome_tag: slot.last_outcome_tag,
                last_outcome_detail: slot.last_outcome_detail,
                last_outcome_at: slot.last_outcome_at,
                last_success_at: slot.last_success_at,
                last_success_text: slot.last_success_text,
                transcript_path: slot.transcript_path,
                last_redacted_bytes: slot.last_redacted_bytes,
            })
        })
        .collect::<Result<Vec<_>, ConvertError>>()?;
    Ok(LiveStatusDebugReport {
        engine_version: value.engine_version,
        engine_build_sha: value.engine_build_sha,
        engine_build_dirty: value.engine_build_dirty,
        engine_build_time: value.engine_build_time,
        engine_binary_fingerprint: value.engine_binary_fingerprint,
        engine_process_started_at: value.engine_process_started_at,
        anthropic_api_key_present: value.anthropic_api_key_present,
        tracked_slot_count: u64_to_usize("live_status_debug_report.tracked_slot_count", value.tracked_slot_count)?,
        disabled_slot_count: u64_to_usize(
            "live_status_debug_report.disabled_slot_count",
            value.disabled_slot_count,
        )?,
        review_guide_reenqueue,
        dispatcher_stats: DispatcherStatsReport {
            hook_events_total: stats.hook_events_total,
            hook_events_dropped_missing_run_id: stats.hook_events_dropped_missing_run_id,
            hook_events_with_transcript_path_in_payload: stats.hook_events_with_transcript_path_in_payload,
            hook_events_without_transcript_path_in_payload: stats.hook_events_without_transcript_path_in_payload,
            transcript_path_persist_updated: stats.transcript_path_persist_updated,
            transcript_path_persist_noop: stats.transcript_path_persist_noop,
            transcript_path_persist_row_missing: stats.transcript_path_persist_row_missing,
            transcript_path_persist_err: stats.transcript_path_persist_err,
            transcript_path_persist_from_cache: stats.transcript_path_persist_from_cache,
            last_hook_run_id: stats.last_hook_run_id,
            last_hook_kind: stats.last_hook_kind,
            last_hook_at: stats.last_hook_at,
        },
        slots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert_enum_round_trips;
    use boss_protocol::{
        ExecutionExperiments, ExecutionStatus, ExperimentFamily, ExperimentLaunch, FamilyEnrolmentStatus,
        FamilyExperiment,
    };

    #[test]
    fn inspection_enums_round_trip_and_reject_unspecified() {
        assert_enum_round_trips(worker_activity_from_proto, worker_activity_to_proto);
        assert_enum_round_trips(tmux_adoption_state_from_proto, tmux_adoption_state_to_proto);
        assert_enum_round_trips(launch_prompt_state_from_proto, launch_prompt_state_to_proto);
        assert_enum_round_trips(probe_delivery_state_from_proto, probe_delivery_state_to_proto);
        assert_enum_round_trips(probe_resume_evidence_from_proto, probe_resume_evidence_to_proto);
    }

    #[test]
    fn live_worker_state_round_trips_all_fields() {
        let mut arms = BTreeMap::new();
        arms.insert("exp_a".to_owned(), "treatment".to_owned());
        let mut applications = BTreeMap::new();
        applications.insert(
            "exp_a".to_owned(),
            ExperimentApplication {
                applied: true,
                reason: None,
                channel: Some("instructions".to_owned()),
            },
        );
        let mut family_experiments = BTreeMap::new();
        family_experiments.insert(
            "exp_a".to_owned(),
            FamilyExperiment {
                status: FamilyEnrolmentStatus::Enrolled,
                counted_arm: Some("treatment".to_owned()),
            },
        );
        let original = LiveWorkerState {
            experiments: ExecutionExperiments {
                arms: Some(arms.clone()),
                launch: Some(ExperimentLaunch {
                    launch_id: 9,
                    applications,
                }),
                family: Some(ExperimentFamily {
                    root_id: "task_root".to_owned(),
                    report_eligible: true,
                    first_execution_id: Some("exec_0".to_owned()),
                    first_launch_arms: Some(arms),
                    experiments: family_experiments,
                    unlisted_status: FamilyEnrolmentStatus::NotEnrolled,
                }),
            },
            slot_id: 4,
            name: "Data".to_owned(),
            run_id: "exec_1".to_owned(),
            model: "claude-opus-4-7".to_owned(),
            observed_model: Some("claude-opus-4-7".to_owned()),
            driver: Some("claude".to_owned()),
            shell_pid: 4242,
            last_event_at: Some("2027-01-01T00:00:00Z".to_owned()),
            current_tool: Some("Bash".to_owned()),
            last_tool_ended_at: Some("2026-12-31T23:59:59Z".to_owned()),
            activity: WorkerActivity::WaitingOnWork,
            live_status: Some("running tests".to_owned()),
            live_status_at: Some("2027-01-01T00:00:01Z".to_owned()),
            recovery_status: Some("recovering".to_owned()),
            recovery_resume_at: Some(1800000000),
            hung_since: Some("2027-01-01T00:00:02Z".to_owned()),
            work_item_id: Some("task_1".to_owned()),
            work_item_name: Some("Inspect".to_owned()),
            work_item_short_id: Some(12),
            owning_work_item_id: Some("task_0".to_owned()),
            owning_work_item_title: Some("Root".to_owned()),
            product_id: Some("prod_1".to_owned()),
            product_name: Some("Boss".to_owned()),
            pr_url: Some("https://github.com/spinyfin/mono/pull/1".to_owned()),
            execution_id: Some("exec_1".to_owned()),
            pool: Some("main".to_owned()),
            kind: Some("task_implementation".to_owned()),
            held: true,
            wait_reason: Some("ci".to_owned()),
            wait_expires_at: Some("2027-01-01T01:00:00Z".to_owned()),
            tmux_hosted: Some(true),
            conversation_feed: true,
            agent_type: Some("coding".to_owned()),
            review_stage: Some("reviewers".to_owned()),
            project_id: Some("proj_1".to_owned()),
            project_name: Some("Client API".to_owned()),
            host_id: Some("local".to_owned()),
            started_at: Some("2026-12-31T23:50:00Z".to_owned()),
            viewer_attach_error: Some("attach timed out".to_owned()),
        };
        let encoded = live_worker_state_to_proto(&original);
        assert_eq!(live_worker_state_from_proto(encoded).unwrap(), original);

        let mut bad_slot = live_worker_state_to_proto(&original);
        bad_slot.slot_id = 256;
        assert!(matches!(
            live_worker_state_from_proto(bad_slot),
            Err(ConvertError::OutOfRange {
                field: "live_worker_state.slot_id",
                value: 256
            })
        ));
    }

    #[test]
    fn hosted_pane_and_tmux_status_round_trip() {
        for state in [
            HostedPaneState::Live,
            HostedPaneState::LiveProcessNoRegistry {
                evidence: "pid 123".to_owned(),
            },
            HostedPaneState::DurableOccupantNoRegistry {
                status: "running".to_owned(),
            },
            HostedPaneState::OccupancyInconclusive {
                evidence: "token mismatch".to_owned(),
            },
            HostedPaneState::Husk,
        ] {
            let pane = HostedPaneStatus {
                slot_id: 2,
                run_id: "exec_2".to_owned(),
                crew_name: "Riker".to_owned(),
                summary: Some("working".to_owned()),
                task_title: Some("Title".to_owned()),
                state,
            };
            assert_eq!(
                hosted_pane_status_from_proto(hosted_pane_status_to_proto(&pane)).unwrap(),
                pane
            );
        }
        let missing = proto::HostedPaneStatus {
            slot_id: 1,
            run_id: "exec_1".to_owned(),
            crew_name: "Data".to_owned(),
            summary: None,
            task_title: None,
            state: None,
        };
        assert_eq!(
            hosted_pane_status_from_proto(missing).unwrap_err(),
            ConvertError::MissingField("hosted_pane_status.state")
        );

        let tmux = TmuxWorkerStatus {
            execution_id: "exec_2".to_owned(),
            session_name: Some("boss-exec_2".to_owned()),
            adoption_state: TmuxAdoptionState::Adopted,
            pane_dead: Some(false),
            last_output_at: Some("2027-01-01T00:00:00Z".to_owned()),
            attach_command: Some("tmux -L boss attach -t boss-exec_2".to_owned()),
        };
        assert_eq!(
            tmux_worker_status_from_proto(tmux_worker_status_to_proto(&tmux)).unwrap(),
            tmux
        );
    }

    #[test]
    fn task_runtime_and_pool_entries_round_trip() {
        let runtime = TaskRuntime {
            work_item_id: "task_1".to_owned(),
            current_run_id: Some("run_1".to_owned()),
            execution_id: Some("exec_1".to_owned()),
            execution_status: Some(ExecutionStatus::WaitingDependency),
            run_status: Some("running".to_owned()),
            dispatch_retry_at: Some("1800000000".to_owned()),
            dispatch_wait_reason: Some("dependency".to_owned()),
            dispatch_wait_label: Some("Waiting on T2".to_owned()),
            dispatch_wait_since: Some("1799999900".to_owned()),
            dispatch_not_before: Some("1800000100".to_owned()),
            queued_display: Some(QueuedDisplay {
                text: "Queued".to_owned(),
                next_up_text: Some("Next".to_owned()),
                tooltip_times: vec![QueuedTooltipTime {
                    epoch: 1800000100,
                    label: "Retry".to_owned(),
                }],
            }),
            dispatch_wait_blocker: Some(Box::new(DispatchWaitBlocker {
                work_item_id: "task_2".to_owned(),
                product_id: "prod_1".to_owned(),
                short_id: Some(2),
                kind: "task".to_owned(),
                title: Some("Prereq".to_owned()),
                pr_url: Some("https://github.com/spinyfin/mono/pull/2".to_owned()),
                pr_label: Some("mono#2".to_owned()),
                state_label: Some("in review".to_owned()),
                next_actor: Some("human".to_owned()),
            })),
            dispatch_failures: vec![DispatchFailureAttempt {
                error_text: "lease failed".to_owned(),
                happened_at: "1799999800".to_owned(),
            }],
            next_actor: Some("human".to_owned()),
            wait_chain: vec![WaitBlockerRef {
                work_item_id: "task_2".to_owned(),
                product_id: "prod_1".to_owned(),
                short_id: Some(2),
                kind: "task".to_owned(),
                title: "Prereq".to_owned(),
                status: "in_review".to_owned(),
                pr_url: Some("https://github.com/spinyfin/mono/pull/2".to_owned()),
                pr_label: Some("mono#2".to_owned()),
                state_label: Some("in review".to_owned()),
                next_actor: Some("human".to_owned()),
            }],
        };
        let decoded = task_runtime_from_proto(task_runtime_to_proto(&runtime)).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&runtime).unwrap()
        );

        let pool = WorkerPoolEntry {
            name: "main".to_owned(),
            capacity: 32,
            idle: 31,
            claims: vec![WorkerPoolClaimEntry {
                worker_id: "worker-1".to_owned(),
                execution_id: "exec_1".to_owned(),
                execution_status: Some("running".to_owned()),
                work_item_id: Some("task_1".to_owned()),
                live: true,
                spilled_from_pool: Some("automation".to_owned()),
            }],
            effective_cap: Some(8),
        };
        assert_eq!(
            worker_pool_entry_from_proto(worker_pool_entry_to_proto(&pool)).unwrap(),
            pool
        );

        let ws = WorkspacePoolEntry {
            workspace_id: "mono-1".to_owned(),
            workspace_path: "/tmp/mono-1".to_owned(),
            state: "leased".to_owned(),
            lease_id: Some("lease_1".to_owned()),
            holder: Some("boss".to_owned()),
            task: Some("Inspect".to_owned()),
            leased_at_epoch_s: Some(100),
            lease_expires_at_epoch_s: Some(200),
            execution_id: Some("exec_1".to_owned()),
        };
        assert_eq!(workspace_pool_entry_from_proto(workspace_pool_entry_to_proto(&ws)), ws);
    }

    #[test]
    fn launch_prompt_summary_preserves_absent_vs_empty_lists() {
        let absent = LaunchPromptSummary {
            launch_id: 1,
            driver: "codex".to_owned(),
            model: "gpt-5".to_owned(),
            transport: "tui".to_owned(),
            created_at: "2027-01-01T00:00:00Z".to_owned(),
            prompt_bytes: 120,
            arms: None,
            applications: BTreeMap::new(),
            instruction_payload: None,
            instruction_payloads: None,
            experiment_directives: None,
            launch_options: None,
        };
        assert_eq!(
            launch_prompt_summary_from_proto(launch_prompt_summary_to_proto(&absent)),
            absent
        );

        let mut empty = absent.clone();
        empty.arms = Some(BTreeMap::new());
        empty.instruction_payloads = Some(Vec::new());
        empty.experiment_directives = Some(Vec::new());
        empty.launch_options = Some(LaunchOptionsSummary::default());
        assert_eq!(
            launch_prompt_summary_from_proto(launch_prompt_summary_to_proto(&empty)),
            empty
        );

        let mut full = absent;
        full.instruction_payload = Some("legacy".to_owned());
        full.instruction_payloads = Some(vec![LaunchInstructionPayload {
            channel: "--rules".to_owned(),
            payload: "keep it concise".to_owned(),
        }]);
        full.experiment_directives = Some(vec![LaunchExperimentDirective {
            experiment: "terse".to_owned(),
            version: Some("v2".to_owned()),
            directive: "be brief".to_owned(),
            channel: "prompt".to_owned(),
        }]);
        full.launch_options = Some(LaunchOptionsSummary {
            lean_environment: true,
            codex_background_terminal_timeout_ms: Some(30_000),
            skip_prepush_checkleft_gate: true,
        });
        assert_eq!(
            launch_prompt_summary_from_proto(launch_prompt_summary_to_proto(&full)),
            full
        );
    }

    #[test]
    fn live_status_debug_report_round_trips_and_rejects_missing_stats() {
        let report = LiveStatusDebugReport {
            engine_version: "1.0.0".to_owned(),
            engine_build_sha: "abc123".to_owned(),
            engine_build_dirty: true,
            engine_build_time: "2027-01-01T00:00:00Z".to_owned(),
            engine_binary_fingerprint: "deadbeef".to_owned(),
            engine_process_started_at: "2027-01-01T00:00:01Z".to_owned(),
            anthropic_api_key_present: true,
            tracked_slot_count: 1,
            disabled_slot_count: 0,
            review_guide_reenqueue: Some(ReviewGuideReenqueueSummary {
                build: "1.0.0".to_owned(),
                count: 1,
                pr_urls: vec!["https://github.com/spinyfin/mono/pull/1".to_owned()],
            }),
            dispatcher_stats: DispatcherStatsReport {
                hook_events_total: 10,
                hook_events_dropped_missing_run_id: 1,
                hook_events_with_transcript_path_in_payload: 6,
                hook_events_without_transcript_path_in_payload: 3,
                transcript_path_persist_updated: 1,
                transcript_path_persist_noop: 5,
                transcript_path_persist_row_missing: 2,
                transcript_path_persist_err: 0,
                transcript_path_persist_from_cache: 1,
                last_hook_run_id: Some("run_1".to_owned()),
                last_hook_kind: Some("post_tool_use".to_owned()),
                last_hook_at: Some("2027-01-01T00:00:02Z".to_owned()),
            },
            slots: vec![LiveStatusSlotDebug {
                slot_id: 1,
                task_running: true,
                disabled: false,
                last_trigger_kind: Some("stop".to_owned()),
                last_trigger_at: Some("2027-01-01T00:00:02Z".to_owned()),
                last_real_trigger_kind: Some("stop".to_owned()),
                last_real_trigger_at: Some("2027-01-01T00:00:02Z".to_owned()),
                last_synthetic_trigger_at: None,
                last_outcome_tag: Some("success".to_owned()),
                last_outcome_detail: Some("running tests".to_owned()),
                last_outcome_at: Some("2027-01-01T00:00:03Z".to_owned()),
                last_success_at: Some("2027-01-01T00:00:03Z".to_owned()),
                last_success_text: Some("running tests".to_owned()),
                transcript_path: Some("/tmp/t.jsonl".to_owned()),
                last_redacted_bytes: Some(512),
            }],
        };
        assert_eq!(
            live_status_debug_report_from_proto(live_status_debug_report_to_proto(&report)).unwrap(),
            report
        );

        let mut missing_stats = live_status_debug_report_to_proto(&report);
        missing_stats.dispatcher_stats = None;
        assert_eq!(
            live_status_debug_report_from_proto(missing_stats).unwrap_err(),
            ConvertError::MissingField("live_status_debug_report.dispatcher_stats")
        );
    }
}
