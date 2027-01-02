//! Merge-request state carried on a task.

use boss_protocol::{
    MergeBlockingState, MergeHeadBounce, MergeHeadBounceReason, MergeIntent, MergePopoverStage, MergePopoverStatus,
    MergeRepairComparison, MergeRepairFileComparison, MergeRepairReview, MergeRepairReviewItem, MergeRequestEndReason,
    MergeRequestEnded,
};
use boss_protocol_client_operator::v1 as proto;

use super::board::{wait_blocker_ref_from_proto, wait_blocker_ref_to_proto};
use crate::ConvertError;

pub(super) fn merge_intent_to_proto(value: MergeIntent) -> proto::WorkRecordMergeIntent {
    let MergeIntent {
        id,
        work_item_id,
        pr_url,
        status,
        approved_head_sha,
        decided_head_sha,
        reason,
        detail,
        head_bounce,
        retry_at,
        stale_head_sha,
        automatic_merges,
        requested_at,
        ended_at,
    } = value;
    proto::WorkRecordMergeIntent {
        id,
        work_item_id,
        pr_url,
        status,
        approved_head_sha,
        decided_head_sha,
        reason,
        detail,
        head_bounce: head_bounce.map(merge_head_bounce_to_proto),
        retry_at,
        stale_head_sha,
        automatic_merges,
        requested_at,
        ended_at,
    }
}

pub(super) fn merge_intent_from_proto(value: proto::WorkRecordMergeIntent) -> Result<MergeIntent, ConvertError> {
    let proto::WorkRecordMergeIntent {
        id,
        work_item_id,
        pr_url,
        status,
        approved_head_sha,
        decided_head_sha,
        reason,
        detail,
        head_bounce,
        retry_at,
        stale_head_sha,
        automatic_merges,
        requested_at,
        ended_at,
    } = value;
    Ok(MergeIntent {
        id,
        work_item_id,
        pr_url,
        status,
        approved_head_sha,
        decided_head_sha,
        reason,
        detail,
        head_bounce: head_bounce.map(merge_head_bounce_from_proto).transpose()?,
        retry_at,
        stale_head_sha,
        automatic_merges,
        requested_at,
        ended_at,
    })
}

pub(super) fn merge_head_bounce_to_proto(value: MergeHeadBounce) -> proto::WorkRecordMergeHeadBounce {
    let MergeHeadBounce {
        approved_head,
        current_head,
        reason,
    } = value;
    proto::WorkRecordMergeHeadBounce {
        approved_head,
        current_head,
        reason: merge_head_bounce_reason_to_proto(reason) as i32,
    }
}

pub(super) fn merge_head_bounce_from_proto(
    value: proto::WorkRecordMergeHeadBounce,
) -> Result<MergeHeadBounce, ConvertError> {
    let proto::WorkRecordMergeHeadBounce {
        approved_head,
        current_head,
        reason,
    } = value;
    Ok(MergeHeadBounce {
        approved_head,
        current_head,
        reason: merge_head_bounce_reason_from_proto(reason)?,
    })
}

proto_enum!(
    merge_head_bounce_reason_to_proto,
    merge_head_bounce_reason_from_proto,
    MergeHeadBounceReason,
    WorkRecordMergeHeadBounceReason,
    [
        ReviewedCommitsRewritten,
        CommitsAppended,
        AutomaticFixesChangedReviewedHead,
        HumanOrUnknownChanges
    ]
);

pub(super) fn merge_blocking_state_to_proto(value: MergeBlockingState) -> proto::WorkRecordMergeBlockingState {
    let MergeBlockingState {
        kind,
        badge_label,
        status_line,
        tooltip,
        next_actor,
        next_step,
        popover_title,
        conflict_fix_failed,
        active_revision_id,
    } = value;
    proto::WorkRecordMergeBlockingState {
        kind,
        badge_label,
        status_line,
        tooltip,
        next_actor,
        next_step,
        popover_title,
        conflict_fix_failed,
        active_revision_id,
    }
}

pub(super) fn merge_blocking_state_from_proto(
    value: proto::WorkRecordMergeBlockingState,
) -> Result<MergeBlockingState, ConvertError> {
    let proto::WorkRecordMergeBlockingState {
        kind,
        badge_label,
        status_line,
        tooltip,
        next_actor,
        next_step,
        popover_title,
        conflict_fix_failed,
        active_revision_id,
    } = value;
    Ok(MergeBlockingState {
        kind,
        badge_label,
        status_line,
        tooltip,
        next_actor,
        next_step,
        popover_title,
        conflict_fix_failed,
        active_revision_id,
    })
}

pub(super) fn merge_popover_status_to_proto(value: MergePopoverStatus) -> proto::WorkRecordMergePopoverStatus {
    let MergePopoverStatus {
        stage,
        ended_request,
        request_merge,
        repair_review,
        summary,
        detail,
        blockers,
        tone,
        next_actor,
        next_step,
        action,
        retry_conflict_fix,
        running_revision_id,
    } = value;
    proto::WorkRecordMergePopoverStatus {
        stage: merge_popover_stage_to_proto(stage) as i32,
        ended_request: ended_request.map(merge_request_ended_to_proto),
        request_merge,
        repair_review: repair_review.map(merge_repair_review_to_proto),
        summary,
        detail,
        blockers: blockers.into_iter().map(wait_blocker_ref_to_proto).collect(),
        tone,
        next_actor,
        next_step,
        action,
        retry_conflict_fix,
        running_revision_id,
    }
}

pub(super) fn merge_popover_status_from_proto(
    value: proto::WorkRecordMergePopoverStatus,
) -> Result<MergePopoverStatus, ConvertError> {
    let proto::WorkRecordMergePopoverStatus {
        stage,
        ended_request,
        request_merge,
        repair_review,
        summary,
        detail,
        blockers,
        tone,
        next_actor,
        next_step,
        action,
        retry_conflict_fix,
        running_revision_id,
    } = value;
    Ok(MergePopoverStatus {
        stage: merge_popover_stage_from_proto(stage)?,
        ended_request: ended_request.map(merge_request_ended_from_proto).transpose()?,
        request_merge,
        repair_review: repair_review.map(merge_repair_review_from_proto).transpose()?,
        summary,
        detail,
        blockers: blockers
            .into_iter()
            .map(wait_blocker_ref_from_proto)
            .collect::<Result<_, _>>()?,
        tone,
        next_actor,
        next_step,
        action,
        retry_conflict_fix,
        running_revision_id,
    })
}

proto_enum!(
    merge_popover_stage_to_proto,
    merge_popover_stage_from_proto,
    MergePopoverStage,
    WorkRecordMergePopoverStage,
    [
        Unrequested,
        Requested,
        Merged,
        BaseUpdate,
        ConflictResolution,
        CiRepair,
        AiReview,
        Revision,
        GithubRetry,
        Checks,
        InQueue,
        HumanReview,
        Ended
    ]
);

pub(super) fn merge_request_ended_to_proto(value: MergeRequestEnded) -> proto::WorkRecordMergeRequestEnded {
    let MergeRequestEnded {
        reason,
        files,
        approved_head,
        repaired_head,
        detail,
        comparison,
    } = value;
    proto::WorkRecordMergeRequestEnded {
        reason: merge_request_end_reason_to_proto(reason) as i32,
        files,
        approved_head,
        repaired_head,
        detail,
        comparison: comparison.map(merge_repair_comparison_to_proto),
    }
}

pub(super) fn merge_request_ended_from_proto(
    value: proto::WorkRecordMergeRequestEnded,
) -> Result<MergeRequestEnded, ConvertError> {
    let proto::WorkRecordMergeRequestEnded {
        reason,
        files,
        approved_head,
        repaired_head,
        detail,
        comparison,
    } = value;
    Ok(MergeRequestEnded {
        reason: merge_request_end_reason_from_proto(reason)?,
        files,
        approved_head,
        repaired_head,
        detail,
        comparison: comparison.map(merge_repair_comparison_from_proto).transpose()?,
    })
}

proto_enum!(
    merge_request_end_reason_to_proto,
    merge_request_end_reason_from_proto,
    MergeRequestEndReason,
    WorkRecordMergeRequestEndReason,
    [OutsideScope, ReversedOwnerDecision, MissingMainSnapshot]
);

pub(super) fn merge_repair_comparison_to_proto(value: MergeRepairComparison) -> proto::WorkRecordMergeRepairComparison {
    let MergeRepairComparison {
        approved_base,
        repaired_base,
        files,
    } = value;
    proto::WorkRecordMergeRepairComparison {
        approved_base,
        repaired_base,
        files: files.into_iter().map(merge_repair_file_comparison_to_proto).collect(),
    }
}

pub(super) fn merge_repair_comparison_from_proto(
    value: proto::WorkRecordMergeRepairComparison,
) -> Result<MergeRepairComparison, ConvertError> {
    let proto::WorkRecordMergeRepairComparison {
        approved_base,
        repaired_base,
        files,
    } = value;
    Ok(MergeRepairComparison {
        approved_base,
        repaired_base,
        files: files
            .into_iter()
            .map(merge_repair_file_comparison_from_proto)
            .collect::<Result<_, _>>()?,
    })
}

pub(super) fn merge_repair_file_comparison_to_proto(
    value: MergeRepairFileComparison,
) -> proto::WorkRecordMergeRepairFileComparison {
    let MergeRepairFileComparison {
        file,
        approved_patch,
        repaired_patch,
    } = value;
    proto::WorkRecordMergeRepairFileComparison {
        file,
        approved_patch,
        repaired_patch,
    }
}

pub(super) fn merge_repair_file_comparison_from_proto(
    value: proto::WorkRecordMergeRepairFileComparison,
) -> Result<MergeRepairFileComparison, ConvertError> {
    let proto::WorkRecordMergeRepairFileComparison {
        file,
        approved_patch,
        repaired_patch,
    } = value;
    Ok(MergeRepairFileComparison {
        file,
        approved_patch,
        repaired_patch,
    })
}

pub(super) fn merge_repair_review_to_proto(value: MergeRepairReview) -> proto::WorkRecordMergeRepairReview {
    let MergeRepairReview {
        summary,
        primary_concern,
        items,
        detail,
    } = value;
    proto::WorkRecordMergeRepairReview {
        summary,
        primary_concern,
        items: items.into_iter().map(merge_repair_review_item_to_proto).collect(),
        detail,
    }
}

pub(super) fn merge_repair_review_from_proto(
    value: proto::WorkRecordMergeRepairReview,
) -> Result<MergeRepairReview, ConvertError> {
    let proto::WorkRecordMergeRepairReview {
        summary,
        primary_concern,
        items,
        detail,
    } = value;
    Ok(MergeRepairReview {
        summary,
        primary_concern,
        items: items
            .into_iter()
            .map(merge_repair_review_item_from_proto)
            .collect::<Result<_, _>>()?,
        detail,
    })
}

pub(super) fn merge_repair_review_item_to_proto(
    value: MergeRepairReviewItem,
) -> proto::WorkRecordMergeRepairReviewItem {
    let MergeRepairReviewItem { file, description } = value;
    proto::WorkRecordMergeRepairReviewItem { file, description }
}

pub(super) fn merge_repair_review_item_from_proto(
    value: proto::WorkRecordMergeRepairReviewItem,
) -> Result<MergeRepairReviewItem, ConvertError> {
    let proto::WorkRecordMergeRepairReviewItem { file, description } = value;
    Ok(MergeRepairReviewItem { file, description })
}
