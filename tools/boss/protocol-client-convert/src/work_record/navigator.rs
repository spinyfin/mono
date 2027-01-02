//! The navigator projection carried on a task.

use boss_protocol::{
    NavigatorAction, NavigatorActivityKind, NavigatorActivityRef, NavigatorCommand, NavigatorCommandKind,
    NavigatorDetail, NavigatorHumanAction, NavigatorMergeEvidence, NavigatorProjection, NavigatorReason,
    NavigatorRevisionSummary, NavigatorRoot, NavigatorRunbook, NavigatorSection, NavigatorWait,
};
use boss_protocol_client_operator::v1 as proto;

use crate::ConvertError;

pub(super) fn navigator_projection_to_proto(value: NavigatorProjection) -> proto::WorkRecordNavigatorProjection {
    let NavigatorProjection {
        version,
        root_task_id,
        root,
    } = value;
    proto::WorkRecordNavigatorProjection {
        version,
        root_task_id,
        root: root.map(navigator_root_to_proto),
    }
}

pub(super) fn navigator_projection_from_proto(
    value: proto::WorkRecordNavigatorProjection,
) -> Result<NavigatorProjection, ConvertError> {
    let proto::WorkRecordNavigatorProjection {
        version,
        root_task_id,
        root,
    } = value;
    Ok(NavigatorProjection {
        version,
        root_task_id,
        root: root.map(navigator_root_from_proto).transpose()?,
    })
}

pub(super) fn navigator_root_to_proto(value: NavigatorRoot) -> proto::WorkRecordNavigatorRoot {
    let NavigatorRoot {
        runbook,
        actions,
        activities,
        commands,
        default_detail,
        reason,
        reason_label,
        revisions,
        section,
        sort_key,
        merge_evidence,
    } = value;
    proto::WorkRecordNavigatorRoot {
        runbook: runbook.map(navigator_runbook_to_proto),
        actions: actions.into_iter().map(navigator_action_to_proto).collect(),
        activities: activities.into_iter().map(navigator_activity_ref_to_proto).collect(),
        commands: commands.into_iter().map(navigator_command_to_proto).collect(),
        default_detail: navigator_detail_to_proto(default_detail) as i32,
        reason: Some(navigator_reason_to_proto(reason)),
        reason_label,
        revisions: Some(navigator_revision_summary_to_proto(revisions)),
        section: navigator_section_to_proto(section) as i32,
        sort_key,
        merge_evidence: merge_evidence.map(navigator_merge_evidence_to_proto),
    }
}

pub(super) fn navigator_root_from_proto(value: proto::WorkRecordNavigatorRoot) -> Result<NavigatorRoot, ConvertError> {
    let proto::WorkRecordNavigatorRoot {
        runbook,
        actions,
        activities,
        commands,
        default_detail,
        reason,
        reason_label,
        revisions,
        section,
        sort_key,
        merge_evidence,
    } = value;
    Ok(NavigatorRoot {
        runbook: runbook.map(navigator_runbook_from_proto).transpose()?,
        actions: actions
            .into_iter()
            .map(navigator_action_from_proto)
            .collect::<Result<_, _>>()?,
        activities: activities
            .into_iter()
            .map(navigator_activity_ref_from_proto)
            .collect::<Result<_, _>>()?,
        commands: commands
            .into_iter()
            .map(navigator_command_from_proto)
            .collect::<Result<_, _>>()?,
        default_detail: navigator_detail_from_proto(default_detail)?,
        reason: navigator_reason_from_proto(reason.ok_or(ConvertError::MissingField("reason"))?)?,
        reason_label,
        revisions: navigator_revision_summary_from_proto(revisions.ok_or(ConvertError::MissingField("revisions"))?)?,
        section: navigator_section_from_proto(section)?,
        sort_key,
        merge_evidence: merge_evidence.map(navigator_merge_evidence_from_proto).transpose()?,
    })
}

pub(super) fn navigator_runbook_to_proto(value: NavigatorRunbook) -> proto::WorkRecordNavigatorRunbook {
    let NavigatorRunbook {
        applicable_total,
        checked,
        unverifiable_done,
        regressed,
        awaiting_approval,
        active_actions,
        can_complete,
    } = value;
    proto::WorkRecordNavigatorRunbook {
        applicable_total,
        checked,
        unverifiable_done,
        regressed,
        awaiting_approval,
        active_actions,
        can_complete,
    }
}

pub(super) fn navigator_runbook_from_proto(
    value: proto::WorkRecordNavigatorRunbook,
) -> Result<NavigatorRunbook, ConvertError> {
    let proto::WorkRecordNavigatorRunbook {
        applicable_total,
        checked,
        unverifiable_done,
        regressed,
        awaiting_approval,
        active_actions,
        can_complete,
    } = value;
    Ok(NavigatorRunbook {
        applicable_total,
        checked,
        unverifiable_done,
        regressed,
        awaiting_approval,
        active_actions,
        can_complete,
    })
}

pub(super) fn navigator_action_to_proto(value: NavigatorAction) -> proto::WorkRecordNavigatorAction {
    use proto::work_record_navigator_action::Variant;
    let variant = match value {
        NavigatorAction::Attention {
            attention_id,
            kind,
            task_id,
        } => Variant::Attention(proto::WorkRecordNavigatorActionAttention {
            attention_id,
            kind: navigator_human_action_to_proto(kind) as i32,
            task_id,
        }),
        NavigatorAction::OpenInput { activity } => Variant::OpenInput(proto::WorkRecordNavigatorActionOpenInput {
            activity: Some(navigator_activity_ref_to_proto(activity)),
        }),
        NavigatorAction::Unknown => Variant::Unknown(proto::WorkRecordUnit {}),
    };
    proto::WorkRecordNavigatorAction { variant: Some(variant) }
}

pub(super) fn navigator_action_from_proto(
    value: proto::WorkRecordNavigatorAction,
) -> Result<NavigatorAction, ConvertError> {
    use proto::work_record_navigator_action::Variant;
    let variant = value
        .variant
        .ok_or(ConvertError::MissingField("work_record_navigator_action.variant"))?;
    Ok(match variant {
        Variant::Attention(proto::WorkRecordNavigatorActionAttention {
            attention_id,
            kind,
            task_id,
        }) => NavigatorAction::Attention {
            attention_id,
            kind: navigator_human_action_from_proto(kind)?,
            task_id,
        },
        Variant::OpenInput(proto::WorkRecordNavigatorActionOpenInput { activity }) => NavigatorAction::OpenInput {
            activity: navigator_activity_ref_from_proto(activity.ok_or(ConvertError::MissingField("activity"))?)?,
        },
        Variant::Unknown(proto::WorkRecordUnit {}) => NavigatorAction::Unknown,
    })
}

proto_enum!(
    navigator_human_action_to_proto,
    navigator_human_action_from_proto,
    NavigatorHumanAction,
    WorkRecordNavigatorHumanAction,
    [Question, Input, Intervention, HumanTask, Review, Merge, Unknown]
);

pub(super) fn navigator_activity_ref_to_proto(value: NavigatorActivityRef) -> proto::WorkRecordNavigatorActivityRef {
    let NavigatorActivityRef {
        execution_id,
        task_id,
        run_id,
        started_at,
    } = value;
    proto::WorkRecordNavigatorActivityRef {
        execution_id,
        task_id,
        run_id,
        started_at,
    }
}

pub(super) fn navigator_activity_ref_from_proto(
    value: proto::WorkRecordNavigatorActivityRef,
) -> Result<NavigatorActivityRef, ConvertError> {
    let proto::WorkRecordNavigatorActivityRef {
        execution_id,
        task_id,
        run_id,
        started_at,
    } = value;
    Ok(NavigatorActivityRef {
        execution_id,
        task_id,
        run_id,
        started_at,
    })
}

pub(super) fn navigator_command_to_proto(value: NavigatorCommand) -> proto::WorkRecordNavigatorCommand {
    let NavigatorCommand { kind, task_id } = value;
    proto::WorkRecordNavigatorCommand {
        kind: navigator_command_kind_to_proto(kind) as i32,
        task_id,
    }
}

pub(super) fn navigator_command_from_proto(
    value: proto::WorkRecordNavigatorCommand,
) -> Result<NavigatorCommand, ConvertError> {
    let proto::WorkRecordNavigatorCommand { kind, task_id } = value;
    Ok(NavigatorCommand {
        kind: navigator_command_kind_from_proto(kind)?,
        task_id,
    })
}

proto_enum!(
    navigator_command_kind_to_proto,
    navigator_command_kind_from_proto,
    NavigatorCommandKind,
    WorkRecordNavigatorCommandKind,
    [
        Start,
        Retry,
        Park,
        EditBrief,
        CancelMerge,
        GenerateGuide,
        OpenPr,
        Unknown
    ]
);

proto_enum!(
    navigator_detail_to_proto,
    navigator_detail_from_proto,
    NavigatorDetail,
    WorkRecordNavigatorDetail,
    [Activity, Attention, Review, History, Unknown]
);

pub(super) fn navigator_reason_to_proto(value: NavigatorReason) -> proto::WorkRecordNavigatorReason {
    use proto::work_record_navigator_reason::Variant;
    let variant = match value {
        NavigatorReason::Merged { evidence } => Variant::Merged(proto::WorkRecordNavigatorReasonMerged {
            evidence: Some(navigator_merge_evidence_to_proto(evidence)),
        }),
        NavigatorReason::Active { activity } => Variant::Active(proto::WorkRecordNavigatorReasonActive {
            activity: navigator_activity_kind_to_proto(activity) as i32,
        }),
        NavigatorReason::Human { action } => Variant::Human(proto::WorkRecordNavigatorReasonHuman {
            action: navigator_human_action_to_proto(action) as i32,
        }),
        NavigatorReason::Waiting { wait } => Variant::Waiting(proto::WorkRecordNavigatorReasonWaiting {
            wait: Some(navigator_wait_to_proto(wait)),
        }),
        NavigatorReason::Unknown => Variant::Unknown(proto::WorkRecordUnit {}),
    };
    proto::WorkRecordNavigatorReason { variant: Some(variant) }
}

pub(super) fn navigator_reason_from_proto(
    value: proto::WorkRecordNavigatorReason,
) -> Result<NavigatorReason, ConvertError> {
    use proto::work_record_navigator_reason::Variant;
    let variant = value
        .variant
        .ok_or(ConvertError::MissingField("work_record_navigator_reason.variant"))?;
    Ok(match variant {
        Variant::Merged(proto::WorkRecordNavigatorReasonMerged { evidence }) => NavigatorReason::Merged {
            evidence: navigator_merge_evidence_from_proto(evidence.ok_or(ConvertError::MissingField("evidence"))?)?,
        },
        Variant::Active(proto::WorkRecordNavigatorReasonActive { activity }) => NavigatorReason::Active {
            activity: navigator_activity_kind_from_proto(activity)?,
        },
        Variant::Human(proto::WorkRecordNavigatorReasonHuman { action }) => NavigatorReason::Human {
            action: navigator_human_action_from_proto(action)?,
        },
        Variant::Waiting(proto::WorkRecordNavigatorReasonWaiting { wait }) => NavigatorReason::Waiting {
            wait: navigator_wait_from_proto(wait.ok_or(ConvertError::MissingField("wait"))?)?,
        },
        Variant::Unknown(proto::WorkRecordUnit {}) => NavigatorReason::Unknown,
    })
}

pub(super) fn navigator_merge_evidence_to_proto(
    value: NavigatorMergeEvidence,
) -> proto::WorkRecordNavigatorMergeEvidence {
    let NavigatorMergeEvidence {
        pr_url,
        observed_at,
        merged_at,
    } = value;
    proto::WorkRecordNavigatorMergeEvidence {
        pr_url,
        observed_at,
        merged_at,
    }
}

pub(super) fn navigator_merge_evidence_from_proto(
    value: proto::WorkRecordNavigatorMergeEvidence,
) -> Result<NavigatorMergeEvidence, ConvertError> {
    let proto::WorkRecordNavigatorMergeEvidence {
        pr_url,
        observed_at,
        merged_at,
    } = value;
    Ok(NavigatorMergeEvidence {
        pr_url,
        observed_at,
        merged_at,
    })
}

proto_enum!(
    navigator_activity_kind_to_proto,
    navigator_activity_kind_from_proto,
    NavigatorActivityKind,
    WorkRecordNavigatorActivityKind,
    [Implementing, Revising, FixingCi, ResolvingConflict, Reviewing, Unknown]
);

pub(super) fn navigator_wait_to_proto(value: NavigatorWait) -> proto::WorkRecordNavigatorWait {
    use proto::work_record_navigator_wait::Variant;
    let variant = match value {
        NavigatorWait::Failed => Variant::Failed(proto::WorkRecordUnit {}),
        NavigatorWait::Interrupted => Variant::Interrupted(proto::WorkRecordUnit {}),
        NavigatorWait::Queued => Variant::Queued(proto::WorkRecordUnit {}),
        NavigatorWait::Ready => Variant::Ready(proto::WorkRecordUnit {}),
        NavigatorWait::Starting => Variant::Starting(proto::WorkRecordUnit {}),
        NavigatorWait::Waiting => Variant::Waiting(proto::WorkRecordUnit {}),
        NavigatorWait::ActivityUnavailable => Variant::ActivityUnavailable(proto::WorkRecordUnit {}),
        NavigatorWait::WaitingReview => Variant::WaitingReview(proto::WorkRecordUnit {}),
        NavigatorWait::WaitingChecks => Variant::WaitingChecks(proto::WorkRecordUnit {}),
        NavigatorWait::Merging => Variant::Merging(proto::WorkRecordUnit {}),
        NavigatorWait::ApplyingReview => Variant::ApplyingReview(proto::WorkRecordUnit {}),
        NavigatorWait::ReviewQueued => Variant::ReviewQueued(proto::WorkRecordUnit {}),
        NavigatorWait::RepairQueued => Variant::RepairQueued(proto::WorkRecordUnit {}),
        NavigatorWait::WaitingDependency => Variant::WaitingDependency(proto::WorkRecordUnit {}),
        NavigatorWait::FocusHeld => Variant::FocusHeld(proto::WorkRecordUnit {}),
        NavigatorWait::DispatchPaused => Variant::DispatchPaused(proto::WorkRecordUnit {}),
        NavigatorWait::Capacity => Variant::Capacity(proto::WorkRecordUnit {}),
        NavigatorWait::Quota => Variant::Quota(proto::WorkRecordUnit {}),
        NavigatorWait::Backoff => Variant::Backoff(proto::WorkRecordUnit {}),
        NavigatorWait::ChainHold => Variant::ChainHold(proto::WorkRecordUnit {}),
        NavigatorWait::NotBefore { at } => Variant::NotBefore(proto::WorkRecordNavigatorWaitNotBefore { at }),
        NavigatorWait::Parked => Variant::Parked(proto::WorkRecordUnit {}),
        NavigatorWait::Deferred => Variant::Deferred(proto::WorkRecordUnit {}),
        NavigatorWait::DeferredConflict { blocker } => {
            Variant::DeferredConflict(proto::WorkRecordNavigatorWaitDeferredConflict { blocker })
        }
        NavigatorWait::HumanWork => Variant::HumanWork(proto::WorkRecordUnit {}),
        NavigatorWait::UnavailableParent => Variant::UnavailableParent(proto::WorkRecordUnit {}),
        NavigatorWait::Diagnostic { label } => Variant::Diagnostic(proto::WorkRecordNavigatorWaitDiagnostic { label }),
        NavigatorWait::CompletedWithoutPr => Variant::CompletedWithoutPr(proto::WorkRecordUnit {}),
        NavigatorWait::MergeUnverified => Variant::MergeUnverified(proto::WorkRecordUnit {}),
        NavigatorWait::Unknown => Variant::Unknown(proto::WorkRecordUnit {}),
    };
    proto::WorkRecordNavigatorWait { variant: Some(variant) }
}

pub(super) fn navigator_wait_from_proto(value: proto::WorkRecordNavigatorWait) -> Result<NavigatorWait, ConvertError> {
    use proto::work_record_navigator_wait::Variant;
    let variant = value
        .variant
        .ok_or(ConvertError::MissingField("work_record_navigator_wait.variant"))?;
    Ok(match variant {
        Variant::Failed(proto::WorkRecordUnit {}) => NavigatorWait::Failed,
        Variant::Interrupted(proto::WorkRecordUnit {}) => NavigatorWait::Interrupted,
        Variant::Queued(proto::WorkRecordUnit {}) => NavigatorWait::Queued,
        Variant::Ready(proto::WorkRecordUnit {}) => NavigatorWait::Ready,
        Variant::Starting(proto::WorkRecordUnit {}) => NavigatorWait::Starting,
        Variant::Waiting(proto::WorkRecordUnit {}) => NavigatorWait::Waiting,
        Variant::ActivityUnavailable(proto::WorkRecordUnit {}) => NavigatorWait::ActivityUnavailable,
        Variant::WaitingReview(proto::WorkRecordUnit {}) => NavigatorWait::WaitingReview,
        Variant::WaitingChecks(proto::WorkRecordUnit {}) => NavigatorWait::WaitingChecks,
        Variant::Merging(proto::WorkRecordUnit {}) => NavigatorWait::Merging,
        Variant::ApplyingReview(proto::WorkRecordUnit {}) => NavigatorWait::ApplyingReview,
        Variant::ReviewQueued(proto::WorkRecordUnit {}) => NavigatorWait::ReviewQueued,
        Variant::RepairQueued(proto::WorkRecordUnit {}) => NavigatorWait::RepairQueued,
        Variant::WaitingDependency(proto::WorkRecordUnit {}) => NavigatorWait::WaitingDependency,
        Variant::FocusHeld(proto::WorkRecordUnit {}) => NavigatorWait::FocusHeld,
        Variant::DispatchPaused(proto::WorkRecordUnit {}) => NavigatorWait::DispatchPaused,
        Variant::Capacity(proto::WorkRecordUnit {}) => NavigatorWait::Capacity,
        Variant::Quota(proto::WorkRecordUnit {}) => NavigatorWait::Quota,
        Variant::Backoff(proto::WorkRecordUnit {}) => NavigatorWait::Backoff,
        Variant::ChainHold(proto::WorkRecordUnit {}) => NavigatorWait::ChainHold,
        Variant::NotBefore(proto::WorkRecordNavigatorWaitNotBefore { at }) => NavigatorWait::NotBefore { at },
        Variant::Parked(proto::WorkRecordUnit {}) => NavigatorWait::Parked,
        Variant::Deferred(proto::WorkRecordUnit {}) => NavigatorWait::Deferred,
        Variant::DeferredConflict(proto::WorkRecordNavigatorWaitDeferredConflict { blocker }) => {
            NavigatorWait::DeferredConflict { blocker }
        }
        Variant::HumanWork(proto::WorkRecordUnit {}) => NavigatorWait::HumanWork,
        Variant::UnavailableParent(proto::WorkRecordUnit {}) => NavigatorWait::UnavailableParent,
        Variant::Diagnostic(proto::WorkRecordNavigatorWaitDiagnostic { label }) => NavigatorWait::Diagnostic { label },
        Variant::CompletedWithoutPr(proto::WorkRecordUnit {}) => NavigatorWait::CompletedWithoutPr,
        Variant::MergeUnverified(proto::WorkRecordUnit {}) => NavigatorWait::MergeUnverified,
        Variant::Unknown(proto::WorkRecordUnit {}) => NavigatorWait::Unknown,
    })
}

pub(super) fn navigator_revision_summary_to_proto(
    value: NavigatorRevisionSummary,
) -> proto::WorkRecordNavigatorRevisionSummary {
    let NavigatorRevisionSummary {
        open,
        total,
        current_task_id,
    } = value;
    proto::WorkRecordNavigatorRevisionSummary {
        open,
        total,
        current_task_id,
    }
}

pub(super) fn navigator_revision_summary_from_proto(
    value: proto::WorkRecordNavigatorRevisionSummary,
) -> Result<NavigatorRevisionSummary, ConvertError> {
    let proto::WorkRecordNavigatorRevisionSummary {
        open,
        total,
        current_task_id,
    } = value;
    Ok(NavigatorRevisionSummary {
        open,
        total,
        current_task_id,
    })
}

proto_enum!(
    navigator_section_to_proto,
    navigator_section_from_proto,
    NavigatorSection,
    WorkRecordNavigatorSection,
    [Ready, Working, NeedsAttention, Backlog, Landed, Unknown]
);
