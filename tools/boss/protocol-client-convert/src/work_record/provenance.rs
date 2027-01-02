//! How a task came to be created.

use boss_protocol::{
    CreationTrigger, TriggerCiBuild, TriggerDoc, TriggerPullRequest, TriggerSplitStep, WorkProvenance,
    WorkProvenanceAvailability, WorkProvenanceCreatorKind, WorkProvenancePart, WorkProvenanceSource,
};
use boss_protocol_client_operator::v1 as proto;

use crate::{ConvertError, u64_to_usize};

pub(super) fn work_provenance_to_proto(value: WorkProvenance) -> proto::WorkRecordWorkProvenance {
    let WorkProvenance {
        creator_kind,
        creator_label,
        created_at,
        summary,
        availability,
        parts,
        sources,
        creator_actor,
        created_via,
        reason,
        trigger,
    } = value;
    proto::WorkRecordWorkProvenance {
        creator_kind: work_provenance_creator_kind_to_proto(creator_kind) as i32,
        creator_label,
        created_at,
        summary,
        availability: work_provenance_availability_to_proto(availability) as i32,
        parts: parts.into_iter().map(work_provenance_part_to_proto).collect(),
        sources: sources.into_iter().map(work_provenance_source_to_proto).collect(),
        creator_actor,
        created_via,
        reason,
        trigger: trigger.map(creation_trigger_to_proto),
    }
}

pub(super) fn work_provenance_from_proto(
    value: proto::WorkRecordWorkProvenance,
) -> Result<WorkProvenance, ConvertError> {
    let proto::WorkRecordWorkProvenance {
        creator_kind,
        creator_label,
        created_at,
        summary,
        availability,
        parts,
        sources,
        creator_actor,
        created_via,
        reason,
        trigger,
    } = value;
    Ok(WorkProvenance {
        creator_kind: work_provenance_creator_kind_from_proto(creator_kind)?,
        creator_label,
        created_at,
        summary,
        availability: work_provenance_availability_from_proto(availability)?,
        parts: parts
            .into_iter()
            .map(work_provenance_part_from_proto)
            .collect::<Result<_, _>>()?,
        sources: sources
            .into_iter()
            .map(work_provenance_source_from_proto)
            .collect::<Result<_, _>>()?,
        creator_actor,
        created_via,
        reason,
        trigger: trigger.map(creation_trigger_from_proto).transpose()?,
    })
}

proto_enum!(
    work_provenance_creator_kind_to_proto,
    work_provenance_creator_kind_from_proto,
    WorkProvenanceCreatorKind,
    WorkRecordWorkProvenanceCreatorKind,
    [
        HumanCli,
        HumanApp,
        HumanPrComment,
        CoordinatorChat,
        Worker,
        BackgroundCoordinator,
        Automation,
        PrReview,
        CiFix,
        MergeConflict,
        Followup,
        FileLimitSplit,
        Prerequisite,
        DeferredScope,
        IdeaGraduation,
        DocComment,
        Attention,
        ExternalTracker,
        Progression,
        FlagCleanup,
        EngineAuto,
        LegacyUnknown
    ]
);

proto_enum!(
    work_provenance_availability_to_proto,
    work_provenance_availability_from_proto,
    WorkProvenanceAvailability,
    WorkRecordWorkProvenanceAvailability,
    [Recorded, Recovered, Legacy, Unavailable]
);

pub(super) fn work_provenance_part_to_proto(value: WorkProvenancePart) -> proto::WorkRecordWorkProvenancePart {
    use proto::work_record_work_provenance_part::Variant;
    let variant = match value {
        WorkProvenancePart::Text { text } => Variant::Text(proto::WorkRecordWorkProvenancePartText { text }),
        WorkProvenancePart::Source { source_index, label } => {
            Variant::Source(proto::WorkRecordWorkProvenancePartSource {
                source_index: source_index as u64,
                label,
            })
        }
        WorkProvenancePart::Timestamp { value } => {
            Variant::Timestamp(proto::WorkRecordWorkProvenancePartTimestamp { value })
        }
    };
    proto::WorkRecordWorkProvenancePart { variant: Some(variant) }
}

pub(super) fn work_provenance_part_from_proto(
    value: proto::WorkRecordWorkProvenancePart,
) -> Result<WorkProvenancePart, ConvertError> {
    use proto::work_record_work_provenance_part::Variant;
    let variant = value
        .variant
        .ok_or(ConvertError::MissingField("work_record_work_provenance_part.variant"))?;
    Ok(match variant {
        Variant::Text(proto::WorkRecordWorkProvenancePartText { text }) => WorkProvenancePart::Text { text },
        Variant::Source(proto::WorkRecordWorkProvenancePartSource { source_index, label }) => {
            WorkProvenancePart::Source {
                source_index: u64_to_usize("source_index", source_index)?,
                label,
            }
        }
        Variant::Timestamp(proto::WorkRecordWorkProvenancePartTimestamp { value }) => {
            WorkProvenancePart::Timestamp { value }
        }
    })
}

pub(super) fn work_provenance_source_to_proto(value: WorkProvenanceSource) -> proto::WorkRecordWorkProvenanceSource {
    use proto::work_record_work_provenance_source::Variant;
    let variant = match value {
        WorkProvenanceSource::WorkItem {
            id,
            short_id,
            product_id,
            product_slug,
            name,
            unavailable,
        } => Variant::WorkItem(proto::WorkRecordWorkProvenanceSourceWorkItem {
            id,
            short_id,
            product_id,
            product_slug,
            name,
            unavailable,
        }),
        WorkProvenanceSource::Project {
            id,
            name,
            product_id,
            unavailable,
        } => Variant::Project(proto::WorkRecordWorkProvenanceSourceProject {
            id,
            name,
            product_id,
            unavailable,
        }),
        WorkProvenanceSource::PullRequest { url, number, repo } => {
            Variant::PullRequest(proto::WorkRecordWorkProvenanceSourcePullRequest { url, number, repo })
        }
        WorkProvenanceSource::PrComment { url, comment_id } => {
            Variant::PrComment(proto::WorkRecordWorkProvenanceSourcePrComment { url, comment_id })
        }
        WorkProvenanceSource::DigestEvent {
            event_id,
            trigger_kind,
            handled_work_item_id,
            handled_work_item_short_id,
            handled_work_item_product_id,
            handled_work_item_name,
            handled_work_item_unavailable,
        } => Variant::DigestEvent(proto::WorkRecordWorkProvenanceSourceDigestEvent {
            event_id,
            trigger_kind,
            handled_work_item_id,
            handled_work_item_short_id,
            handled_work_item_product_id,
            handled_work_item_name,
            handled_work_item_unavailable,
        }),
        WorkProvenanceSource::Automation {
            automation_id,
            name,
            unavailable,
        } => Variant::Automation(proto::WorkRecordWorkProvenanceSourceAutomation {
            automation_id,
            name,
            unavailable,
        }),
        WorkProvenanceSource::ReviewBatch {
            batch_id,
            proposal_id,
            execution_id,
            phase,
            finding_count,
        } => Variant::ReviewBatch(proto::WorkRecordWorkProvenanceSourceReviewBatch {
            batch_id,
            proposal_id,
            execution_id,
            phase,
            finding_count,
        }),
        WorkProvenanceSource::SplitFollowup {
            relation,
            origin_work_item_id,
            origin_short_id,
            origin_product_id,
            origin_name,
            proposal_id,
            attention_id,
            idea_id,
            unavailable,
        } => Variant::SplitFollowup(proto::WorkRecordWorkProvenanceSourceSplitFollowup {
            relation,
            origin_work_item_id,
            origin_short_id,
            origin_product_id,
            origin_name,
            proposal_id,
            attention_id,
            idea_id,
            unavailable,
        }),
        WorkProvenanceSource::CoordinatorChat {
            session_id,
            generation_id,
            message_id,
            sent_at,
            transport,
        } => Variant::CoordinatorChat(proto::WorkRecordWorkProvenanceSourceCoordinatorChat {
            session_id,
            generation_id,
            message_id,
            sent_at,
            transport,
        }),
        WorkProvenanceSource::WorkerExecution {
            execution_id,
            work_item_id,
        } => Variant::WorkerExecution(proto::WorkRecordWorkProvenanceSourceWorkerExecution {
            execution_id,
            work_item_id,
        }),
        WorkProvenanceSource::ExternalTracker {
            tracker_kind,
            canonical_id,
            web_url,
        } => Variant::ExternalTracker(proto::WorkRecordWorkProvenanceSourceExternalTracker {
            tracker_kind,
            canonical_id,
            web_url,
        }),
        WorkProvenanceSource::DesignDoc {
            path,
            repo_remote_url,
            git_ref,
            web_url,
        } => Variant::DesignDoc(proto::WorkRecordWorkProvenanceSourceDesignDoc {
            path,
            repo_remote_url,
            git_ref,
            web_url,
        }),
        WorkProvenanceSource::CiBuild { number, url } => {
            Variant::CiBuild(proto::WorkRecordWorkProvenanceSourceCiBuild { number, url })
        }
        WorkProvenanceSource::Thread {
            thread_id,
            message_id,
            label,
        } => Variant::Thread(proto::WorkRecordWorkProvenanceSourceThread {
            thread_id,
            message_id,
            label,
        }),
    };
    proto::WorkRecordWorkProvenanceSource { variant: Some(variant) }
}

pub(super) fn work_provenance_source_from_proto(
    value: proto::WorkRecordWorkProvenanceSource,
) -> Result<WorkProvenanceSource, ConvertError> {
    use proto::work_record_work_provenance_source::Variant;
    let variant = value
        .variant
        .ok_or(ConvertError::MissingField("work_record_work_provenance_source.variant"))?;
    Ok(match variant {
        Variant::WorkItem(proto::WorkRecordWorkProvenanceSourceWorkItem {
            id,
            short_id,
            product_id,
            product_slug,
            name,
            unavailable,
        }) => WorkProvenanceSource::WorkItem {
            id,
            short_id,
            product_id,
            product_slug,
            name,
            unavailable,
        },
        Variant::Project(proto::WorkRecordWorkProvenanceSourceProject {
            id,
            name,
            product_id,
            unavailable,
        }) => WorkProvenanceSource::Project {
            id,
            name,
            product_id,
            unavailable,
        },
        Variant::PullRequest(proto::WorkRecordWorkProvenanceSourcePullRequest { url, number, repo }) => {
            WorkProvenanceSource::PullRequest { url, number, repo }
        }
        Variant::PrComment(proto::WorkRecordWorkProvenanceSourcePrComment { url, comment_id }) => {
            WorkProvenanceSource::PrComment { url, comment_id }
        }
        Variant::DigestEvent(proto::WorkRecordWorkProvenanceSourceDigestEvent {
            event_id,
            trigger_kind,
            handled_work_item_id,
            handled_work_item_short_id,
            handled_work_item_product_id,
            handled_work_item_name,
            handled_work_item_unavailable,
        }) => WorkProvenanceSource::DigestEvent {
            event_id,
            trigger_kind,
            handled_work_item_id,
            handled_work_item_short_id,
            handled_work_item_product_id,
            handled_work_item_name,
            handled_work_item_unavailable,
        },
        Variant::Automation(proto::WorkRecordWorkProvenanceSourceAutomation {
            automation_id,
            name,
            unavailable,
        }) => WorkProvenanceSource::Automation {
            automation_id,
            name,
            unavailable,
        },
        Variant::ReviewBatch(proto::WorkRecordWorkProvenanceSourceReviewBatch {
            batch_id,
            proposal_id,
            execution_id,
            phase,
            finding_count,
        }) => WorkProvenanceSource::ReviewBatch {
            batch_id,
            proposal_id,
            execution_id,
            phase,
            finding_count,
        },
        Variant::SplitFollowup(proto::WorkRecordWorkProvenanceSourceSplitFollowup {
            relation,
            origin_work_item_id,
            origin_short_id,
            origin_product_id,
            origin_name,
            proposal_id,
            attention_id,
            idea_id,
            unavailable,
        }) => WorkProvenanceSource::SplitFollowup {
            relation,
            origin_work_item_id,
            origin_short_id,
            origin_product_id,
            origin_name,
            proposal_id,
            attention_id,
            idea_id,
            unavailable,
        },
        Variant::CoordinatorChat(proto::WorkRecordWorkProvenanceSourceCoordinatorChat {
            session_id,
            generation_id,
            message_id,
            sent_at,
            transport,
        }) => WorkProvenanceSource::CoordinatorChat {
            session_id,
            generation_id,
            message_id,
            sent_at,
            transport,
        },
        Variant::WorkerExecution(proto::WorkRecordWorkProvenanceSourceWorkerExecution {
            execution_id,
            work_item_id,
        }) => WorkProvenanceSource::WorkerExecution {
            execution_id,
            work_item_id,
        },
        Variant::ExternalTracker(proto::WorkRecordWorkProvenanceSourceExternalTracker {
            tracker_kind,
            canonical_id,
            web_url,
        }) => WorkProvenanceSource::ExternalTracker {
            tracker_kind,
            canonical_id,
            web_url,
        },
        Variant::DesignDoc(proto::WorkRecordWorkProvenanceSourceDesignDoc {
            path,
            repo_remote_url,
            git_ref,
            web_url,
        }) => WorkProvenanceSource::DesignDoc {
            path,
            repo_remote_url,
            git_ref,
            web_url,
        },
        Variant::CiBuild(proto::WorkRecordWorkProvenanceSourceCiBuild { number, url }) => {
            WorkProvenanceSource::CiBuild { number, url }
        }
        Variant::Thread(proto::WorkRecordWorkProvenanceSourceThread {
            thread_id,
            message_id,
            label,
        }) => WorkProvenanceSource::Thread {
            thread_id,
            message_id,
            label,
        },
    })
}

pub(super) fn creation_trigger_to_proto(value: CreationTrigger) -> proto::WorkRecordCreationTrigger {
    use proto::work_record_creation_trigger::Variant;
    let variant = match value {
        CreationTrigger::DirectRequest { actor, created_via } => {
            Variant::DirectRequest(proto::WorkRecordCreationTriggerDirectRequest { actor, created_via })
        }
        CreationTrigger::ApprovedDesignPlan {
            design_task_id,
            plan_proposal_id,
            approved_by,
            approved_at,
            design_doc,
            planner_run_id,
        } => Variant::ApprovedDesignPlan(proto::WorkRecordCreationTriggerApprovedDesignPlan {
            design_task_id,
            plan_proposal_id,
            approved_by,
            approved_at,
            design_doc: design_doc.map(trigger_doc_to_proto),
            planner_run_id,
        }),
        CreationTrigger::StoredDesignPlan {
            design_task_id,
            plan_proposal_id,
            design_doc,
            planner_run_id,
        } => Variant::StoredDesignPlan(proto::WorkRecordCreationTriggerStoredDesignPlan {
            design_task_id,
            plan_proposal_id,
            design_doc: design_doc.map(trigger_doc_to_proto),
            planner_run_id,
        }),
        CreationTrigger::DesignPlanner {
            design_task_id,
            planner_run_id,
            design_doc,
        } => Variant::DesignPlanner(proto::WorkRecordCreationTriggerDesignPlanner {
            design_task_id,
            planner_run_id,
            design_doc: design_doc.map(trigger_doc_to_proto),
        }),
        CreationTrigger::ProjectDesignSeed { project_id } => {
            Variant::ProjectDesignSeed(proto::WorkRecordCreationTriggerProjectDesignSeed { project_id })
        }
        CreationTrigger::ProjectPlanRecovery { project_id } => {
            Variant::ProjectPlanRecovery(proto::WorkRecordCreationTriggerProjectPlanRecovery { project_id })
        }
        CreationTrigger::DesignPostmortem { project_id } => {
            Variant::DesignPostmortem(proto::WorkRecordCreationTriggerDesignPostmortem { project_id })
        }
        CreationTrigger::PostmortemFollowup {
            postmortem_task_id,
            project_id,
        } => Variant::PostmortemFollowup(proto::WorkRecordCreationTriggerPostmortemFollowup {
            postmortem_task_id,
            project_id,
        }),
        CreationTrigger::AutomationRun { automation_id } => {
            Variant::AutomationRun(proto::WorkRecordCreationTriggerAutomationRun { automation_id })
        }
        CreationTrigger::MergeConflict {
            pr,
            conflict_attempt_id,
        } => Variant::MergeConflict(proto::WorkRecordCreationTriggerMergeConflict {
            pr: Some(trigger_pull_request_to_proto(pr)),
            conflict_attempt_id,
        }),
        CreationTrigger::CiFailure {
            pr,
            remediation_id,
            head_sha,
            build,
        } => Variant::CiFailure(proto::WorkRecordCreationTriggerCiFailure {
            pr: Some(trigger_pull_request_to_proto(pr)),
            remediation_id,
            head_sha,
            build: build.map(trigger_ci_build_to_proto),
        }),
        CreationTrigger::ReviewFindings {
            pr,
            review_batch_id,
            proposal_id,
            review_run_id,
            post_merge,
        } => Variant::ReviewFindings(proto::WorkRecordCreationTriggerReviewFindings {
            pr: Some(trigger_pull_request_to_proto(pr)),
            review_batch_id,
            proposal_id,
            review_run_id,
            post_merge,
        }),
        CreationTrigger::ReviewScopeGate {
            pr,
            review_batch_id,
            proposal_id,
        } => Variant::ReviewScopeGate(proto::WorkRecordCreationTriggerReviewScopeGate {
            pr: Some(trigger_pull_request_to_proto(pr)),
            review_batch_id,
            proposal_id,
        }),
        CreationTrigger::WorkerFollowupProposal {
            proposal_id,
            origin_work_item_id,
        } => Variant::WorkerFollowupProposal(proto::WorkRecordCreationTriggerWorkerFollowupProposal {
            proposal_id,
            origin_work_item_id,
        }),
        CreationTrigger::AnsweredQuestionGroup { attention_group_id } => {
            Variant::AnsweredQuestionGroup(proto::WorkRecordCreationTriggerAnsweredQuestionGroup { attention_group_id })
        }
        CreationTrigger::CoordinatorCandidate { candidate_id } => {
            Variant::CoordinatorCandidate(proto::WorkRecordCreationTriggerCoordinatorCandidate { candidate_id })
        }
        CreationTrigger::GatekeeperAction { gatekeeper_event_id } => {
            Variant::GatekeeperAction(proto::WorkRecordCreationTriggerGatekeeperAction { gatekeeper_event_id })
        }
        CreationTrigger::PreservedRevision {
            revision_id,
            chain_root_id,
        } => Variant::PreservedRevision(proto::WorkRecordCreationTriggerPreservedRevision {
            revision_id,
            chain_root_id,
        }),
        CreationTrigger::StandingMergeRequest { pr } => {
            Variant::StandingMergeRequest(proto::WorkRecordCreationTriggerStandingMergeRequest {
                pr: Some(trigger_pull_request_to_proto(pr)),
            })
        }
        CreationTrigger::DeferredScope {
            origin_work_item_id,
            proposal_id,
        } => Variant::DeferredScope(proto::WorkRecordCreationTriggerDeferredScope {
            origin_work_item_id,
            proposal_id,
        }),
        CreationTrigger::PrerequisiteSplit {
            step,
            origin_work_item_id,
            proposal_id,
        } => Variant::PrerequisiteSplit(proto::WorkRecordCreationTriggerPrerequisiteSplit {
            step: trigger_split_step_to_proto(step) as i32,
            origin_work_item_id,
            proposal_id,
        }),
        CreationTrigger::CommentFeedback {
            comment_series_id,
            artifact_kind,
            artifact_id,
        } => Variant::CommentFeedback(proto::WorkRecordCreationTriggerCommentFeedback {
            comment_series_id,
            artifact_kind,
            artifact_id,
        }),
        CreationTrigger::Progression {
            action,
            source_work_item_id,
        } => Variant::Progression(proto::WorkRecordCreationTriggerProgression {
            action,
            source_work_item_id,
        }),
        CreationTrigger::FlagCleanup { flag } => {
            Variant::FlagCleanup(proto::WorkRecordCreationTriggerFlagCleanup { flag })
        }
        CreationTrigger::ExternalTrackerImport {
            tracker_kind,
            canonical_id,
            url,
        } => Variant::ExternalTrackerImport(proto::WorkRecordCreationTriggerExternalTrackerImport {
            tracker_kind,
            canonical_id,
            url,
        }),
        CreationTrigger::IdeaGraduation { idea_id } => {
            Variant::IdeaGraduation(proto::WorkRecordCreationTriggerIdeaGraduation { idea_id })
        }
    };
    proto::WorkRecordCreationTrigger { variant: Some(variant) }
}

pub(super) fn creation_trigger_from_proto(
    value: proto::WorkRecordCreationTrigger,
) -> Result<CreationTrigger, ConvertError> {
    use proto::work_record_creation_trigger::Variant;
    let variant = value
        .variant
        .ok_or(ConvertError::MissingField("work_record_creation_trigger.variant"))?;
    Ok(match variant {
        Variant::DirectRequest(proto::WorkRecordCreationTriggerDirectRequest { actor, created_via }) => {
            CreationTrigger::DirectRequest { actor, created_via }
        }
        Variant::ApprovedDesignPlan(proto::WorkRecordCreationTriggerApprovedDesignPlan {
            design_task_id,
            plan_proposal_id,
            approved_by,
            approved_at,
            design_doc,
            planner_run_id,
        }) => CreationTrigger::ApprovedDesignPlan {
            design_task_id,
            plan_proposal_id,
            approved_by,
            approved_at,
            design_doc: design_doc.map(trigger_doc_from_proto).transpose()?,
            planner_run_id,
        },
        Variant::StoredDesignPlan(proto::WorkRecordCreationTriggerStoredDesignPlan {
            design_task_id,
            plan_proposal_id,
            design_doc,
            planner_run_id,
        }) => CreationTrigger::StoredDesignPlan {
            design_task_id,
            plan_proposal_id,
            design_doc: design_doc.map(trigger_doc_from_proto).transpose()?,
            planner_run_id,
        },
        Variant::DesignPlanner(proto::WorkRecordCreationTriggerDesignPlanner {
            design_task_id,
            planner_run_id,
            design_doc,
        }) => CreationTrigger::DesignPlanner {
            design_task_id,
            planner_run_id,
            design_doc: design_doc.map(trigger_doc_from_proto).transpose()?,
        },
        Variant::ProjectDesignSeed(proto::WorkRecordCreationTriggerProjectDesignSeed { project_id }) => {
            CreationTrigger::ProjectDesignSeed { project_id }
        }
        Variant::ProjectPlanRecovery(proto::WorkRecordCreationTriggerProjectPlanRecovery { project_id }) => {
            CreationTrigger::ProjectPlanRecovery { project_id }
        }
        Variant::DesignPostmortem(proto::WorkRecordCreationTriggerDesignPostmortem { project_id }) => {
            CreationTrigger::DesignPostmortem { project_id }
        }
        Variant::PostmortemFollowup(proto::WorkRecordCreationTriggerPostmortemFollowup {
            postmortem_task_id,
            project_id,
        }) => CreationTrigger::PostmortemFollowup {
            postmortem_task_id,
            project_id,
        },
        Variant::AutomationRun(proto::WorkRecordCreationTriggerAutomationRun { automation_id }) => {
            CreationTrigger::AutomationRun { automation_id }
        }
        Variant::MergeConflict(proto::WorkRecordCreationTriggerMergeConflict {
            pr,
            conflict_attempt_id,
        }) => CreationTrigger::MergeConflict {
            pr: trigger_pull_request_from_proto(pr.ok_or(ConvertError::MissingField("pr"))?)?,
            conflict_attempt_id,
        },
        Variant::CiFailure(proto::WorkRecordCreationTriggerCiFailure {
            pr,
            remediation_id,
            head_sha,
            build,
        }) => CreationTrigger::CiFailure {
            pr: trigger_pull_request_from_proto(pr.ok_or(ConvertError::MissingField("pr"))?)?,
            remediation_id,
            head_sha,
            build: build.map(trigger_ci_build_from_proto).transpose()?,
        },
        Variant::ReviewFindings(proto::WorkRecordCreationTriggerReviewFindings {
            pr,
            review_batch_id,
            proposal_id,
            review_run_id,
            post_merge,
        }) => CreationTrigger::ReviewFindings {
            pr: trigger_pull_request_from_proto(pr.ok_or(ConvertError::MissingField("pr"))?)?,
            review_batch_id,
            proposal_id,
            review_run_id,
            post_merge,
        },
        Variant::ReviewScopeGate(proto::WorkRecordCreationTriggerReviewScopeGate {
            pr,
            review_batch_id,
            proposal_id,
        }) => CreationTrigger::ReviewScopeGate {
            pr: trigger_pull_request_from_proto(pr.ok_or(ConvertError::MissingField("pr"))?)?,
            review_batch_id,
            proposal_id,
        },
        Variant::WorkerFollowupProposal(proto::WorkRecordCreationTriggerWorkerFollowupProposal {
            proposal_id,
            origin_work_item_id,
        }) => CreationTrigger::WorkerFollowupProposal {
            proposal_id,
            origin_work_item_id,
        },
        Variant::AnsweredQuestionGroup(proto::WorkRecordCreationTriggerAnsweredQuestionGroup {
            attention_group_id,
        }) => CreationTrigger::AnsweredQuestionGroup { attention_group_id },
        Variant::CoordinatorCandidate(proto::WorkRecordCreationTriggerCoordinatorCandidate { candidate_id }) => {
            CreationTrigger::CoordinatorCandidate { candidate_id }
        }
        Variant::GatekeeperAction(proto::WorkRecordCreationTriggerGatekeeperAction { gatekeeper_event_id }) => {
            CreationTrigger::GatekeeperAction { gatekeeper_event_id }
        }
        Variant::PreservedRevision(proto::WorkRecordCreationTriggerPreservedRevision {
            revision_id,
            chain_root_id,
        }) => CreationTrigger::PreservedRevision {
            revision_id,
            chain_root_id,
        },
        Variant::StandingMergeRequest(proto::WorkRecordCreationTriggerStandingMergeRequest { pr }) => {
            CreationTrigger::StandingMergeRequest {
                pr: trigger_pull_request_from_proto(pr.ok_or(ConvertError::MissingField("pr"))?)?,
            }
        }
        Variant::DeferredScope(proto::WorkRecordCreationTriggerDeferredScope {
            origin_work_item_id,
            proposal_id,
        }) => CreationTrigger::DeferredScope {
            origin_work_item_id,
            proposal_id,
        },
        Variant::PrerequisiteSplit(proto::WorkRecordCreationTriggerPrerequisiteSplit {
            step,
            origin_work_item_id,
            proposal_id,
        }) => CreationTrigger::PrerequisiteSplit {
            step: trigger_split_step_from_proto(step)?,
            origin_work_item_id,
            proposal_id,
        },
        Variant::CommentFeedback(proto::WorkRecordCreationTriggerCommentFeedback {
            comment_series_id,
            artifact_kind,
            artifact_id,
        }) => CreationTrigger::CommentFeedback {
            comment_series_id,
            artifact_kind,
            artifact_id,
        },
        Variant::Progression(proto::WorkRecordCreationTriggerProgression {
            action,
            source_work_item_id,
        }) => CreationTrigger::Progression {
            action,
            source_work_item_id,
        },
        Variant::FlagCleanup(proto::WorkRecordCreationTriggerFlagCleanup { flag }) => {
            CreationTrigger::FlagCleanup { flag }
        }
        Variant::ExternalTrackerImport(proto::WorkRecordCreationTriggerExternalTrackerImport {
            tracker_kind,
            canonical_id,
            url,
        }) => CreationTrigger::ExternalTrackerImport {
            tracker_kind,
            canonical_id,
            url,
        },
        Variant::IdeaGraduation(proto::WorkRecordCreationTriggerIdeaGraduation { idea_id }) => {
            CreationTrigger::IdeaGraduation { idea_id }
        }
    })
}

pub(super) fn trigger_doc_to_proto(value: TriggerDoc) -> proto::WorkRecordTriggerDoc {
    let TriggerDoc {
        repo_remote_url,
        path,
        git_ref,
    } = value;
    proto::WorkRecordTriggerDoc {
        repo_remote_url,
        path,
        git_ref,
    }
}

pub(super) fn trigger_doc_from_proto(value: proto::WorkRecordTriggerDoc) -> Result<TriggerDoc, ConvertError> {
    let proto::WorkRecordTriggerDoc {
        repo_remote_url,
        path,
        git_ref,
    } = value;
    Ok(TriggerDoc {
        repo_remote_url,
        path,
        git_ref,
    })
}

pub(super) fn trigger_pull_request_to_proto(value: TriggerPullRequest) -> proto::WorkRecordTriggerPullRequest {
    let TriggerPullRequest { url, number, repo } = value;
    proto::WorkRecordTriggerPullRequest { url, number, repo }
}

pub(super) fn trigger_pull_request_from_proto(
    value: proto::WorkRecordTriggerPullRequest,
) -> Result<TriggerPullRequest, ConvertError> {
    let proto::WorkRecordTriggerPullRequest { url, number, repo } = value;
    Ok(TriggerPullRequest { url, number, repo })
}

pub(super) fn trigger_ci_build_to_proto(value: TriggerCiBuild) -> proto::WorkRecordTriggerCiBuild {
    let TriggerCiBuild { number, url } = value;
    proto::WorkRecordTriggerCiBuild { number, url }
}

pub(super) fn trigger_ci_build_from_proto(
    value: proto::WorkRecordTriggerCiBuild,
) -> Result<TriggerCiBuild, ConvertError> {
    let proto::WorkRecordTriggerCiBuild { number, url } = value;
    Ok(TriggerCiBuild { number, url })
}

proto_enum!(
    trigger_split_step_to_proto,
    trigger_split_step_from_proto,
    TriggerSplitStep,
    WorkRecordTriggerSplitStep,
    [FileLimitSplit, Prerequisite, Continuation]
);
