//! Editorial convergence assessment and owner choices for project plans.

pub mod guidance;
mod summary;

pub use summary::validate_summary;

#[cfg(test)]
mod tests;

use boss_protocol::{
    DesignPlanHumanStep, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion, ProjectPlan,
    ProjectPlanConvergence, ProjectPlanSize,
};

pub const APPROVE: &str = "Approve as-is";
pub const SEND_BACK: &str = "Send back";
pub const SIMPLIFY: &str = "Use simpler approach";

pub fn plan_size(plan: &ProjectPlan) -> ProjectPlanSize {
    let mut size = ProjectPlanSize::default();
    for entry in &plan.entries {
        if entry.deferred {
            size.deferred_rows += 1;
        } else if entry.human_step.is_none() {
            size.rows += 1;
            size.estimated_changed_files = size
                .estimated_changed_files
                .saturating_add(entry.estimated_changed_files);
            size.estimated_changed_lines = size
                .estimated_changed_lines
                .saturating_add(entry.estimated_changed_lines);
        }
    }
    size
}

pub fn validate_assessment(assessment: &ProjectPlanConvergence) -> Result<(), String> {
    for (name, text) in [
        ("trend", &assessment.trend),
        ("cause", &assessment.cause),
        ("cost assessment", &assessment.cost_assessment),
    ] {
        if text.trim().is_empty() {
            return Err(format!("Convergence review requires a non-empty {name}."));
        }
    }
    match (&assessment.simpler_approach, &assessment.no_simpler_approach) {
        (Some(approach), None)
            if [&approach.description, &approach.gives_up, &approach.dropped_requirement]
                .iter()
                .all(|text| !text.trim().is_empty()) => Ok(()),
        (None, Some(reason)) if !reason.trim().is_empty() => Ok(()),
        _ => Err("Supply a specific simpler_approach (description, gives_up, dropped_requirement), or explain no_simpler_approach; never both.".into()),
    }
}

pub fn owner_direction(assessment: &ProjectPlanConvergence) -> Option<String> {
    let approach = assessment.simpler_approach.as_ref()?;
    Some(format!(
        "Owner direction: {}\nAccepted tradeoff: {}\nDropped requirement: {}\nEarlier findings about the dropped requirement no longer apply. Keep all other requirements and address unrelated findings. Revise the design and implementation plan, then resubmit for review; this does not approve the current plan.",
        approach.description, approach.gives_up, approach.dropped_requirement,
    ))
}

fn human_steps_block(human_steps: &[DesignPlanHumanStep]) -> String {
    if human_steps.is_empty() {
        return String::new();
    }
    let clean = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let items = human_steps
        .iter()
        .map(|step| {
            format!(
                "- [Owner action — human task] {}: {}\n  Why required: {}\n  Why human: {}\n  Done when: {}",
                clean(&step.title),
                clean(&step.action),
                clean(&step.why_required),
                clean(&step.why_human),
                clean(&step.done_when),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "\n\nOwner actions (human tasks — no worker will be started; remove any you do not want before approving):\n{items}"
    )
}

pub fn convergence_card(assessment: &ProjectPlanConvergence, findings: &[String], closed: bool) -> OperatorQuestion {
    convergence_card_with_human_steps(assessment, findings, closed, &[])
}

pub fn convergence_card_with_human_steps(
    assessment: &ProjectPlanConvergence,
    findings: &[String],
    closed: bool,
    human_steps: &[DesignPlanHumanStep],
) -> OperatorQuestion {
    let human_steps = human_steps_block(human_steps);
    let mut options = Vec::new();
    let alternative = if let Some(approach) = &assessment.simpler_approach {
        let mut proposal = format!(
            "Simpler approach: {}\nTradeoff: {}\nRequirement to drop: {}",
            approach.description, approach.gives_up, approach.dropped_requirement
        );
        if closed {
            proposal.push_str("\nThis cannot be applied from this card because the design is finished.");
        } else {
            options.push(OperatorChoiceOption::resume_with_addendum(
                SIMPLIFY,
                owner_direction(assessment).unwrap(),
            ));
        }
        proposal
    } else {
        format!(
            "No better approach proposed: {}",
            assessment
                .no_simpler_approach
                .as_deref()
                .unwrap_or("The reviewer supplied no alternative.")
        )
    };
    options.push(OperatorChoiceOption::resume(APPROVE));
    options.push(OperatorChoiceOption::resume(SEND_BACK));
    let send_back = if closed {
        "Send back leaves the merged design finished and unapproved, with no implementation tasks created. The merged design cannot be resumed from this card."
    } else {
        "Send back resumes design revision with the existing requirements and open findings."
    };
    let simplify = if assessment.simpler_approach.is_some() && !closed {
        "Use simpler approach:\nSends that approach and its accepted tradeoff to the design worker as your direction. Earlier findings about the dropped requirement no longer apply; unrelated findings still do. The revised plan must be reviewed again.\n"
    } else {
        ""
    };
    let recommendation = if assessment.simpler_approach.is_some() && !closed {
        SIMPLIFY
    } else {
        SEND_BACK
    };
    let lead = summary::Lead::new(assessment, closed);
    OperatorQuestion {
        text: lead.question,
        explanation: format!(
            "Context:\nWhy the plan is stuck: {}\nAcross reviews: {}\nIs the requirement worth its cost? {}\n{}\n\n{}Approve as-is:\nAccepts the current plan with all open findings unfixed; implementation tasks can be created once the design is merged.{human_steps}\nSend back:\n{}\nRecommendation:\nI recommend {}.{}\nDetails:\nOpen findings:\n{}",
            assessment.cause,
            assessment.trend,
            assessment.cost_assessment,
            alternative,
            simplify,
            send_back,
            recommendation,
            lead.reasons,
            findings
                .iter()
                .map(|finding| format!("- {}", finding.replace('\n', "\n  > ")))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        answer_type: OperatorAnswerType::multiple_choice(options),
    }
}
