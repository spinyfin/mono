use super::{ConvertError, proto, review_verdict_from_proto, review_verdict_to_proto, u64_to_usize};
use boss_protocol::{
    ProjectPlanConvergence, ProjectPlanConvergenceSummary, ProjectPlanReviewRound, ProjectPlanSimplerApproach,
    ProjectPlanSize,
};

pub(super) fn round_to_proto(round: &ProjectPlanReviewRound) -> proto::ProjectPlanReviewRound {
    proto::ProjectPlanReviewRound {
        round: round.round,
        verdict: review_verdict_to_proto(round.verdict) as i32,
        findings: round.findings.clone(),
        summary: round.summary.clone(),
        reviewed_at: round.reviewed_at.clone(),
        reviewed_by: round.reviewed_by.clone(),
        event_id: round.event_id.clone(),
        proposal_id: round.proposal_id.clone(),
        escalated: round.escalated,
        plan_size: round.plan_size.as_ref().map(size_to_proto),
        convergence: round.convergence.as_ref().map(convergence_to_proto),
        series: round.series,
    }
}

pub(super) fn round_from_proto(round: proto::ProjectPlanReviewRound) -> Result<ProjectPlanReviewRound, ConvertError> {
    Ok(ProjectPlanReviewRound {
        round: round.round,
        verdict: review_verdict_from_proto(round.verdict)?,
        findings: round.findings,
        summary: round.summary,
        reviewed_at: round.reviewed_at,
        reviewed_by: round.reviewed_by,
        event_id: round.event_id,
        proposal_id: round.proposal_id,
        escalated: round.escalated,
        plan_size: round.plan_size.map(size_from_proto).transpose()?,
        convergence: round.convergence.map(convergence_from_proto),
        series: round.series,
    })
}

fn size_to_proto(size: &ProjectPlanSize) -> proto::ProjectPlanSize {
    proto::ProjectPlanSize {
        rows: size.rows as u64,
        deferred_rows: size.deferred_rows as u64,
        estimated_changed_files: size.estimated_changed_files as u64,
        estimated_changed_lines: size.estimated_changed_lines as u64,
    }
}

fn size_from_proto(size: proto::ProjectPlanSize) -> Result<ProjectPlanSize, ConvertError> {
    Ok(ProjectPlanSize {
        rows: u64_to_usize("plan_size.rows", size.rows)?,
        deferred_rows: u64_to_usize("plan_size.deferred_rows", size.deferred_rows)?,
        estimated_changed_files: u64_to_usize("plan_size.estimated_changed_files", size.estimated_changed_files)?,
        estimated_changed_lines: u64_to_usize("plan_size.estimated_changed_lines", size.estimated_changed_lines)?,
    })
}

fn convergence_to_proto(assessment: &ProjectPlanConvergence) -> proto::ProjectPlanConvergence {
    proto::ProjectPlanConvergence {
        trend: assessment.trend.clone(),
        cause: assessment.cause.clone(),
        cost_assessment: assessment.cost_assessment.clone(),
        simpler_approach: assessment
            .simpler_approach
            .as_ref()
            .map(|approach| proto::ProjectPlanSimplerApproach {
                description: approach.description.clone(),
                gives_up: approach.gives_up.clone(),
                dropped_requirement: approach.dropped_requirement.clone(),
            }),
        no_simpler_approach: assessment.no_simpler_approach.clone(),
        summary: assessment
            .summary
            .as_ref()
            .map(|summary| proto::ProjectPlanConvergenceSummary {
                cause: summary.cause.clone(),
                approach: summary.approach.clone(),
                gives_up: summary.gives_up.clone(),
                no_simpler_approach: summary.no_simpler_approach.clone(),
            }),
    }
}

fn convergence_from_proto(assessment: proto::ProjectPlanConvergence) -> ProjectPlanConvergence {
    ProjectPlanConvergence {
        trend: assessment.trend,
        cause: assessment.cause,
        cost_assessment: assessment.cost_assessment,
        simpler_approach: assessment.simpler_approach.map(|approach| ProjectPlanSimplerApproach {
            description: approach.description,
            gives_up: approach.gives_up,
            dropped_requirement: approach.dropped_requirement,
        }),
        no_simpler_approach: assessment.no_simpler_approach,
        summary: assessment.summary.map(|summary| ProjectPlanConvergenceSummary {
            cause: summary.cause,
            approach: summary.approach,
            gives_up: summary.gives_up,
            no_simpler_approach: summary.no_simpler_approach,
        }),
    }
}
