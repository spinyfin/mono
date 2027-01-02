//! Lossless conversions between `boss_protocol` domain types and the
//! operator `boss.client.v1` protobuf messages.
//!
//! Shared by the engine's `client-operator` service crate and `bossctl` so
//! both sides agree on one mapping and renderers receive equal domain values.

use std::fmt;

mod attachments;
pub use attachments::*;
mod hosts;
mod plan_review;
pub use hosts::*;
use plan_review::{round_from_proto, round_to_proto};
mod metrics;
pub use metrics::*;

use boss_protocol::{
    Confidence, EffortLevel, ProjectPlan, ProjectPlanEditorialReview, ProjectPlanEntry, ProjectPlanGeneratedDeletions,
    ProjectPlanHumanStep, ProjectPlanMergeApproval, ProjectPlanMergeDisclosures, ProjectPlanRecord,
    ProjectPlanReviewStatus, ProjectPlanReviewVerdict, ProposedEdge, ProposedMergeOrderHint, TaskKind,
};
use boss_protocol_client_operator::v1 as proto;

mod runs;
pub use runs::*;

/// Error returned when a protobuf message cannot be converted back to the
/// corresponding `boss_protocol` domain value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConvertError {
    MissingField(&'static str),
    UnknownEnum { name: &'static str, value: i32 },
    OutOfRange { field: &'static str, value: u64 },
    InvalidJson { field: &'static str, message: String },
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField(field) => write!(f, "missing required field `{field}`"),
            Self::UnknownEnum { name, value } => write!(f, "unknown `{name}` enum value {value}"),
            Self::OutOfRange { field, value } => write!(f, "field `{field}` value {value} is out of range"),
            Self::InvalidJson { field, message } => write!(f, "invalid JSON in `{field}`: {message}"),
        }
    }
}

impl std::error::Error for ConvertError {}

/// Defines both directions of a domain enum's mapping from one variant list.
/// The match on the domain value is exhaustive, so a new variant fails to
/// compile until it is listed; the protobuf zero value is never accepted.
macro_rules! proto_enum {
    ($to:ident, $from:ident, $domain:ident, $proto:ident, [$($variant:ident),+ $(,)?]) => {
        pub fn $to(value: $domain) -> boss_protocol_client_operator::v1::$proto {
            match value {
                $($domain::$variant => boss_protocol_client_operator::v1::$proto::$variant,)+
            }
        }

        pub fn $from(value: i32) -> Result<$domain, $crate::ConvertError> {
            match boss_protocol_client_operator::v1::$proto::try_from(value) {
                $(Ok(boss_protocol_client_operator::v1::$proto::$variant) => Ok($domain::$variant),)+
                Ok(boss_protocol_client_operator::v1::$proto::Unspecified) | Err(_) => {
                    Err($crate::ConvertError::UnknownEnum {
                        name: stringify!($proto),
                        value,
                    })
                }
            }
        }
    };
}

pub mod comments;
pub mod review;

/// Every non-zero value the protobuf enum declares must map to a domain value
/// and back to itself.
#[cfg(test)]
pub(crate) fn assert_enum_round_trips<D, P: TryFrom<i32> + Into<i32>>(
    from: fn(i32) -> Result<D, ConvertError>,
    to: fn(D) -> P,
) {
    assert!(from(0).is_err(), "the unspecified value must be refused");
    let declared = (1..).take_while(|value| P::try_from(*value).is_ok());
    for value in declared {
        let domain = from(value).expect("declared value converts");
        assert_eq!(to(domain).into(), value);
    }
}

fn u64_to_usize(field: &'static str, value: u64) -> Result<usize, ConvertError> {
    usize::try_from(value).map_err(|_| ConvertError::OutOfRange { field, value })
}

fn confidence_to_proto(value: Confidence) -> proto::PlanConfidence {
    match value {
        Confidence::High => proto::PlanConfidence::High,
        Confidence::Medium => proto::PlanConfidence::Medium,
        Confidence::Low => proto::PlanConfidence::Low,
    }
}

fn confidence_from_proto(value: i32) -> Result<Confidence, ConvertError> {
    match proto::PlanConfidence::try_from(value) {
        Ok(proto::PlanConfidence::High) => Ok(Confidence::High),
        Ok(proto::PlanConfidence::Medium) => Ok(Confidence::Medium),
        Ok(proto::PlanConfidence::Low) => Ok(Confidence::Low),
        Ok(proto::PlanConfidence::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "PlanConfidence",
            value,
        }),
    }
}

fn task_kind_to_proto(value: &TaskKind) -> proto::PlanTaskKind {
    match value {
        TaskKind::Chore => proto::PlanTaskKind::Chore,
        TaskKind::Design => proto::PlanTaskKind::Design,
        TaskKind::Followup => proto::PlanTaskKind::Followup,
        TaskKind::Investigation => proto::PlanTaskKind::Investigation,
        TaskKind::DesignPostmortem => proto::PlanTaskKind::DesignPostmortem,
        TaskKind::ProjectTask => proto::PlanTaskKind::ProjectTask,
        TaskKind::Revision => proto::PlanTaskKind::Revision,
        TaskKind::Task => proto::PlanTaskKind::Task,
    }
}

fn task_kind_from_proto(value: i32) -> Result<TaskKind, ConvertError> {
    match proto::PlanTaskKind::try_from(value) {
        Ok(proto::PlanTaskKind::Chore) => Ok(TaskKind::Chore),
        Ok(proto::PlanTaskKind::Design) => Ok(TaskKind::Design),
        Ok(proto::PlanTaskKind::Followup) => Ok(TaskKind::Followup),
        Ok(proto::PlanTaskKind::Investigation) => Ok(TaskKind::Investigation),
        Ok(proto::PlanTaskKind::DesignPostmortem) => Ok(TaskKind::DesignPostmortem),
        Ok(proto::PlanTaskKind::ProjectTask) => Ok(TaskKind::ProjectTask),
        Ok(proto::PlanTaskKind::Revision) => Ok(TaskKind::Revision),
        Ok(proto::PlanTaskKind::Task) => Ok(TaskKind::Task),
        Ok(proto::PlanTaskKind::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "PlanTaskKind",
            value,
        }),
    }
}

pub(crate) fn effort_to_proto(value: EffortLevel) -> proto::PlanEffortLevel {
    match value {
        EffortLevel::Trivial => proto::PlanEffortLevel::Trivial,
        EffortLevel::Small => proto::PlanEffortLevel::Small,
        EffortLevel::Medium => proto::PlanEffortLevel::Medium,
        EffortLevel::Large => proto::PlanEffortLevel::Large,
        EffortLevel::Max => proto::PlanEffortLevel::Max,
    }
}

pub(crate) fn effort_from_proto(value: i32) -> Result<EffortLevel, ConvertError> {
    match proto::PlanEffortLevel::try_from(value) {
        Ok(proto::PlanEffortLevel::Trivial) => Ok(EffortLevel::Trivial),
        Ok(proto::PlanEffortLevel::Small) => Ok(EffortLevel::Small),
        Ok(proto::PlanEffortLevel::Medium) => Ok(EffortLevel::Medium),
        Ok(proto::PlanEffortLevel::Large) => Ok(EffortLevel::Large),
        Ok(proto::PlanEffortLevel::Max) => Ok(EffortLevel::Max),
        Ok(proto::PlanEffortLevel::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "PlanEffortLevel",
            value,
        }),
    }
}

fn review_status_to_proto(value: ProjectPlanReviewStatus) -> proto::ProjectPlanReviewStatus {
    match value {
        ProjectPlanReviewStatus::Pending => proto::ProjectPlanReviewStatus::Pending,
        ProjectPlanReviewStatus::Approved => proto::ProjectPlanReviewStatus::Approved,
        ProjectPlanReviewStatus::AwaitingMergeApproval => proto::ProjectPlanReviewStatus::AwaitingMergeApproval,
        ProjectPlanReviewStatus::ChangesRequested => proto::ProjectPlanReviewStatus::ChangesRequested,
        ProjectPlanReviewStatus::Escalated => proto::ProjectPlanReviewStatus::Escalated,
    }
}

fn review_status_from_proto(value: i32) -> Result<ProjectPlanReviewStatus, ConvertError> {
    match proto::ProjectPlanReviewStatus::try_from(value) {
        Ok(proto::ProjectPlanReviewStatus::Pending) => Ok(ProjectPlanReviewStatus::Pending),
        Ok(proto::ProjectPlanReviewStatus::Approved) => Ok(ProjectPlanReviewStatus::Approved),
        Ok(proto::ProjectPlanReviewStatus::AwaitingMergeApproval) => Ok(ProjectPlanReviewStatus::AwaitingMergeApproval),
        Ok(proto::ProjectPlanReviewStatus::ChangesRequested) => Ok(ProjectPlanReviewStatus::ChangesRequested),
        Ok(proto::ProjectPlanReviewStatus::Escalated) => Ok(ProjectPlanReviewStatus::Escalated),
        Ok(proto::ProjectPlanReviewStatus::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "ProjectPlanReviewStatus",
            value,
        }),
    }
}

fn review_verdict_to_proto(value: ProjectPlanReviewVerdict) -> proto::ProjectPlanReviewVerdict {
    match value {
        ProjectPlanReviewVerdict::Approve => proto::ProjectPlanReviewVerdict::Approve,
        ProjectPlanReviewVerdict::MergeSignoff => proto::ProjectPlanReviewVerdict::MergeSignoff,
        ProjectPlanReviewVerdict::RequestChanges => proto::ProjectPlanReviewVerdict::RequestChanges,
        ProjectPlanReviewVerdict::Escalate => proto::ProjectPlanReviewVerdict::Escalate,
    }
}

fn review_verdict_from_proto(value: i32) -> Result<ProjectPlanReviewVerdict, ConvertError> {
    match proto::ProjectPlanReviewVerdict::try_from(value) {
        Ok(proto::ProjectPlanReviewVerdict::Approve) => Ok(ProjectPlanReviewVerdict::Approve),
        Ok(proto::ProjectPlanReviewVerdict::MergeSignoff) => Ok(ProjectPlanReviewVerdict::MergeSignoff),
        Ok(proto::ProjectPlanReviewVerdict::RequestChanges) => Ok(ProjectPlanReviewVerdict::RequestChanges),
        Ok(proto::ProjectPlanReviewVerdict::Escalate) => Ok(ProjectPlanReviewVerdict::Escalate),
        Ok(proto::ProjectPlanReviewVerdict::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "ProjectPlanReviewVerdict",
            value,
        }),
    }
}

pub fn project_plan_record_to_proto(record: &ProjectPlanRecord) -> proto::ProjectPlanRecord {
    proto::ProjectPlanRecord {
        design_task_id: record.design_task_id.clone(),
        submitted_execution_id: record.submitted_execution_id.clone(),
        pr_url: record.pr_url.clone(),
        pr_head_sha: record.pr_head_sha.clone(),
        plan: Some(plan_to_proto(&record.plan)),
        review: Some(review_to_proto(&record.review)),
        created_at: record.created_at.clone(),
        updated_at: record.updated_at.clone(),
    }
}

pub fn project_plan_record_from_proto(record: proto::ProjectPlanRecord) -> Result<ProjectPlanRecord, ConvertError> {
    Ok(ProjectPlanRecord {
        design_task_id: record.design_task_id,
        submitted_execution_id: record.submitted_execution_id,
        pr_url: record.pr_url,
        pr_head_sha: record.pr_head_sha,
        plan: plan_from_proto(record.plan.ok_or(ConvertError::MissingField("plan"))?)?,
        review: review_from_proto(record.review.ok_or(ConvertError::MissingField("review"))?)?,
        created_at: record.created_at,
        updated_at: record.updated_at,
    })
}

fn plan_to_proto(plan: &ProjectPlan) -> proto::ProjectPlan {
    proto::ProjectPlan {
        entries: plan.entries.iter().map(entry_to_proto).collect(),
        edges: plan
            .edges
            .iter()
            .map(|edge| proto::ProjectPlanEdge {
                dependent: edge.dependent.clone(),
                prerequisite: edge.prerequisite.clone(),
            })
            .collect(),
        merge_order_hints: plan
            .merge_order_hints
            .iter()
            .map(|hint| proto::ProjectPlanMergeOrderHint {
                task_a: hint.task_a.clone(),
                task_b: hint.task_b.clone(),
                reason: hint.reason.clone(),
            })
            .collect(),
        confidence: confidence_to_proto(plan.confidence) as i32,
        notes: plan.notes.clone(),
    }
}

fn plan_from_proto(plan: proto::ProjectPlan) -> Result<ProjectPlan, ConvertError> {
    Ok(ProjectPlan {
        entries: plan
            .entries
            .into_iter()
            .map(entry_from_proto)
            .collect::<Result<_, _>>()?,
        edges: plan
            .edges
            .into_iter()
            .map(|edge| ProposedEdge {
                dependent: edge.dependent,
                prerequisite: edge.prerequisite,
            })
            .collect(),
        merge_order_hints: plan
            .merge_order_hints
            .into_iter()
            .map(|hint| ProposedMergeOrderHint {
                task_a: hint.task_a,
                task_b: hint.task_b,
                reason: hint.reason,
            })
            .collect(),
        confidence: confidence_from_proto(plan.confidence)?,
        notes: plan.notes,
    })
}

fn entry_to_proto(entry: &ProjectPlanEntry) -> proto::ProjectPlanEntry {
    proto::ProjectPlanEntry {
        target_repo_remote_url: entry.target_repo_remote_url.clone(),
        handle: entry.handle.clone(),
        id: entry.id.clone(),
        title: entry.title.clone(),
        kind: task_kind_to_proto(&entry.kind) as i32,
        deliverables: entry.deliverables.clone(),
        likely_changed_files: entry.likely_changed_files.clone(),
        estimated_changed_files: entry.estimated_changed_files as u64,
        estimated_changed_lines: entry.estimated_changed_lines as u64,
        generated_deletions: entry
            .generated_deletions
            .as_ref()
            .map(|gd| proto::ProjectPlanGeneratedDeletions {
                lines: gd.lines as u64,
                paths: gd.paths.clone(),
            }),
        effort: effort_to_proto(entry.effort) as i32,
        reasoning: entry.reasoning.clone(),
        description: entry.description.clone(),
        ordinal: entry.ordinal,
        deferred: entry.deferred,
        human_step: entry.human_step.as_ref().map(|step| proto::ProjectPlanHumanStep {
            action: step.action.clone(),
            why_required: step.why_required.clone(),
            why_human: step.why_human.clone(),
            done_when: step.done_when.clone(),
        }),
    }
}

fn entry_from_proto(entry: proto::ProjectPlanEntry) -> Result<ProjectPlanEntry, ConvertError> {
    Ok(ProjectPlanEntry {
        target_repo_remote_url: entry.target_repo_remote_url,
        handle: entry.handle,
        id: entry.id,
        title: entry.title,
        kind: task_kind_from_proto(entry.kind)?,
        deliverables: entry.deliverables,
        likely_changed_files: entry.likely_changed_files,
        estimated_changed_files: u64_to_usize("estimated_changed_files", entry.estimated_changed_files)?,
        estimated_changed_lines: u64_to_usize("estimated_changed_lines", entry.estimated_changed_lines)?,
        generated_deletions: entry
            .generated_deletions
            .map(|gd| {
                Ok(ProjectPlanGeneratedDeletions {
                    lines: u64_to_usize("generated_deletions.lines", gd.lines)?,
                    paths: gd.paths,
                })
            })
            .transpose()?,
        effort: effort_from_proto(entry.effort)?,
        reasoning: entry.reasoning,
        description: entry.description,
        ordinal: entry.ordinal,
        deferred: entry.deferred,
        human_step: entry.human_step.map(|step| ProjectPlanHumanStep {
            action: step.action,
            why_required: step.why_required,
            why_human: step.why_human,
            done_when: step.done_when,
        }),
    })
}

fn review_to_proto(review: &ProjectPlanEditorialReview) -> proto::ProjectPlanEditorialReview {
    proto::ProjectPlanEditorialReview {
        status: review_status_to_proto(review.status) as i32,
        round: review.round,
        verdict: review.verdict.map(|v| review_verdict_to_proto(v) as i32),
        findings: review.findings.clone(),
        summary: review.summary.clone(),
        reviewed_at: review.reviewed_at.clone(),
        reviewed_by: review.reviewed_by.clone(),
        review_event_id: review.review_event_id.clone(),
        escalation_question_id: review.escalation_question_id.clone(),
        merge_disclosures: review.merge_disclosures.as_ref().map(disclosures_to_proto),
        merge_approval: review.merge_approval.as_ref().map(approval_to_proto),
        history: review.history.iter().map(round_to_proto).collect(),
    }
}

fn review_from_proto(review: proto::ProjectPlanEditorialReview) -> Result<ProjectPlanEditorialReview, ConvertError> {
    Ok(ProjectPlanEditorialReview {
        status: review_status_from_proto(review.status)?,
        round: review.round,
        verdict: review.verdict.map(review_verdict_from_proto).transpose()?,
        findings: review.findings,
        summary: review.summary,
        reviewed_at: review.reviewed_at,
        reviewed_by: review.reviewed_by,
        review_event_id: review.review_event_id,
        escalation_question_id: review.escalation_question_id,
        merge_disclosures: review.merge_disclosures.map(disclosures_from_proto).transpose()?,
        merge_approval: review.merge_approval.map(approval_from_proto),
        history: review
            .history
            .into_iter()
            .map(round_from_proto)
            .collect::<Result<_, _>>()?,
    })
}

fn disclosures_to_proto(disclosures: &ProjectPlanMergeDisclosures) -> proto::ProjectPlanMergeDisclosures {
    proto::ProjectPlanMergeDisclosures {
        proposal_id: disclosures.proposal_id.clone(),
        reviewed_pr_url: disclosures.reviewed_pr_url.clone(),
        reviewed_pr_head_sha: disclosures.reviewed_pr_head_sha.clone(),
        size_signoff_required: disclosures.size_signoff_required,
        size_note: disclosures.size_note.clone(),
        in_scope_entry_count: disclosures.in_scope_entry_count as u64,
        deferred_entry_count: disclosures.deferred_entry_count as u64,
        estimated_changed_files: disclosures.estimated_changed_files as u64,
        estimated_changed_lines: disclosures.estimated_changed_lines as u64,
        scope_decisions: disclosures.scope_decisions.clone(),
    }
}

fn disclosures_from_proto(
    disclosures: proto::ProjectPlanMergeDisclosures,
) -> Result<ProjectPlanMergeDisclosures, ConvertError> {
    Ok(ProjectPlanMergeDisclosures {
        proposal_id: disclosures.proposal_id,
        reviewed_pr_url: disclosures.reviewed_pr_url,
        reviewed_pr_head_sha: disclosures.reviewed_pr_head_sha,
        size_signoff_required: disclosures.size_signoff_required,
        size_note: disclosures.size_note,
        in_scope_entry_count: u64_to_usize(
            "merge_disclosures.in_scope_entry_count",
            disclosures.in_scope_entry_count,
        )?,
        deferred_entry_count: u64_to_usize(
            "merge_disclosures.deferred_entry_count",
            disclosures.deferred_entry_count,
        )?,
        estimated_changed_files: u64_to_usize(
            "merge_disclosures.estimated_changed_files",
            disclosures.estimated_changed_files,
        )?,
        estimated_changed_lines: u64_to_usize(
            "merge_disclosures.estimated_changed_lines",
            disclosures.estimated_changed_lines,
        )?,
        scope_decisions: disclosures.scope_decisions,
    })
}

fn approval_to_proto(approval: &ProjectPlanMergeApproval) -> proto::ProjectPlanMergeApproval {
    proto::ProjectPlanMergeApproval {
        approved_proposal_id: approval.approved_proposal_id.clone(),
        approved_pr_url: approval.approved_pr_url.clone(),
        approved_head_sha: approval.approved_head_sha.clone(),
        approved_at: approval.approved_at.clone(),
        approved_by: approval.approved_by.clone(),
        surface: approval.surface.clone(),
    }
}

fn approval_from_proto(approval: proto::ProjectPlanMergeApproval) -> ProjectPlanMergeApproval {
    ProjectPlanMergeApproval {
        approved_proposal_id: approval.approved_proposal_id,
        approved_pr_url: approval.approved_pr_url,
        approved_head_sha: approval.approved_head_sha,
        approved_at: approval.approved_at,
        approved_by: approval.approved_by,
        surface: approval.surface,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        ProjectPlanConvergence, ProjectPlanConvergenceSummary, ProjectPlanReviewRound, ProjectPlanSimplerApproach,
        ProjectPlanSize,
    };

    fn sample_record() -> ProjectPlanRecord {
        ProjectPlanRecord::builder()
            .design_task_id("task_design")
            .submitted_execution_id("exec_1")
            .pr_url("https://github.com/spinyfin/mono/pull/1")
            .pr_head_sha("abc123")
            .plan(ProjectPlan {
                entries: vec![ProjectPlanEntry {
                    target_repo_remote_url: Some("spinyfin/nativelink".into()),
                    handle: Some("foundation".into()),
                    id: None,
                    title: "Foundation".into(),
                    kind: TaskKind::ProjectTask,
                    deliverables: vec!["Caller policy".into(), "Operator crate".into()],
                    likely_changed_files: vec!["a.rs".into(), "b.rs".into()],
                    estimated_changed_files: 30,
                    estimated_changed_lines: 1450,
                    generated_deletions: Some(ProjectPlanGeneratedDeletions {
                        lines: 120,
                        paths: vec!["Cargo.lock".into()],
                    }),
                    effort: EffortLevel::Large,
                    reasoning: "Builds the shared path".into(),
                    description: "Detailed scope".into(),
                    ordinal: Some(1),
                    deferred: false,
                    human_step: Some(ProjectPlanHumanStep {
                        action: "Create App Store Connect app record and provisioning profile.".into(),
                        why_required: "Without them, the release pipeline cannot sign or upload builds.".into(),
                        why_human: "Requires signing in to Apple Developer and creating credentials.".into(),
                        done_when: "App record, profile, secrets, and pipeline all exist.".into(),
                    }),
                }],
                edges: vec![ProposedEdge {
                    dependent: "next".into(),
                    prerequisite: "foundation".into(),
                }],
                merge_order_hints: vec![ProposedMergeOrderHint {
                    task_a: "a".into(),
                    task_b: "b".into(),
                    reason: "shared lib.rs".into(),
                }],
                confidence: Confidence::High,
                notes: "First slice".into(),
            })
            .review(ProjectPlanEditorialReview {
                status: ProjectPlanReviewStatus::Approved,
                round: 2,
                verdict: Some(ProjectPlanReviewVerdict::Approve),
                findings: vec!["finding 1".into()],
                summary: Some("looks good".into()),
                reviewed_at: Some("2026-12-28T10:00:00Z".into()),
                reviewed_by: Some("reviewer".into()),
                review_event_id: Some("evt_1".into()),
                escalation_question_id: Some("q_1".into()),
                merge_disclosures: Some(ProjectPlanMergeDisclosures {
                    proposal_id: "prp_1".into(),
                    reviewed_pr_url: "https://github.com/spinyfin/mono/pull/1".into(),
                    reviewed_pr_head_sha: "abc123".into(),
                    size_signoff_required: true,
                    size_note: Some("above 1000 lines".into()),
                    in_scope_entry_count: 1,
                    deferred_entry_count: 0,
                    estimated_changed_files: 30,
                    estimated_changed_lines: 1450,
                    scope_decisions: vec!["S1".into()],
                }),
                merge_approval: Some(ProjectPlanMergeApproval {
                    approved_proposal_id: "prp_1".into(),
                    approved_pr_url: "https://github.com/spinyfin/mono/pull/1".into(),
                    approved_head_sha: "abc123".into(),
                    approved_at: "2026-12-28T10:05:00Z".into(),
                    approved_by: "owner".into(),
                    surface: Some("macos".into()),
                }),
                history: vec![ProjectPlanReviewRound {
                    round: 1,
                    verdict: ProjectPlanReviewVerdict::RequestChanges,
                    findings: vec!["split".into()],
                    summary: "needs split".into(),
                    reviewed_at: "2026-12-28T09:00:00Z".into(),
                    reviewed_by: "reviewer".into(),
                    event_id: Some("evt_0".into()),
                    proposal_id: Some("prp_0".into()),
                    escalated: true,
                    plan_size: Some(ProjectPlanSize {
                        rows: 19,
                        deferred_rows: 2,
                        estimated_changed_files: 90,
                        estimated_changed_lines: 3200,
                    }),
                    convergence: Some(ProjectPlanConvergence {
                        trend: "The plan keeps growing.".into(),
                        cause: "Execution proof requires counters.".into(),
                        cost_assessment: "Existing duration data is sufficient.".into(),
                        simpler_approach: Some(ProjectPlanSimplerApproach {
                            description: "Use enabled-duration history.".into(),
                            gives_up: "Per-path execution proof.".into(),
                            dropped_requirement: "Prove execution before removing each flag.".into(),
                        }),
                        no_simpler_approach: None,
                        summary: Some(ProjectPlanConvergenceSummary {
                            cause: "Execution proof keeps adding gaps.".into(),
                            approach: Some("Duration history already answers the question.".into()),
                            gives_up: Some("Proof that each path ran.".into()),
                            no_simpler_approach: None,
                        }),
                    }),
                }],
            })
            .created_at("2026-12-28T08:00:00Z")
            .updated_at("2026-12-28T10:05:00Z")
            .build()
    }

    #[test]
    fn project_plan_record_round_trips_all_fields() {
        let original = sample_record();
        let encoded = project_plan_record_to_proto(&original);
        let decoded = project_plan_record_from_proto(encoded).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn review_rounds_round_trip_no_alternative_and_legacy_absent_evidence() {
        let mut original = sample_record();
        let round = &mut original.review.history[0];
        let assessment = round.convergence.as_mut().unwrap();
        assessment.simpler_approach = None;
        assessment.no_simpler_approach = Some("No simpler approach retains the audit guarantee.".into());
        assert_eq!(
            project_plan_record_from_proto(project_plan_record_to_proto(&original)).unwrap(),
            original
        );

        let round = &mut original.review.history[0];
        round.convergence = None;
        round.plan_size = None;
        assert_eq!(
            project_plan_record_from_proto(project_plan_record_to_proto(&original)).unwrap(),
            original
        );
    }

    #[test]
    fn project_plan_record_round_trips_minimal_optionals() {
        let original = ProjectPlanRecord::builder()
            .design_task_id("task_min")
            .submitted_execution_id("exec_min")
            .plan(ProjectPlan {
                entries: Vec::new(),
                edges: Vec::new(),
                merge_order_hints: Vec::new(),
                confidence: Confidence::Low,
                notes: String::new(),
            })
            .review(ProjectPlanEditorialReview::default())
            .created_at("2026-12-28T08:00:00Z")
            .updated_at("2026-12-28T08:00:00Z")
            .build();
        let decoded = project_plan_record_from_proto(project_plan_record_to_proto(&original)).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn enums_round_trip_every_variant_and_reject_unknown() {
        for kind in TaskKind::ALL {
            assert_eq!(task_kind_from_proto(task_kind_to_proto(kind) as i32).unwrap(), *kind);
        }
        for effort in EffortLevel::ALL {
            assert_eq!(effort_from_proto(effort_to_proto(*effort) as i32).unwrap(), *effort);
        }
        for confidence in [Confidence::High, Confidence::Medium, Confidence::Low] {
            assert_eq!(
                confidence_from_proto(confidence_to_proto(confidence) as i32).unwrap(),
                confidence
            );
        }
        for status in [
            ProjectPlanReviewStatus::Pending,
            ProjectPlanReviewStatus::Approved,
            ProjectPlanReviewStatus::AwaitingMergeApproval,
            ProjectPlanReviewStatus::ChangesRequested,
            ProjectPlanReviewStatus::Escalated,
        ] {
            assert_eq!(
                review_status_from_proto(review_status_to_proto(status) as i32).unwrap(),
                status
            );
        }
        for verdict in [
            ProjectPlanReviewVerdict::Approve,
            ProjectPlanReviewVerdict::MergeSignoff,
            ProjectPlanReviewVerdict::RequestChanges,
            ProjectPlanReviewVerdict::Escalate,
        ] {
            assert_eq!(
                review_verdict_from_proto(review_verdict_to_proto(verdict) as i32).unwrap(),
                verdict
            );
        }
        assert!(matches!(
            task_kind_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "PlanTaskKind",
                value: 0
            })
        ));
        assert!(matches!(
            effort_from_proto(999),
            Err(ConvertError::UnknownEnum {
                name: "PlanEffortLevel",
                value: 999
            })
        ));
        assert!(matches!(
            confidence_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "PlanConfidence",
                value: 0
            })
        ));
        assert!(matches!(
            review_status_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "ProjectPlanReviewStatus",
                value: 0
            })
        ));
        assert!(matches!(
            review_verdict_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "ProjectPlanReviewVerdict",
                value: 0
            })
        ));
    }

    #[test]
    fn missing_required_nested_messages_are_rejected() {
        let mut proto = project_plan_record_to_proto(&sample_record());
        proto.plan = None;
        assert_eq!(
            project_plan_record_from_proto(proto),
            Err(ConvertError::MissingField("plan"))
        );
        let mut proto = project_plan_record_to_proto(&sample_record());
        proto.review = None;
        assert_eq!(
            project_plan_record_from_proto(proto),
            Err(ConvertError::MissingField("review"))
        );
    }
}
