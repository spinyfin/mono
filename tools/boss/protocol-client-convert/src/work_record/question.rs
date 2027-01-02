//! The owner question carried on a task.

use boss_protocol::{
    AnswerOptionLabels, ChoiceDisposition, FileCountBypassSpec, OperatorAnswerType, OperatorChoiceItem,
    OperatorChoiceOption, OperatorQuestionOriginalSnapshot, OperatorQuestionProvenance,
    OperatorQuestionProvenanceOrigin, OperatorQuestionSubject, OperatorQuestionView, ScopeDeferralRecord,
    ScopeDeferralStatus,
};
use boss_protocol_client_operator::v1 as proto;

use crate::ConvertError;

pub(super) fn operator_question_view_to_proto(value: OperatorQuestionView) -> proto::WorkRecordOperatorQuestionView {
    let OperatorQuestionView {
        id,
        text,
        answer_type,
        explanation,
        asked_at,
        execution_id,
        run_summary,
        provenance,
        preparing,
        question_kind,
    } = value;
    proto::WorkRecordOperatorQuestionView {
        id,
        text,
        answer_type: Some(operator_answer_type_to_proto(answer_type)),
        explanation,
        asked_at,
        execution_id,
        run_summary,
        provenance: provenance.map(|value| operator_question_provenance_to_proto(*value)),
        preparing,
        question_kind,
    }
}

pub(super) fn operator_question_view_from_proto(
    value: proto::WorkRecordOperatorQuestionView,
) -> Result<OperatorQuestionView, ConvertError> {
    let proto::WorkRecordOperatorQuestionView {
        id,
        text,
        answer_type,
        explanation,
        asked_at,
        execution_id,
        run_summary,
        provenance,
        preparing,
        question_kind,
    } = value;
    Ok(OperatorQuestionView {
        id,
        text,
        answer_type: operator_answer_type_from_proto(answer_type.ok_or(ConvertError::MissingField("answer_type"))?)?,
        explanation,
        asked_at,
        execution_id,
        run_summary,
        provenance: provenance
            .map(operator_question_provenance_from_proto)
            .transpose()?
            .map(Box::new),
        preparing,
        question_kind,
    })
}

pub(super) fn operator_answer_type_to_proto(value: OperatorAnswerType) -> proto::WorkRecordOperatorAnswerType {
    use proto::work_record_operator_answer_type::Variant;
    let variant = match value {
        OperatorAnswerType::YesNo => Variant::YesNo(proto::WorkRecordUnit {}),
        OperatorAnswerType::YesNoWait { name, brief } => {
            Variant::YesNoWait(proto::WorkRecordOperatorAnswerTypeYesNoWait { name, brief })
        }
        OperatorAnswerType::CreatePrerequisiteTask {
            name,
            brief,
            file_count_bypass,
            option_labels,
            existing_id,
            existing_pr,
        } => Variant::CreatePrerequisiteTask(proto::WorkRecordOperatorAnswerTypeCreatePrerequisiteTask {
            name,
            brief,
            file_count_bypass: file_count_bypass.map(file_count_bypass_spec_to_proto),
            option_labels: option_labels.map(answer_option_labels_to_proto),
            existing_id,
            existing_pr,
        }),
        OperatorAnswerType::LinkPrerequisiteTask {
            existing_id,
            existing_pr,
            work_item_id,
            name,
            pr_url,
        } => Variant::LinkPrerequisiteTask(proto::WorkRecordOperatorAnswerTypeLinkPrerequisiteTask {
            existing_id,
            existing_pr,
            work_item_id,
            name,
            pr_url,
        }),
        OperatorAnswerType::MultipleChoice {
            choices,
            options,
            scope_deferral,
        } => Variant::MultipleChoice(proto::WorkRecordOperatorAnswerTypeMultipleChoice {
            choices,
            options: options.into_iter().map(operator_choice_option_to_proto).collect(),
            scope_deferral: scope_deferral.map(|value| scope_deferral_status_to_proto(*value)),
        }),
        OperatorAnswerType::PerItemChoice {
            items,
            choices,
            bulk_labels,
            subject,
        } => Variant::PerItemChoice(proto::WorkRecordOperatorAnswerTypePerItemChoice {
            items: items.into_iter().map(operator_choice_item_to_proto).collect(),
            choices,
            bulk_labels,
            subject: subject.map(operator_question_subject_to_proto),
        }),
    };
    proto::WorkRecordOperatorAnswerType { variant: Some(variant) }
}

pub(super) fn operator_answer_type_from_proto(
    value: proto::WorkRecordOperatorAnswerType,
) -> Result<OperatorAnswerType, ConvertError> {
    use proto::work_record_operator_answer_type::Variant;
    let variant = value
        .variant
        .ok_or(ConvertError::MissingField("work_record_operator_answer_type.variant"))?;
    Ok(match variant {
        Variant::YesNo(proto::WorkRecordUnit {}) => OperatorAnswerType::YesNo,
        Variant::YesNoWait(proto::WorkRecordOperatorAnswerTypeYesNoWait { name, brief }) => {
            OperatorAnswerType::YesNoWait { name, brief }
        }
        Variant::CreatePrerequisiteTask(proto::WorkRecordOperatorAnswerTypeCreatePrerequisiteTask {
            name,
            brief,
            file_count_bypass,
            option_labels,
            existing_id,
            existing_pr,
        }) => OperatorAnswerType::CreatePrerequisiteTask {
            name,
            brief,
            file_count_bypass: file_count_bypass.map(file_count_bypass_spec_from_proto).transpose()?,
            option_labels: option_labels.map(answer_option_labels_from_proto).transpose()?,
            existing_id,
            existing_pr,
        },
        Variant::LinkPrerequisiteTask(proto::WorkRecordOperatorAnswerTypeLinkPrerequisiteTask {
            existing_id,
            existing_pr,
            work_item_id,
            name,
            pr_url,
        }) => OperatorAnswerType::LinkPrerequisiteTask {
            existing_id,
            existing_pr,
            work_item_id,
            name,
            pr_url,
        },
        Variant::MultipleChoice(proto::WorkRecordOperatorAnswerTypeMultipleChoice {
            choices,
            options,
            scope_deferral,
        }) => OperatorAnswerType::MultipleChoice {
            choices,
            options: options
                .into_iter()
                .map(operator_choice_option_from_proto)
                .collect::<Result<_, _>>()?,
            scope_deferral: scope_deferral
                .map(scope_deferral_status_from_proto)
                .transpose()?
                .map(Box::new),
        },
        Variant::PerItemChoice(proto::WorkRecordOperatorAnswerTypePerItemChoice {
            items,
            choices,
            bulk_labels,
            subject,
        }) => OperatorAnswerType::PerItemChoice {
            items: items
                .into_iter()
                .map(operator_choice_item_from_proto)
                .collect::<Result<_, _>>()?,
            choices,
            bulk_labels,
            subject: subject.map(operator_question_subject_from_proto).transpose()?,
        },
    })
}

pub(super) fn file_count_bypass_spec_to_proto(value: FileCountBypassSpec) -> proto::WorkRecordFileCountBypassSpec {
    let FileCountBypassSpec {
        files,
        limit,
        split_clunky_reason,
    } = value;
    proto::WorkRecordFileCountBypassSpec {
        files,
        limit,
        split_clunky_reason,
    }
}

pub(super) fn file_count_bypass_spec_from_proto(
    value: proto::WorkRecordFileCountBypassSpec,
) -> Result<FileCountBypassSpec, ConvertError> {
    let proto::WorkRecordFileCountBypassSpec {
        files,
        limit,
        split_clunky_reason,
    } = value;
    Ok(FileCountBypassSpec {
        files,
        limit,
        split_clunky_reason,
    })
}

pub(super) fn answer_option_labels_to_proto(value: AnswerOptionLabels) -> proto::WorkRecordAnswerOptionLabels {
    let AnswerOptionLabels { yes, no } = value;
    proto::WorkRecordAnswerOptionLabels { yes, no }
}

pub(super) fn answer_option_labels_from_proto(
    value: proto::WorkRecordAnswerOptionLabels,
) -> Result<AnswerOptionLabels, ConvertError> {
    let proto::WorkRecordAnswerOptionLabels { yes, no } = value;
    Ok(AnswerOptionLabels { yes, no })
}

pub(super) fn operator_choice_option_to_proto(value: OperatorChoiceOption) -> proto::WorkRecordOperatorChoiceOption {
    let OperatorChoiceOption {
        disposition,
        label,
        addendum,
        target,
    } = value;
    proto::WorkRecordOperatorChoiceOption {
        disposition: choice_disposition_to_proto(disposition) as i32,
        label,
        addendum,
        target,
    }
}

pub(super) fn operator_choice_option_from_proto(
    value: proto::WorkRecordOperatorChoiceOption,
) -> Result<OperatorChoiceOption, ConvertError> {
    let proto::WorkRecordOperatorChoiceOption {
        disposition,
        label,
        addendum,
        target,
    } = value;
    Ok(OperatorChoiceOption {
        disposition: choice_disposition_from_proto(disposition)?,
        label,
        addendum,
        target,
    })
}

proto_enum!(
    choice_disposition_to_proto,
    choice_disposition_from_proto,
    ChoiceDisposition,
    WorkRecordChoiceDisposition,
    [
        Resume,
        Archive,
        Park,
        RemoveDependency,
        Restart,
        ArchiveRevision,
        RetryCi,
        ForceMerge,
        RewriteOntoBase
    ]
);

pub(super) fn scope_deferral_status_to_proto(value: ScopeDeferralStatus) -> proto::WorkRecordScopeDeferralStatus {
    let ScopeDeferralStatus {
        untracked_findings,
        claimed_tracking,
        required_by_original_brief,
        gives_up,
        confirm_effect,
        reject_effect,
        choice_effects,
        archived_task_ids,
        records,
    } = value;
    proto::WorkRecordScopeDeferralStatus {
        untracked_findings,
        claimed_tracking,
        required_by_original_brief,
        gives_up,
        confirm_effect,
        reject_effect,
        choice_effects,
        archived_task_ids,
        records: records.into_iter().map(scope_deferral_record_to_proto).collect(),
    }
}

pub(super) fn scope_deferral_status_from_proto(
    value: proto::WorkRecordScopeDeferralStatus,
) -> Result<ScopeDeferralStatus, ConvertError> {
    let proto::WorkRecordScopeDeferralStatus {
        untracked_findings,
        claimed_tracking,
        required_by_original_brief,
        gives_up,
        confirm_effect,
        reject_effect,
        choice_effects,
        archived_task_ids,
        records,
    } = value;
    Ok(ScopeDeferralStatus {
        untracked_findings,
        claimed_tracking,
        required_by_original_brief,
        gives_up,
        confirm_effect,
        reject_effect,
        choice_effects,
        archived_task_ids,
        records: records
            .into_iter()
            .map(scope_deferral_record_from_proto)
            .collect::<Result<_, _>>()?,
    })
}

pub(super) fn scope_deferral_record_to_proto(value: ScopeDeferralRecord) -> proto::WorkRecordScopeDeferralRecord {
    let ScopeDeferralRecord {
        id,
        work_item_id,
        summary,
        display_id,
        status,
        pr_url,
        reason,
    } = value;
    proto::WorkRecordScopeDeferralRecord {
        id,
        work_item_id,
        summary,
        display_id,
        status,
        pr_url,
        reason,
    }
}

pub(super) fn scope_deferral_record_from_proto(
    value: proto::WorkRecordScopeDeferralRecord,
) -> Result<ScopeDeferralRecord, ConvertError> {
    let proto::WorkRecordScopeDeferralRecord {
        id,
        work_item_id,
        summary,
        display_id,
        status,
        pr_url,
        reason,
    } = value;
    Ok(ScopeDeferralRecord {
        id,
        work_item_id,
        summary,
        display_id,
        status,
        pr_url,
        reason,
    })
}

pub(super) fn operator_choice_item_to_proto(value: OperatorChoiceItem) -> proto::WorkRecordOperatorChoiceItem {
    let OperatorChoiceItem {
        scope_deferral,
        id,
        label,
        severity,
        summary,
        file,
        detail,
        evidence,
        recommendation,
        recommended_choice,
        source_url,
        source_label,
    } = value;
    proto::WorkRecordOperatorChoiceItem {
        scope_deferral: scope_deferral.map(|value| scope_deferral_status_to_proto(*value)),
        id,
        label,
        severity,
        summary,
        file,
        detail,
        evidence,
        recommendation,
        recommended_choice,
        source_url,
        source_label,
    }
}

pub(super) fn operator_choice_item_from_proto(
    value: proto::WorkRecordOperatorChoiceItem,
) -> Result<OperatorChoiceItem, ConvertError> {
    let proto::WorkRecordOperatorChoiceItem {
        scope_deferral,
        id,
        label,
        severity,
        summary,
        file,
        detail,
        evidence,
        recommendation,
        recommended_choice,
        source_url,
        source_label,
    } = value;
    Ok(OperatorChoiceItem {
        scope_deferral: scope_deferral
            .map(scope_deferral_status_from_proto)
            .transpose()?
            .map(Box::new),
        id,
        label,
        severity,
        summary,
        file,
        detail,
        evidence,
        recommendation,
        recommended_choice,
        source_url,
        source_label,
    })
}

pub(super) fn operator_question_subject_to_proto(
    value: OperatorQuestionSubject,
) -> proto::WorkRecordOperatorQuestionSubject {
    let OperatorQuestionSubject {
        pr_number,
        pr_url,
        work_item_id,
        work_item_name,
    } = value;
    proto::WorkRecordOperatorQuestionSubject {
        pr_number,
        pr_url,
        work_item_id,
        work_item_name,
    }
}

pub(super) fn operator_question_subject_from_proto(
    value: proto::WorkRecordOperatorQuestionSubject,
) -> Result<OperatorQuestionSubject, ConvertError> {
    let proto::WorkRecordOperatorQuestionSubject {
        pr_number,
        pr_url,
        work_item_id,
        work_item_name,
    } = value;
    Ok(OperatorQuestionSubject {
        pr_number,
        pr_url,
        work_item_id,
        work_item_name,
    })
}

pub(super) fn operator_question_provenance_to_proto(
    value: OperatorQuestionProvenance,
) -> proto::WorkRecordOperatorQuestionProvenance {
    let OperatorQuestionProvenance {
        forwarded_rewrite,
        gatekeeper_event_id,
        origin,
        decision_summary,
        original_question,
    } = value;
    proto::WorkRecordOperatorQuestionProvenance {
        forwarded_rewrite,
        gatekeeper_event_id,
        origin: operator_question_provenance_origin_to_proto(origin) as i32,
        decision_summary,
        original_question: original_question.map(operator_question_original_snapshot_to_proto),
    }
}

pub(super) fn operator_question_provenance_from_proto(
    value: proto::WorkRecordOperatorQuestionProvenance,
) -> Result<OperatorQuestionProvenance, ConvertError> {
    let proto::WorkRecordOperatorQuestionProvenance {
        forwarded_rewrite,
        gatekeeper_event_id,
        origin,
        decision_summary,
        original_question,
    } = value;
    Ok(OperatorQuestionProvenance {
        forwarded_rewrite,
        gatekeeper_event_id,
        origin: operator_question_provenance_origin_from_proto(origin)?,
        decision_summary,
        original_question: original_question
            .map(operator_question_original_snapshot_from_proto)
            .transpose()?,
    })
}

proto_enum!(
    operator_question_provenance_origin_to_proto,
    operator_question_provenance_origin_from_proto,
    OperatorQuestionProvenanceOrigin,
    WorkRecordOperatorQuestionProvenanceOrigin,
    [
        Rewritten,
        RaisedByCoordinator,
        SupersededByNewerEvent,
        PassthroughUnavailable,
        PassthroughTimeout,
        PassthroughLoopCap,
        PassthroughRateLimit
    ]
);

pub(super) fn operator_question_original_snapshot_to_proto(
    value: OperatorQuestionOriginalSnapshot,
) -> proto::WorkRecordOperatorQuestionOriginalSnapshot {
    let OperatorQuestionOriginalSnapshot {
        explanation,
        text,
        run_summary,
    } = value;
    proto::WorkRecordOperatorQuestionOriginalSnapshot {
        explanation,
        text,
        run_summary,
    }
}

pub(super) fn operator_question_original_snapshot_from_proto(
    value: proto::WorkRecordOperatorQuestionOriginalSnapshot,
) -> Result<OperatorQuestionOriginalSnapshot, ConvertError> {
    let proto::WorkRecordOperatorQuestionOriginalSnapshot {
        explanation,
        text,
        run_summary,
    } = value;
    Ok(OperatorQuestionOriginalSnapshot {
        explanation,
        text,
        run_summary,
    })
}
