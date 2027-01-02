//! The remaining board-facing values carried on a task.

use boss_protocol::{
    AiReviewBadge, AiReviewLastReview, AiReviewSeverityCounts, AutoStopNotice, BlockedSignal, CiFailureClassification,
    DesignPlanMergeSignoff, DesignPlanMergeSignoffState, FileCountAllowance, NonBlockingFindingDestination,
    NonBlockingFindingRouteAction, NonBlockingReviewRoutingSummary, ReasoningMode, ReviewSection, StatusReasonSummary,
    TaskCiCheck, TaskCiOverallState, TaskCiState, TaskStatus, WaitBlockerRef, WorkItemExternalRef,
};
use boss_protocol_client_operator::v1 as proto;

use super::json_from_proto;
use crate::{ConvertError, task_kind_from_proto, task_kind_to_proto, u64_to_usize};

pub(super) fn blocked_signal_to_proto(value: BlockedSignal) -> proto::WorkRecordBlockedSignal {
    let BlockedSignal {
        work_item_id,
        created_at,
        reason,
        attempt_id,
        cleared_at,
    } = value;
    proto::WorkRecordBlockedSignal {
        work_item_id,
        created_at,
        reason,
        attempt_id,
        cleared_at,
    }
}

pub(super) fn blocked_signal_from_proto(value: proto::WorkRecordBlockedSignal) -> Result<BlockedSignal, ConvertError> {
    let proto::WorkRecordBlockedSignal {
        work_item_id,
        created_at,
        reason,
        attempt_id,
        cleared_at,
    } = value;
    Ok(BlockedSignal {
        work_item_id,
        created_at,
        reason,
        attempt_id,
        cleared_at,
    })
}

pub(super) fn status_reason_summary_to_proto(value: StatusReasonSummary) -> proto::WorkRecordStatusReasonSummary {
    let StatusReasonSummary {
        tone,
        summary,
        next_step,
        detail,
        blockers,
        wait_chain,
        next_actor,
        reason_unknown,
        dispatch_wait_reason,
        link_url,
        link_label,
    } = value;
    proto::WorkRecordStatusReasonSummary {
        tone,
        summary,
        next_step,
        detail,
        blockers: blockers.into_iter().map(wait_blocker_ref_to_proto).collect(),
        wait_chain: wait_chain.into_iter().map(wait_blocker_ref_to_proto).collect(),
        next_actor,
        reason_unknown,
        dispatch_wait_reason,
        link_url,
        link_label,
    }
}

pub(super) fn status_reason_summary_from_proto(
    value: proto::WorkRecordStatusReasonSummary,
) -> Result<StatusReasonSummary, ConvertError> {
    let proto::WorkRecordStatusReasonSummary {
        tone,
        summary,
        next_step,
        detail,
        blockers,
        wait_chain,
        next_actor,
        reason_unknown,
        dispatch_wait_reason,
        link_url,
        link_label,
    } = value;
    Ok(StatusReasonSummary {
        tone,
        summary,
        next_step,
        detail,
        blockers: blockers
            .into_iter()
            .map(wait_blocker_ref_from_proto)
            .collect::<Result<_, _>>()?,
        wait_chain: wait_chain
            .into_iter()
            .map(wait_blocker_ref_from_proto)
            .collect::<Result<_, _>>()?,
        next_actor,
        reason_unknown,
        dispatch_wait_reason,
        link_url,
        link_label,
    })
}

pub(super) fn wait_blocker_ref_to_proto(value: WaitBlockerRef) -> proto::WorkRecordWaitBlockerRef {
    let WaitBlockerRef {
        work_item_id,
        product_id,
        short_id,
        kind,
        title,
        status,
        pr_url,
        pr_label,
        state_label,
        next_actor,
    } = value;
    proto::WorkRecordWaitBlockerRef {
        work_item_id,
        product_id,
        short_id,
        kind,
        title,
        status,
        pr_url,
        pr_label,
        state_label,
        next_actor,
    }
}

pub(super) fn wait_blocker_ref_from_proto(
    value: proto::WorkRecordWaitBlockerRef,
) -> Result<WaitBlockerRef, ConvertError> {
    let proto::WorkRecordWaitBlockerRef {
        work_item_id,
        product_id,
        short_id,
        kind,
        title,
        status,
        pr_url,
        pr_label,
        state_label,
        next_actor,
    } = value;
    Ok(WaitBlockerRef {
        work_item_id,
        product_id,
        short_id,
        kind,
        title,
        status,
        pr_url,
        pr_label,
        state_label,
        next_actor,
    })
}

proto_enum!(
    task_status_to_proto,
    task_status_from_proto,
    TaskStatus,
    WorkRecordTaskStatus,
    [Todo, Active, Blocked, InReview, Done, Archived]
);

pub(super) fn work_item_external_ref_to_proto(value: WorkItemExternalRef) -> proto::WorkRecordWorkItemExternalRef {
    let WorkItemExternalRef {
        canonical_id,
        kind,
        raw,
        web_url,
        synced_at,
        unbound_at,
    } = value;
    proto::WorkRecordWorkItemExternalRef {
        canonical_id,
        kind,
        raw_json: raw.to_string(),
        web_url,
        synced_at,
        unbound_at,
    }
}

pub(super) fn work_item_external_ref_from_proto(
    value: proto::WorkRecordWorkItemExternalRef,
) -> Result<WorkItemExternalRef, ConvertError> {
    let proto::WorkRecordWorkItemExternalRef {
        canonical_id,
        kind,
        raw_json,
        web_url,
        synced_at,
        unbound_at,
    } = value;
    Ok(WorkItemExternalRef {
        canonical_id,
        kind,
        raw: json_from_proto("raw_json", &raw_json)?,
        web_url,
        synced_at,
        unbound_at,
    })
}

pub(super) fn auto_stop_notice_to_proto(value: AutoStopNotice) -> proto::WorkRecordAutoStopNotice {
    let AutoStopNotice {
        audit_id,
        reason_code,
        detail,
        changed_at,
        autostart_disabled,
        execution_abandoned,
    } = value;
    proto::WorkRecordAutoStopNotice {
        audit_id,
        reason_code,
        detail,
        changed_at,
        autostart_disabled,
        execution_abandoned,
    }
}

pub(super) fn auto_stop_notice_from_proto(
    value: proto::WorkRecordAutoStopNotice,
) -> Result<AutoStopNotice, ConvertError> {
    let proto::WorkRecordAutoStopNotice {
        audit_id,
        reason_code,
        detail,
        changed_at,
        autostart_disabled,
        execution_abandoned,
    } = value;
    Ok(AutoStopNotice {
        audit_id,
        reason_code,
        detail,
        changed_at,
        autostart_disabled,
        execution_abandoned,
    })
}

proto_enum!(
    reasoning_mode_to_proto,
    reasoning_mode_from_proto,
    ReasoningMode,
    WorkRecordReasoningMode,
    [Standard, Investigation]
);

pub(super) fn ai_review_badge_to_proto(value: AiReviewBadge) -> proto::WorkRecordAiReviewBadge {
    let AiReviewBadge {
        label,
        system_image,
        tooltip,
        last_review,
        tooltip_after_review,
        findings_markdown,
        finding_count,
        findings_revision_title,
        findings_revision_status,
        severity_counts,
        skip_gate_outcome,
        non_blocking_routing,
    } = value;
    proto::WorkRecordAiReviewBadge {
        label,
        system_image,
        tooltip,
        last_review: last_review.map(ai_review_last_review_to_proto),
        tooltip_after_review,
        findings_markdown,
        finding_count,
        findings_revision_title,
        findings_revision_status,
        severity_counts: severity_counts.map(ai_review_severity_counts_to_proto),
        skip_gate_outcome,
        non_blocking_routing: non_blocking_routing.map(non_blocking_review_routing_summary_to_proto),
    }
}

pub(super) fn ai_review_badge_from_proto(value: proto::WorkRecordAiReviewBadge) -> Result<AiReviewBadge, ConvertError> {
    let proto::WorkRecordAiReviewBadge {
        label,
        system_image,
        tooltip,
        last_review,
        tooltip_after_review,
        findings_markdown,
        finding_count,
        findings_revision_title,
        findings_revision_status,
        severity_counts,
        skip_gate_outcome,
        non_blocking_routing,
    } = value;
    Ok(AiReviewBadge {
        label,
        system_image,
        tooltip,
        last_review: last_review.map(ai_review_last_review_from_proto).transpose()?,
        tooltip_after_review,
        findings_markdown,
        finding_count,
        findings_revision_title,
        findings_revision_status,
        severity_counts: severity_counts.map(ai_review_severity_counts_from_proto).transpose()?,
        skip_gate_outcome,
        non_blocking_routing: non_blocking_routing
            .map(non_blocking_review_routing_summary_from_proto)
            .transpose()?,
    })
}

pub(super) fn ai_review_last_review_to_proto(value: AiReviewLastReview) -> proto::WorkRecordAiReviewLastReview {
    let AiReviewLastReview {
        reviewed_sha,
        reviewed_at,
        finding_count,
        completed_clean,
    } = value;
    proto::WorkRecordAiReviewLastReview {
        reviewed_sha,
        reviewed_at,
        finding_count,
        completed_clean,
    }
}

pub(super) fn ai_review_last_review_from_proto(
    value: proto::WorkRecordAiReviewLastReview,
) -> Result<AiReviewLastReview, ConvertError> {
    let proto::WorkRecordAiReviewLastReview {
        reviewed_sha,
        reviewed_at,
        finding_count,
        completed_clean,
    } = value;
    Ok(AiReviewLastReview {
        reviewed_sha,
        reviewed_at,
        finding_count,
        completed_clean,
    })
}

pub(super) fn ai_review_severity_counts_to_proto(
    value: AiReviewSeverityCounts,
) -> proto::WorkRecordAiReviewSeverityCounts {
    let AiReviewSeverityCounts {
        critical,
        high,
        medium,
        low,
    } = value;
    proto::WorkRecordAiReviewSeverityCounts {
        critical,
        high,
        medium,
        low,
    }
}

pub(super) fn ai_review_severity_counts_from_proto(
    value: proto::WorkRecordAiReviewSeverityCounts,
) -> Result<AiReviewSeverityCounts, ConvertError> {
    let proto::WorkRecordAiReviewSeverityCounts {
        critical,
        high,
        medium,
        low,
    } = value;
    Ok(AiReviewSeverityCounts {
        critical,
        high,
        medium,
        low,
    })
}

pub(super) fn non_blocking_review_routing_summary_to_proto(
    value: NonBlockingReviewRoutingSummary,
) -> proto::WorkRecordNonBlockingReviewRoutingSummary {
    let NonBlockingReviewRoutingSummary {
        verdict_id,
        destinations,
        head_sha,
        remaining_count,
        routed_count,
        total_count,
    } = value;
    proto::WorkRecordNonBlockingReviewRoutingSummary {
        verdict_id,
        destinations: destinations
            .into_iter()
            .map(non_blocking_finding_destination_to_proto)
            .collect(),
        head_sha,
        remaining_count,
        routed_count,
        total_count,
    }
}

pub(super) fn non_blocking_review_routing_summary_from_proto(
    value: proto::WorkRecordNonBlockingReviewRoutingSummary,
) -> Result<NonBlockingReviewRoutingSummary, ConvertError> {
    let proto::WorkRecordNonBlockingReviewRoutingSummary {
        verdict_id,
        destinations,
        head_sha,
        remaining_count,
        routed_count,
        total_count,
    } = value;
    Ok(NonBlockingReviewRoutingSummary {
        verdict_id,
        destinations: destinations
            .into_iter()
            .map(non_blocking_finding_destination_from_proto)
            .collect::<Result<_, _>>()?,
        head_sha,
        remaining_count,
        routed_count,
        total_count,
    })
}

pub(super) fn non_blocking_finding_destination_to_proto(
    value: NonBlockingFindingDestination,
) -> proto::WorkRecordNonBlockingFindingDestination {
    let NonBlockingFindingDestination {
        work_item_id,
        action,
        created,
        finding_ids,
        kind,
        status,
        title,
    } = value;
    proto::WorkRecordNonBlockingFindingDestination {
        work_item_id,
        action: non_blocking_finding_route_action_to_proto(action) as i32,
        created,
        finding_ids,
        kind: task_kind_to_proto(&kind) as i32,
        status: task_status_to_proto(status) as i32,
        title,
    }
}

pub(super) fn non_blocking_finding_destination_from_proto(
    value: proto::WorkRecordNonBlockingFindingDestination,
) -> Result<NonBlockingFindingDestination, ConvertError> {
    let proto::WorkRecordNonBlockingFindingDestination {
        work_item_id,
        action,
        created,
        finding_ids,
        kind,
        status,
        title,
    } = value;
    Ok(NonBlockingFindingDestination {
        work_item_id,
        action: non_blocking_finding_route_action_from_proto(action)?,
        created,
        finding_ids,
        kind: task_kind_from_proto(kind)?,
        status: task_status_from_proto(status)?,
        title,
    })
}

proto_enum!(
    non_blocking_finding_route_action_to_proto,
    non_blocking_finding_route_action_from_proto,
    NonBlockingFindingRouteAction,
    WorkRecordNonBlockingFindingRouteAction,
    [FixInPr, FollowUpAfterMerge]
);

proto_enum!(
    review_section_to_proto,
    review_section_from_proto,
    ReviewSection,
    WorkRecordReviewSection,
    [NeedsAttention, Ready, InRevision, AiReview, Pending, Blocked]
);

pub(super) fn ci_failure_classification_to_proto(
    value: CiFailureClassification,
) -> proto::WorkRecordCiFailureClassification {
    let CiFailureClassification {
        id,
        work_item_id,
        pr_url,
        head_sha,
        check_name,
        build_id,
        job_id,
        host,
        verdict,
        decision,
        matched_signature,
        signal_label,
        log_excerpt,
        retry_job_id,
        retry_source_job_id,
        prior_host,
        retry_host,
        same_host_retry,
        refunded_attempt_id,
        display_summary,
        created_at,
    } = value;
    proto::WorkRecordCiFailureClassification {
        id,
        work_item_id,
        pr_url,
        head_sha,
        check_name,
        build_id,
        job_id,
        host,
        verdict,
        decision,
        matched_signature,
        signal_label,
        log_excerpt,
        retry_job_id,
        retry_source_job_id,
        prior_host,
        retry_host,
        same_host_retry,
        refunded_attempt_id,
        display_summary,
        created_at,
    }
}

pub(super) fn ci_failure_classification_from_proto(
    value: proto::WorkRecordCiFailureClassification,
) -> Result<CiFailureClassification, ConvertError> {
    let proto::WorkRecordCiFailureClassification {
        id,
        work_item_id,
        pr_url,
        head_sha,
        check_name,
        build_id,
        job_id,
        host,
        verdict,
        decision,
        matched_signature,
        signal_label,
        log_excerpt,
        retry_job_id,
        retry_source_job_id,
        prior_host,
        retry_host,
        same_host_retry,
        refunded_attempt_id,
        display_summary,
        created_at,
    } = value;
    Ok(CiFailureClassification {
        id,
        work_item_id,
        pr_url,
        head_sha,
        check_name,
        build_id,
        job_id,
        host,
        verdict,
        decision,
        matched_signature,
        signal_label,
        log_excerpt,
        retry_job_id,
        retry_source_job_id,
        prior_host,
        retry_host,
        same_host_retry,
        refunded_attempt_id,
        display_summary,
        created_at,
    })
}

pub(super) fn task_ci_state_to_proto(value: TaskCiState) -> proto::WorkRecordTaskCiState {
    let TaskCiState {
        state,
        checks,
        head_sha,
        observed_at,
    } = value;
    proto::WorkRecordTaskCiState {
        state: task_ci_overall_state_to_proto(state) as i32,
        checks: checks.into_iter().map(task_ci_check_to_proto).collect(),
        head_sha,
        observed_at,
    }
}

pub(super) fn task_ci_state_from_proto(value: proto::WorkRecordTaskCiState) -> Result<TaskCiState, ConvertError> {
    let proto::WorkRecordTaskCiState {
        state,
        checks,
        head_sha,
        observed_at,
    } = value;
    Ok(TaskCiState {
        state: task_ci_overall_state_from_proto(state)?,
        checks: checks
            .into_iter()
            .map(task_ci_check_from_proto)
            .collect::<Result<_, _>>()?,
        head_sha,
        observed_at,
    })
}

proto_enum!(
    task_ci_overall_state_to_proto,
    task_ci_overall_state_from_proto,
    TaskCiOverallState,
    WorkRecordTaskCiOverallState,
    [Pending, Passing, Failing, Unknown]
);

pub(super) fn task_ci_check_to_proto(value: TaskCiCheck) -> proto::WorkRecordTaskCiCheck {
    let TaskCiCheck {
        name,
        status,
        conclusion,
        required,
        target_url,
        surface,
    } = value;
    proto::WorkRecordTaskCiCheck {
        name,
        status,
        conclusion,
        required,
        target_url,
        surface,
    }
}

pub(super) fn task_ci_check_from_proto(value: proto::WorkRecordTaskCiCheck) -> Result<TaskCiCheck, ConvertError> {
    let proto::WorkRecordTaskCiCheck {
        name,
        status,
        conclusion,
        required,
        target_url,
        surface,
    } = value;
    Ok(TaskCiCheck {
        name,
        status,
        conclusion,
        required,
        target_url,
        surface,
    })
}

pub(super) fn file_count_allowance_to_proto(value: FileCountAllowance) -> proto::WorkRecordFileCountAllowance {
    let FileCountAllowance {
        files,
        limit,
        execution_id,
        recorded_at,
        summary,
    } = value;
    proto::WorkRecordFileCountAllowance {
        files,
        limit,
        execution_id,
        recorded_at,
        summary,
    }
}

pub(super) fn file_count_allowance_from_proto(
    value: proto::WorkRecordFileCountAllowance,
) -> Result<FileCountAllowance, ConvertError> {
    let proto::WorkRecordFileCountAllowance {
        files,
        limit,
        execution_id,
        recorded_at,
        summary,
    } = value;
    Ok(FileCountAllowance {
        files,
        limit,
        execution_id,
        recorded_at,
        summary,
    })
}

pub(super) fn design_plan_merge_signoff_to_proto(
    value: DesignPlanMergeSignoff,
) -> proto::WorkRecordDesignPlanMergeSignoff {
    let DesignPlanMergeSignoff {
        state,
        proposal_id,
        reviewed_pr_url,
        reviewed_pr_head_sha,
        current_pr_head_sha,
        in_scope_entry_count,
        deferred_entry_count,
        estimated_changed_files,
        estimated_changed_lines,
        size_signoff_required,
        size_note,
        size_summary,
        scope_decisions,
        approval_statement,
        blocks_merge,
        merge_blocked_reason,
    } = value;
    proto::WorkRecordDesignPlanMergeSignoff {
        state: design_plan_merge_signoff_state_to_proto(state) as i32,
        proposal_id,
        reviewed_pr_url,
        reviewed_pr_head_sha,
        current_pr_head_sha,
        in_scope_entry_count: in_scope_entry_count as u64,
        deferred_entry_count: deferred_entry_count as u64,
        estimated_changed_files: estimated_changed_files as u64,
        estimated_changed_lines: estimated_changed_lines as u64,
        size_signoff_required,
        size_note,
        size_summary,
        scope_decisions,
        approval_statement,
        blocks_merge,
        merge_blocked_reason,
    }
}

pub(super) fn design_plan_merge_signoff_from_proto(
    value: proto::WorkRecordDesignPlanMergeSignoff,
) -> Result<DesignPlanMergeSignoff, ConvertError> {
    let proto::WorkRecordDesignPlanMergeSignoff {
        state,
        proposal_id,
        reviewed_pr_url,
        reviewed_pr_head_sha,
        current_pr_head_sha,
        in_scope_entry_count,
        deferred_entry_count,
        estimated_changed_files,
        estimated_changed_lines,
        size_signoff_required,
        size_note,
        size_summary,
        scope_decisions,
        approval_statement,
        blocks_merge,
        merge_blocked_reason,
    } = value;
    Ok(DesignPlanMergeSignoff {
        state: design_plan_merge_signoff_state_from_proto(state)?,
        proposal_id,
        reviewed_pr_url,
        reviewed_pr_head_sha,
        current_pr_head_sha,
        in_scope_entry_count: u64_to_usize("in_scope_entry_count", in_scope_entry_count)?,
        deferred_entry_count: u64_to_usize("deferred_entry_count", deferred_entry_count)?,
        estimated_changed_files: u64_to_usize("estimated_changed_files", estimated_changed_files)?,
        estimated_changed_lines: u64_to_usize("estimated_changed_lines", estimated_changed_lines)?,
        size_signoff_required,
        size_note,
        size_summary,
        scope_decisions,
        approval_statement,
        blocks_merge,
        merge_blocked_reason,
    })
}

proto_enum!(
    design_plan_merge_signoff_state_to_proto,
    design_plan_merge_signoff_state_from_proto,
    DesignPlanMergeSignoffState,
    WorkRecordDesignPlanMergeSignoffState,
    [PendingMerge, MergeRequested, StaleHead, Approved]
);
