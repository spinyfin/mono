//! Lossless conversions between `boss_protocol` execution, run, audit, and
//! worker-proposal types and the `boss.client.v1.RunsService` protobuf messages.

use std::collections::{BTreeMap, HashMap};

use boss_protocol::{
    BranchNaming, DriverRuntimeState, ExecutionExperiments, ExecutionKind, ExecutionStatus, ExperimentApplication,
    ExperimentFamily, ExperimentLaunch, FamilyEnrolmentStatus, FamilyExperiment, ProposalDecider, ProposalKind,
    ProposalState, TaskFieldAuditRow, WorkExecution, WorkRun, WorkerProposal,
};
use boss_protocol_client_operator::v1 as proto;

use crate::{ConvertError, effort_from_proto, effort_to_proto};

fn execution_kind_to_proto(value: &ExecutionKind) -> proto::ExecutionKind {
    match value {
        ExecutionKind::AnswerAgent => proto::ExecutionKind::AnswerAgent,
        ExecutionKind::AutomationTriage => proto::ExecutionKind::AutomationTriage,
        ExecutionKind::ChoreImplementation => proto::ExecutionKind::ChoreImplementation,
        ExecutionKind::CiRemediation => proto::ExecutionKind::CiRemediation,
        ExecutionKind::ConflictResolution => proto::ExecutionKind::ConflictResolution,
        ExecutionKind::InvestigationImplementation => proto::ExecutionKind::InvestigationImplementation,
        ExecutionKind::PrReview => proto::ExecutionKind::PrReview,
        ExecutionKind::PrReviewGuide => proto::ExecutionKind::PrReviewGuide,
        ExecutionKind::ProductDesign => proto::ExecutionKind::ProductDesign,
        ExecutionKind::ProjectDesign => proto::ExecutionKind::ProjectDesign,
        ExecutionKind::Progression => proto::ExecutionKind::Progression,
        ExecutionKind::RevisionImplementation => proto::ExecutionKind::RevisionImplementation,
        ExecutionKind::TaskImplementation => proto::ExecutionKind::TaskImplementation,
    }
}

fn execution_kind_from_proto(value: i32) -> Result<ExecutionKind, ConvertError> {
    match proto::ExecutionKind::try_from(value) {
        Ok(proto::ExecutionKind::AnswerAgent) => Ok(ExecutionKind::AnswerAgent),
        Ok(proto::ExecutionKind::AutomationTriage) => Ok(ExecutionKind::AutomationTriage),
        Ok(proto::ExecutionKind::ChoreImplementation) => Ok(ExecutionKind::ChoreImplementation),
        Ok(proto::ExecutionKind::CiRemediation) => Ok(ExecutionKind::CiRemediation),
        Ok(proto::ExecutionKind::ConflictResolution) => Ok(ExecutionKind::ConflictResolution),
        Ok(proto::ExecutionKind::InvestigationImplementation) => Ok(ExecutionKind::InvestigationImplementation),
        Ok(proto::ExecutionKind::PrReview) => Ok(ExecutionKind::PrReview),
        Ok(proto::ExecutionKind::PrReviewGuide) => Ok(ExecutionKind::PrReviewGuide),
        Ok(proto::ExecutionKind::ProductDesign) => Ok(ExecutionKind::ProductDesign),
        Ok(proto::ExecutionKind::ProjectDesign) => Ok(ExecutionKind::ProjectDesign),
        Ok(proto::ExecutionKind::Progression) => Ok(ExecutionKind::Progression),
        Ok(proto::ExecutionKind::RevisionImplementation) => Ok(ExecutionKind::RevisionImplementation),
        Ok(proto::ExecutionKind::TaskImplementation) => Ok(ExecutionKind::TaskImplementation),
        Ok(proto::ExecutionKind::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "ExecutionKind",
            value,
        }),
    }
}

pub(crate) fn execution_status_to_proto(value: &ExecutionStatus) -> proto::ExecutionStatus {
    match value {
        ExecutionStatus::Queued => proto::ExecutionStatus::Queued,
        ExecutionStatus::Ready => proto::ExecutionStatus::Ready,
        ExecutionStatus::WaitingDependency => proto::ExecutionStatus::WaitingDependency,
        ExecutionStatus::Claimed => proto::ExecutionStatus::Claimed,
        ExecutionStatus::Running => proto::ExecutionStatus::Running,
        ExecutionStatus::WaitingHuman => proto::ExecutionStatus::WaitingHuman,
        ExecutionStatus::WaitingReview => proto::ExecutionStatus::WaitingReview,
        ExecutionStatus::WaitingMerge => proto::ExecutionStatus::WaitingMerge,
        ExecutionStatus::Completed => proto::ExecutionStatus::Completed,
        ExecutionStatus::Failed => proto::ExecutionStatus::Failed,
        ExecutionStatus::Abandoned => proto::ExecutionStatus::Abandoned,
        ExecutionStatus::Cancelled => proto::ExecutionStatus::Cancelled,
        ExecutionStatus::Orphaned => proto::ExecutionStatus::Orphaned,
    }
}

pub(crate) fn execution_status_from_proto(value: i32) -> Result<ExecutionStatus, ConvertError> {
    match proto::ExecutionStatus::try_from(value) {
        Ok(proto::ExecutionStatus::Queued) => Ok(ExecutionStatus::Queued),
        Ok(proto::ExecutionStatus::Ready) => Ok(ExecutionStatus::Ready),
        Ok(proto::ExecutionStatus::WaitingDependency) => Ok(ExecutionStatus::WaitingDependency),
        Ok(proto::ExecutionStatus::Claimed) => Ok(ExecutionStatus::Claimed),
        Ok(proto::ExecutionStatus::Running) => Ok(ExecutionStatus::Running),
        Ok(proto::ExecutionStatus::WaitingHuman) => Ok(ExecutionStatus::WaitingHuman),
        Ok(proto::ExecutionStatus::WaitingReview) => Ok(ExecutionStatus::WaitingReview),
        Ok(proto::ExecutionStatus::WaitingMerge) => Ok(ExecutionStatus::WaitingMerge),
        Ok(proto::ExecutionStatus::Completed) => Ok(ExecutionStatus::Completed),
        Ok(proto::ExecutionStatus::Failed) => Ok(ExecutionStatus::Failed),
        Ok(proto::ExecutionStatus::Abandoned) => Ok(ExecutionStatus::Abandoned),
        Ok(proto::ExecutionStatus::Cancelled) => Ok(ExecutionStatus::Cancelled),
        Ok(proto::ExecutionStatus::Orphaned) => Ok(ExecutionStatus::Orphaned),
        Ok(proto::ExecutionStatus::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "ExecutionStatus",
            value,
        }),
    }
}

fn branch_naming_to_proto(value: &BranchNaming) -> proto::BranchNaming {
    let kind = match value {
        BranchNaming::BossExecPrefix => proto::branch_naming::Kind::BossExecPrefix(true),
        BranchNaming::OpaqueHash => proto::branch_naming::Kind::OpaqueHash(true),
        BranchNaming::CustomPrefix { prefix } => proto::branch_naming::Kind::CustomPrefix(prefix.clone()),
    };
    proto::BranchNaming { kind: Some(kind) }
}

fn branch_naming_from_proto(value: proto::BranchNaming) -> Result<BranchNaming, ConvertError> {
    match value.kind {
        Some(proto::branch_naming::Kind::BossExecPrefix(_)) => Ok(BranchNaming::BossExecPrefix),
        Some(proto::branch_naming::Kind::OpaqueHash(_)) => Ok(BranchNaming::OpaqueHash),
        Some(proto::branch_naming::Kind::CustomPrefix(prefix)) => Ok(BranchNaming::CustomPrefix { prefix }),
        None => Err(ConvertError::MissingField("branch_naming.kind")),
    }
}

fn family_status_to_proto(value: FamilyEnrolmentStatus) -> proto::FamilyEnrolmentStatus {
    match value {
        FamilyEnrolmentStatus::Enrolled => proto::FamilyEnrolmentStatus::Enrolled,
        FamilyEnrolmentStatus::Mixed => proto::FamilyEnrolmentStatus::Mixed,
        FamilyEnrolmentStatus::Stopped => proto::FamilyEnrolmentStatus::Stopped,
        FamilyEnrolmentStatus::NotEnrolled => proto::FamilyEnrolmentStatus::NotEnrolled,
        FamilyEnrolmentStatus::NotApplicable => proto::FamilyEnrolmentStatus::NotApplicable,
        FamilyEnrolmentStatus::NotRecorded => proto::FamilyEnrolmentStatus::NotRecorded,
    }
}

fn family_status_from_proto(value: i32) -> Result<FamilyEnrolmentStatus, ConvertError> {
    match proto::FamilyEnrolmentStatus::try_from(value) {
        Ok(proto::FamilyEnrolmentStatus::Enrolled) => Ok(FamilyEnrolmentStatus::Enrolled),
        Ok(proto::FamilyEnrolmentStatus::Mixed) => Ok(FamilyEnrolmentStatus::Mixed),
        Ok(proto::FamilyEnrolmentStatus::Stopped) => Ok(FamilyEnrolmentStatus::Stopped),
        Ok(proto::FamilyEnrolmentStatus::NotEnrolled) => Ok(FamilyEnrolmentStatus::NotEnrolled),
        Ok(proto::FamilyEnrolmentStatus::NotApplicable) => Ok(FamilyEnrolmentStatus::NotApplicable),
        Ok(proto::FamilyEnrolmentStatus::NotRecorded) => Ok(FamilyEnrolmentStatus::NotRecorded),
        Ok(proto::FamilyEnrolmentStatus::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "FamilyEnrolmentStatus",
            value,
        }),
    }
}

pub(crate) fn experiment_arms_to_proto(arms: &BTreeMap<String, String>) -> proto::ExperimentArms {
    proto::ExperimentArms {
        entries: arms.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
    }
}

pub(crate) fn experiment_arms_from_proto(arms: proto::ExperimentArms) -> BTreeMap<String, String> {
    arms.entries.into_iter().collect()
}

pub(crate) fn experiment_applications_to_proto(
    applications: &BTreeMap<String, ExperimentApplication>,
) -> HashMap<String, proto::ExperimentApplication> {
    applications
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
        .collect()
}

pub(crate) fn experiment_applications_from_proto(
    applications: HashMap<String, proto::ExperimentApplication>,
) -> BTreeMap<String, ExperimentApplication> {
    applications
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
        .collect()
}

pub(crate) fn experiments_to_proto(value: &ExecutionExperiments) -> proto::ExecutionExperiments {
    proto::ExecutionExperiments {
        arms: value.arms.as_ref().map(experiment_arms_to_proto),
        launch: value.launch.as_ref().map(|launch| proto::ExperimentLaunch {
            launch_id: launch.launch_id,
            applications: experiment_applications_to_proto(&launch.applications),
        }),
        family: value.family.as_ref().map(|family| proto::ExperimentFamily {
            root_id: family.root_id.clone(),
            report_eligible: family.report_eligible,
            first_execution_id: family.first_execution_id.clone(),
            first_launch_arms: family.first_launch_arms.as_ref().map(experiment_arms_to_proto),
            experiments: family
                .experiments
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        proto::FamilyExperiment {
                            status: family_status_to_proto(v.status) as i32,
                            counted_arm: v.counted_arm.clone(),
                        },
                    )
                })
                .collect(),
            unlisted_status: family_status_to_proto(family.unlisted_status) as i32,
        }),
    }
}

pub(crate) fn experiments_from_proto(value: proto::ExecutionExperiments) -> Result<ExecutionExperiments, ConvertError> {
    let arms = value.arms.map(experiment_arms_from_proto);
    let launch = value.launch.map(|launch| ExperimentLaunch {
        launch_id: launch.launch_id,
        applications: experiment_applications_from_proto(launch.applications),
    });
    let family = value
        .family
        .map(|family| {
            let experiments = family
                .experiments
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        k,
                        FamilyExperiment {
                            status: family_status_from_proto(v.status)?,
                            counted_arm: v.counted_arm,
                        },
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, ConvertError>>()?;
            Ok::<_, ConvertError>(ExperimentFamily {
                root_id: family.root_id,
                report_eligible: family.report_eligible,
                first_execution_id: family.first_execution_id,
                first_launch_arms: family.first_launch_arms.map(experiment_arms_from_proto),
                experiments,
                unlisted_status: family_status_from_proto(family.unlisted_status)?,
            })
        })
        .transpose()?;
    Ok(ExecutionExperiments { arms, launch, family })
}

pub fn work_execution_to_proto(value: &WorkExecution) -> proto::WorkExecution {
    let driver_runtime_state_json = value
        .driver_runtime_state
        .as_ref()
        .map(|state| serde_json::to_string(state.as_value()).expect("DriverRuntimeState JSON value serializes"));
    proto::WorkExecution {
        experiments: Some(experiments_to_proto(&value.experiments)),
        id: value.id.clone(),
        work_item_id: value.work_item_id.clone(),
        owning_task_id: value.owning_task_id.clone(),
        driver: value.driver.clone(),
        model: value.model.clone(),
        effort_level: value.effort_level.map(|effort| effort_to_proto(effort) as i32),
        allow_dirty: value.allow_dirty,
        branch_naming: Some(branch_naming_to_proto(&value.branch_naming)),
        created_at: value.created_at.clone(),
        kind: execution_kind_to_proto(&value.kind) as i32,
        pre_start_failure_count: value.pre_start_failure_count,
        last_error: value.last_error.clone(),
        superseded_by_pr: value.superseded_by_pr.clone(),
        host_id: value.host_id.clone(),
        dispatch_wait_blocker_id: value.dispatch_wait_blocker_id.clone(),
        created_via: value.created_via.clone(),
        launch_failed: value.launch_failed,
        force_launched: value.force_launched,
        operator_forced_admission: value.operator_forced_admission,
        progression_disposition: value.progression_disposition.clone(),
        prefer_is_soft: value.prefer_is_soft,
        priority: value.priority,
        repo_remote_url: value.repo_remote_url.clone(),
        status: execution_status_to_proto(&value.status) as i32,
        transient_failure_count: value.transient_failure_count,
        completion_source: value.completion_source.clone(),
        cube_lease_id: value.cube_lease_id.clone(),
        cube_repo_id: value.cube_repo_id.clone(),
        cube_workspace_id: value.cube_workspace_id.clone(),
        dispatch_not_before: value.dispatch_not_before.clone(),
        dispatch_wait_reason: value.dispatch_wait_reason.clone(),
        dispatch_wait_since: value.dispatch_wait_since.clone(),
        driver_runtime_state_json,
        finished_at: value.finished_at.clone(),
        pr_head_before: value.pr_head_before.clone(),
        pr_head_after: value.pr_head_after.clone(),
        pr_url: value.pr_url.clone(),
        preferred_workspace_id: value.preferred_workspace_id.clone(),
        started_at: value.started_at.clone(),
        worker_branch_prefix: value.worker_branch_prefix.clone(),
        workspace_path: value.workspace_path.clone(),
    }
}

pub fn work_execution_from_proto(value: proto::WorkExecution) -> Result<WorkExecution, ConvertError> {
    let driver_runtime_state = value
        .driver_runtime_state_json
        .map(|raw| {
            serde_json::from_str(&raw)
                .map(DriverRuntimeState::new)
                .map_err(|error| ConvertError::InvalidJson {
                    field: "driver_runtime_state_json",
                    message: error.to_string(),
                })
        })
        .transpose()?;
    Ok(WorkExecution {
        experiments: Box::new(
            value
                .experiments
                .map(experiments_from_proto)
                .transpose()?
                .unwrap_or_default(),
        ),
        id: value.id,
        work_item_id: value.work_item_id,
        owning_task_id: value.owning_task_id,
        driver: value.driver,
        model: value.model,
        effort_level: value.effort_level.map(effort_from_proto).transpose()?,
        allow_dirty: value.allow_dirty,
        branch_naming: branch_naming_from_proto(
            value.branch_naming.ok_or(ConvertError::MissingField("branch_naming"))?,
        )?,
        created_at: value.created_at,
        kind: execution_kind_from_proto(value.kind)?,
        pre_start_failure_count: value.pre_start_failure_count,
        last_error: value.last_error,
        superseded_by_pr: value.superseded_by_pr,
        host_id: value.host_id,
        dispatch_wait_blocker_id: value.dispatch_wait_blocker_id,
        created_via: value.created_via,
        launch_failed: value.launch_failed,
        force_launched: value.force_launched,
        operator_forced_admission: value.operator_forced_admission,
        progression_disposition: value.progression_disposition,
        prefer_is_soft: value.prefer_is_soft,
        priority: value.priority,
        repo_remote_url: value.repo_remote_url,
        status: execution_status_from_proto(value.status)?,
        transient_failure_count: value.transient_failure_count,
        completion_source: value.completion_source,
        cube_lease_id: value.cube_lease_id,
        cube_repo_id: value.cube_repo_id,
        cube_workspace_id: value.cube_workspace_id,
        dispatch_not_before: value.dispatch_not_before,
        dispatch_wait_reason: value.dispatch_wait_reason,
        dispatch_wait_since: value.dispatch_wait_since,
        driver_runtime_state,
        finished_at: value.finished_at,
        pr_head_before: value.pr_head_before,
        pr_head_after: value.pr_head_after,
        pr_url: value.pr_url,
        preferred_workspace_id: value.preferred_workspace_id,
        started_at: value.started_at,
        worker_branch_prefix: value.worker_branch_prefix,
        workspace_path: value.workspace_path,
    })
}

pub fn work_run_to_proto(value: &WorkRun) -> proto::WorkRun {
    proto::WorkRun {
        persona: value.persona.clone(),
        id: value.id.clone(),
        agent_id: value.agent_id.clone(),
        execution_id: value.execution_id.clone(),
        created_at: value.created_at.clone(),
        status: value.status.clone(),
        artifacts_path: value.artifacts_path.clone(),
        error_text: value.error_text.clone(),
        finished_at: value.finished_at.clone(),
        result_summary: value.result_summary.clone(),
        started_at: value.started_at.clone(),
        transcript_path: value.transcript_path.clone(),
    }
}

pub fn work_run_from_proto(value: proto::WorkRun) -> WorkRun {
    WorkRun {
        persona: value.persona,
        id: value.id,
        agent_id: value.agent_id,
        execution_id: value.execution_id,
        created_at: value.created_at,
        status: value.status,
        artifacts_path: value.artifacts_path,
        error_text: value.error_text,
        finished_at: value.finished_at,
        result_summary: value.result_summary,
        started_at: value.started_at,
        transcript_path: value.transcript_path,
    }
}

pub fn task_field_audit_row_to_proto(value: &TaskFieldAuditRow) -> proto::TaskFieldAuditRow {
    proto::TaskFieldAuditRow {
        property: value.property.clone(),
        old_value: value.old_value.clone(),
        new_value: value.new_value.clone(),
        actor: value.actor.clone(),
        basis: value.basis.clone(),
        changed_at: value.changed_at.clone(),
        age_is_lower_bound: value.age_is_lower_bound,
        reason_code: value.reason_code.clone(),
        detail: value.detail.clone(),
        operation_id: value.operation_id.clone(),
        execution_id: value.execution_id.clone(),
        failure_stamp: value.failure_stamp.clone(),
        failure_error: value.failure_error.clone(),
        execution_ever_ran: value.execution_ever_ran,
        item_ever_ran: value.item_ever_ran,
    }
}

pub fn task_field_audit_row_from_proto(value: proto::TaskFieldAuditRow) -> TaskFieldAuditRow {
    TaskFieldAuditRow {
        property: value.property,
        old_value: value.old_value,
        new_value: value.new_value,
        actor: value.actor,
        basis: value.basis,
        changed_at: value.changed_at,
        age_is_lower_bound: value.age_is_lower_bound,
        reason_code: value.reason_code,
        detail: value.detail,
        operation_id: value.operation_id,
        execution_id: value.execution_id,
        failure_stamp: value.failure_stamp,
        failure_error: value.failure_error,
        execution_ever_ran: value.execution_ever_ran,
        item_ever_ran: value.item_ever_ran,
    }
}

pub fn proposal_kind_to_proto(value: ProposalKind) -> proto::ProposalKind {
    match value {
        ProposalKind::Attention => proto::ProposalKind::Attention,
        ProposalKind::EffortEscalation => proto::ProposalKind::EffortEscalation,
        ProposalKind::Blocked => proto::ProposalKind::Blocked,
        ProposalKind::DeferredScope => proto::ProposalKind::DeferredScope,
        ProposalKind::FollowupTask => proto::ProposalKind::FollowupTask,
        ProposalKind::DesignQuestion => proto::ProposalKind::DesignQuestion,
        ProposalKind::AutomationOutcome => proto::ProposalKind::AutomationOutcome,
        ProposalKind::PrCreated => proto::ProposalKind::PrCreated,
        ProposalKind::ProjectPlan => proto::ProposalKind::ProjectPlan,
        ProposalKind::ReviewGuide => proto::ProposalKind::ReviewGuide,
        ProposalKind::ReviewReport => proto::ProposalKind::ReviewReport,
        ProposalKind::ReviewVerdict => proto::ProposalKind::ReviewVerdict,
        ProposalKind::FindingDisposition => proto::ProposalKind::FindingDisposition,
        ProposalKind::FindingDecision => proto::ProposalKind::FindingDecision,
        ProposalKind::ReviewOutcomes => proto::ProposalKind::ReviewOutcomes,
        ProposalKind::RunDone => proto::ProposalKind::RunDone,
        ProposalKind::Wait => proto::ProposalKind::Wait,
        ProposalKind::Revise => proto::ProposalKind::Revise,
        ProposalKind::SupersedeRevision => proto::ProposalKind::SupersedeRevision,
        ProposalKind::Precursor => proto::ProposalKind::Precursor,
        ProposalKind::Depend => proto::ProposalKind::Depend,
        ProposalKind::Undepend => proto::ProposalKind::Undepend,
        ProposalKind::Redispatch => proto::ProposalKind::Redispatch,
        ProposalKind::ClearSignal => proto::ProposalKind::ClearSignal,
        ProposalKind::ArchiveRevision => proto::ProposalKind::ArchiveRevision,
        ProposalKind::Unblock => proto::ProposalKind::Unblock,
        ProposalKind::MergeIntentReview => proto::ProposalKind::MergeIntentReview,
    }
}

pub fn proposal_kind_from_proto(value: i32) -> Result<ProposalKind, ConvertError> {
    match proto::ProposalKind::try_from(value) {
        Ok(proto::ProposalKind::Attention) => Ok(ProposalKind::Attention),
        Ok(proto::ProposalKind::EffortEscalation) => Ok(ProposalKind::EffortEscalation),
        Ok(proto::ProposalKind::Blocked) => Ok(ProposalKind::Blocked),
        Ok(proto::ProposalKind::DeferredScope) => Ok(ProposalKind::DeferredScope),
        Ok(proto::ProposalKind::FollowupTask) => Ok(ProposalKind::FollowupTask),
        Ok(proto::ProposalKind::DesignQuestion) => Ok(ProposalKind::DesignQuestion),
        Ok(proto::ProposalKind::AutomationOutcome) => Ok(ProposalKind::AutomationOutcome),
        Ok(proto::ProposalKind::PrCreated) => Ok(ProposalKind::PrCreated),
        Ok(proto::ProposalKind::ProjectPlan) => Ok(ProposalKind::ProjectPlan),
        Ok(proto::ProposalKind::ReviewGuide) => Ok(ProposalKind::ReviewGuide),
        Ok(proto::ProposalKind::ReviewReport) => Ok(ProposalKind::ReviewReport),
        Ok(proto::ProposalKind::ReviewVerdict) => Ok(ProposalKind::ReviewVerdict),
        Ok(proto::ProposalKind::FindingDisposition) => Ok(ProposalKind::FindingDisposition),
        Ok(proto::ProposalKind::FindingDecision) => Ok(ProposalKind::FindingDecision),
        Ok(proto::ProposalKind::ReviewOutcomes) => Ok(ProposalKind::ReviewOutcomes),
        Ok(proto::ProposalKind::RunDone) => Ok(ProposalKind::RunDone),
        Ok(proto::ProposalKind::Wait) => Ok(ProposalKind::Wait),
        Ok(proto::ProposalKind::Revise) => Ok(ProposalKind::Revise),
        Ok(proto::ProposalKind::SupersedeRevision) => Ok(ProposalKind::SupersedeRevision),
        Ok(proto::ProposalKind::Precursor) => Ok(ProposalKind::Precursor),
        Ok(proto::ProposalKind::Depend) => Ok(ProposalKind::Depend),
        Ok(proto::ProposalKind::Undepend) => Ok(ProposalKind::Undepend),
        Ok(proto::ProposalKind::Redispatch) => Ok(ProposalKind::Redispatch),
        Ok(proto::ProposalKind::ClearSignal) => Ok(ProposalKind::ClearSignal),
        Ok(proto::ProposalKind::ArchiveRevision) => Ok(ProposalKind::ArchiveRevision),
        Ok(proto::ProposalKind::Unblock) => Ok(ProposalKind::Unblock),
        Ok(proto::ProposalKind::MergeIntentReview) => Ok(ProposalKind::MergeIntentReview),
        Ok(proto::ProposalKind::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "ProposalKind",
            value,
        }),
    }
}

pub fn proposal_state_to_proto(value: ProposalState) -> proto::ProposalState {
    match value {
        ProposalState::Proposed => proto::ProposalState::Proposed,
        ProposalState::Applied => proto::ProposalState::Applied,
        ProposalState::Rejected => proto::ProposalState::Rejected,
        ProposalState::Superseded => proto::ProposalState::Superseded,
        ProposalState::Expired => proto::ProposalState::Expired,
    }
}

pub fn proposal_state_from_proto(value: i32) -> Result<ProposalState, ConvertError> {
    match proto::ProposalState::try_from(value) {
        Ok(proto::ProposalState::Proposed) => Ok(ProposalState::Proposed),
        Ok(proto::ProposalState::Applied) => Ok(ProposalState::Applied),
        Ok(proto::ProposalState::Rejected) => Ok(ProposalState::Rejected),
        Ok(proto::ProposalState::Superseded) => Ok(ProposalState::Superseded),
        Ok(proto::ProposalState::Expired) => Ok(ProposalState::Expired),
        Ok(proto::ProposalState::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "ProposalState",
            value,
        }),
    }
}

fn proposal_decider_to_proto(value: ProposalDecider) -> proto::ProposalDecider {
    match value {
        ProposalDecider::Policy => proto::ProposalDecider::Policy,
        ProposalDecider::Coordinator => proto::ProposalDecider::Coordinator,
        ProposalDecider::Human => proto::ProposalDecider::Human,
    }
}

fn proposal_decider_from_proto(value: i32) -> Result<ProposalDecider, ConvertError> {
    match proto::ProposalDecider::try_from(value) {
        Ok(proto::ProposalDecider::Policy) => Ok(ProposalDecider::Policy),
        Ok(proto::ProposalDecider::Coordinator) => Ok(ProposalDecider::Coordinator),
        Ok(proto::ProposalDecider::Human) => Ok(ProposalDecider::Human),
        Ok(proto::ProposalDecider::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "ProposalDecider",
            value,
        }),
    }
}

pub fn worker_proposal_to_proto(value: &WorkerProposal) -> proto::WorkerProposal {
    proto::WorkerProposal {
        id: value.id.clone(),
        execution_id: value.execution_id.clone(),
        created_at: value.created_at.clone(),
        idempotency_key: value.idempotency_key.clone(),
        kind: proposal_kind_to_proto(value.kind) as i32,
        payload_json: value.payload_json.clone(),
        state: proposal_state_to_proto(value.state) as i32,
        applied_ref: value.applied_ref.clone(),
        decided_at: value.decided_at.clone(),
        decided_by: value.decided_by.map(|d| proposal_decider_to_proto(d) as i32),
        decision_reason: value.decision_reason.clone(),
        work_item_id: value.work_item_id.clone(),
    }
}

pub fn worker_proposal_from_proto(value: proto::WorkerProposal) -> Result<WorkerProposal, ConvertError> {
    Ok(WorkerProposal {
        id: value.id,
        execution_id: value.execution_id,
        created_at: value.created_at,
        idempotency_key: value.idempotency_key,
        kind: proposal_kind_from_proto(value.kind)?,
        payload_json: value.payload_json,
        state: proposal_state_from_proto(value.state)?,
        applied_ref: value.applied_ref,
        decided_at: value.decided_at,
        decided_by: value.decided_by.map(proposal_decider_from_proto).transpose()?,
        decision_reason: value.decision_reason,
        work_item_id: value.work_item_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::EffortLevel;

    #[test]
    fn execution_round_trips_all_fields_including_experiments_and_runtime_state() {
        let mut arms = BTreeMap::new();
        arms.insert("exp_a".to_owned(), "treatment".to_owned());
        let mut apps = BTreeMap::new();
        apps.insert(
            "exp_a".to_owned(),
            ExperimentApplication {
                applied: true,
                reason: None,
                channel: Some("prompt".to_owned()),
            },
        );
        let mut family_exps = BTreeMap::new();
        family_exps.insert(
            "exp_a".to_owned(),
            FamilyExperiment {
                status: FamilyEnrolmentStatus::Enrolled,
                counted_arm: Some("treatment".to_owned()),
            },
        );
        let original = WorkExecution {
            experiments: Box::new(ExecutionExperiments {
                arms: Some(arms.clone()),
                launch: Some(ExperimentLaunch {
                    launch_id: 7,
                    applications: apps,
                }),
                family: Some(ExperimentFamily {
                    root_id: "task_root".to_owned(),
                    report_eligible: true,
                    first_execution_id: Some("exec_0".to_owned()),
                    first_launch_arms: Some(arms),
                    experiments: family_exps,
                    unlisted_status: FamilyEnrolmentStatus::NotEnrolled,
                }),
            }),
            id: "exec_1".to_owned(),
            work_item_id: "task_1".to_owned(),
            owning_task_id: Some("task_owner".to_owned()),
            driver: Some("codex".to_owned()),
            model: Some("gpt-5".to_owned()),
            effort_level: Some(EffortLevel::Large),
            allow_dirty: true,
            branch_naming: BranchNaming::CustomPrefix {
                prefix: "custom/".to_owned(),
            },
            created_at: "1700000000".to_owned(),
            kind: ExecutionKind::TaskImplementation,
            pre_start_failure_count: 2,
            last_error: Some("lease timeout".to_owned()),
            superseded_by_pr: Some("https://github.com/spinyfin/mono/pull/9".to_owned()),
            host_id: Some("remote-1".to_owned()),
            dispatch_wait_blocker_id: Some("exec_0".to_owned()),
            created_via: Some("progression_sweep".to_owned()),
            launch_failed: true,
            force_launched: true,
            operator_forced_admission: true,
            progression_disposition: Some("progressed".to_owned()),
            prefer_is_soft: true,
            priority: 42,
            repo_remote_url: "git@github.com:spinyfin/mono.git".to_owned(),
            status: ExecutionStatus::Failed,
            transient_failure_count: 1,
            completion_source: Some("proposal".to_owned()),
            cube_lease_id: Some("lease_1".to_owned()),
            cube_repo_id: Some("repo_1".to_owned()),
            cube_workspace_id: Some("ws_1".to_owned()),
            dispatch_not_before: Some("1700000010".to_owned()),
            dispatch_wait_reason: Some("pool_exhausted".to_owned()),
            dispatch_wait_since: Some("1700000005".to_owned()),
            driver_runtime_state: Some(DriverRuntimeState::new(serde_json::json!({"home": "/tmp/codex"}))),
            finished_at: Some("1700000100".to_owned()),
            pr_head_before: Some("aaa".to_owned()),
            pr_head_after: Some("bbb".to_owned()),
            pr_url: Some("https://github.com/spinyfin/mono/pull/8".to_owned()),
            preferred_workspace_id: Some("ws_0".to_owned()),
            started_at: Some("1700000020".to_owned()),
            worker_branch_prefix: Some("boss/".to_owned()),
            workspace_path: Some("/tmp/ws".to_owned()),
        };

        let encoded = work_execution_to_proto(&original);
        let decoded = work_execution_from_proto(encoded).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
    }

    #[test]
    fn execution_distinguishes_absent_vs_empty_experiment_arms() {
        let absent = WorkExecution::builder()
            .id("exec_a")
            .work_item_id("task_1")
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Queued)
            .repo_remote_url("git@github.com:spinyfin/mono.git")
            .created_at("1")
            .build();
        let mut empty = absent.clone();
        *empty.experiments = ExecutionExperiments {
            arms: Some(BTreeMap::new()),
            launch: None,
            family: None,
        };
        assert_eq!(
            work_execution_from_proto(work_execution_to_proto(&absent))
                .unwrap()
                .experiments
                .arms,
            None
        );
        assert_eq!(
            work_execution_from_proto(work_execution_to_proto(&empty))
                .unwrap()
                .experiments
                .arms,
            Some(BTreeMap::new())
        );
    }

    #[test]
    fn run_audit_and_proposal_round_trip() {
        let run = WorkRun::builder()
            .persona("Data")
            .id("run_1")
            .agent_id("agent_1")
            .execution_id("exec_1")
            .created_at("1700000000")
            .status("failed")
            .artifacts_path("/tmp/art")
            .error_text("boom")
            .finished_at("1700000050")
            .result_summary("failed")
            .started_at("1700000010")
            .transcript_path("/tmp/t.jsonl")
            .build();
        assert_eq!(
            serde_json::to_value(work_run_from_proto(work_run_to_proto(&run))).unwrap(),
            serde_json::to_value(&run).unwrap()
        );

        let audit = TaskFieldAuditRow::builder()
            .property("reconciliation")
            .old_value("running")
            .new_value("orphaned")
            .actor("engine")
            .basis("reconcile")
            .changed_at("1700000060")
            .age_is_lower_bound(true)
            .reason_code("reconciled")
            .detail("Reconciled execution exec_1")
            .operation_id("op_1")
            .execution_id("exec_1")
            .failure_stamp("1700000059")
            .failure_error("gone")
            .execution_ever_ran(true)
            .item_ever_ran(true)
            .build();
        assert_eq!(
            task_field_audit_row_from_proto(task_field_audit_row_to_proto(&audit)),
            audit
        );

        let proposal = WorkerProposal::builder()
            .id("prp_1")
            .execution_id("exec_1")
            .created_at("1700000001")
            .idempotency_key("k1")
            .kind(ProposalKind::Blocked)
            .payload_json(r#"{"reason":"wait"}"#)
            .state(ProposalState::Rejected)
            .applied_ref("atn_1")
            .decided_at("1700000002")
            .decided_by(ProposalDecider::Coordinator)
            .decision_reason("duplicate")
            .work_item_id("task_1")
            .build();
        assert_eq!(
            worker_proposal_from_proto(worker_proposal_to_proto(&proposal)).unwrap(),
            proposal
        );
    }

    #[test]
    fn enums_round_trip_every_variant_and_reject_unknown() {
        for kind in ExecutionKind::ALL {
            assert_eq!(
                execution_kind_from_proto(execution_kind_to_proto(kind) as i32).unwrap(),
                *kind
            );
        }
        for status in ExecutionStatus::ALL {
            assert_eq!(
                execution_status_from_proto(execution_status_to_proto(status) as i32).unwrap(),
                *status
            );
        }
        for kind in ProposalKind::ALL {
            assert_eq!(
                proposal_kind_from_proto(proposal_kind_to_proto(*kind) as i32).unwrap(),
                *kind
            );
        }
        for state in ProposalState::ALL {
            assert_eq!(
                proposal_state_from_proto(proposal_state_to_proto(*state) as i32).unwrap(),
                *state
            );
        }
        for decider in ProposalDecider::ALL {
            assert_eq!(
                proposal_decider_from_proto(proposal_decider_to_proto(*decider) as i32).unwrap(),
                *decider
            );
        }
        for status in FamilyEnrolmentStatus::ALL {
            assert_eq!(
                family_status_from_proto(family_status_to_proto(*status) as i32).unwrap(),
                *status
            );
        }
        for naming in [
            BranchNaming::BossExecPrefix,
            BranchNaming::OpaqueHash,
            BranchNaming::CustomPrefix { prefix: "dev/".into() },
        ] {
            assert_eq!(
                branch_naming_from_proto(branch_naming_to_proto(&naming)).unwrap(),
                naming
            );
        }
        assert!(matches!(
            execution_kind_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "ExecutionKind",
                value: 0
            })
        ));
        assert!(matches!(
            execution_status_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "ExecutionStatus",
                value: 0
            })
        ));
        assert!(matches!(
            proposal_kind_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "ProposalKind",
                value: 0
            })
        ));
        assert!(matches!(
            proposal_state_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "ProposalState",
                value: 0
            })
        ));
        assert!(matches!(
            proposal_decider_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "ProposalDecider",
                value: 0
            })
        ));
    }

    #[test]
    fn invalid_driver_runtime_state_json_and_missing_branch_naming_are_rejected() {
        let exec = WorkExecution::builder()
            .id("exec_1")
            .work_item_id("task_1")
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Queued)
            .repo_remote_url("u")
            .created_at("1")
            .build();
        let mut proto = work_execution_to_proto(&exec);
        proto.driver_runtime_state_json = Some("{not-json".to_owned());
        assert!(matches!(
            work_execution_from_proto(proto),
            Err(ConvertError::InvalidJson {
                field: "driver_runtime_state_json",
                ..
            })
        ));
        let mut proto = work_execution_to_proto(&exec);
        proto.branch_naming = None;
        assert_eq!(
            work_execution_from_proto(proto).unwrap_err(),
            ConvertError::MissingField("branch_naming")
        );
    }
}
