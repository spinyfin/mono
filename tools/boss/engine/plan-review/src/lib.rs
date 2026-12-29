//! Editorial convergence assessment and owner choices for project plans.

pub mod guidance;

#[cfg(test)]
mod tests;

use boss_protocol::{
    OperatorAnswerType, OperatorChoiceOption, OperatorQuestion, ProjectPlan, ProjectPlanConvergence, ProjectPlanSize,
};

pub const APPROVE: &str = "Approve as-is";
pub const SEND_BACK: &str = "Send back";
pub const SIMPLIFY: &str = "Use simpler approach";

pub fn plan_size(plan: &ProjectPlan) -> ProjectPlanSize {
    let mut size = ProjectPlanSize::default();
    for entry in &plan.entries {
        if entry.deferred {
            size.deferred_rows += 1;
        } else {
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

fn short(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit {
        return text;
    }
    format!("{}…", text.chars().take(limit - 1).collect::<String>())
}

/// Uses the existing structured choice and addendum contract; only an owner
/// answer can turn the proposed approach into a design-worker instruction.
pub fn convergence_card(assessment: &ProjectPlanConvergence, findings: &[String], closed: bool) -> OperatorQuestion {
    let mut options = Vec::new();
    let alternative = if let Some(approach) = &assessment.simpler_approach {
        if closed {
            "A simpler approach was proposed, but it cannot be applied from this card because the design is finished."
                .to_owned()
        } else {
            options.push(OperatorChoiceOption::resume_with_addendum(
                SIMPLIFY,
                owner_direction(assessment).unwrap(),
            ));
            format!(
                "Simpler approach: {}\nTradeoff: {}\nRequirement to drop: {}",
                approach.description, approach.gives_up, approach.dropped_requirement
            )
        }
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
    let text = if closed {
        format!(
            "The plan is stuck: {} This design is finished. Approve as-is or send back?",
            short(&assessment.cause, 280)
        )
    } else if let Some(approach) = &assessment.simpler_approach {
        format!(
            "The plan is stuck: {} Simpler approach: {} Tradeoff: {} How should it proceed?",
            short(&assessment.cause, 150),
            short(&approach.description, 140),
            short(&approach.gives_up, 90)
        )
    } else {
        format!(
            "The plan is stuck: {} No better approach proposed. Approve as-is or send back?",
            short(&assessment.cause, 300)
        )
    };
    OperatorQuestion {
        text,
        explanation: format!(
            "Context:\nWhy the plan is stuck: {}\nAcross reviews: {}\nIs the requirement worth its cost? {}\n{}\n\n{}Approve as-is:\nAccepts the current plan with all open findings unfixed; implementation tasks can be created once the design is merged.\nSend back:\n{}\nRecommendation:\nI recommend {}.\nDetails:\nOpen findings:\n{}",
            assessment.cause,
            assessment.trend,
            assessment.cost_assessment,
            alternative,
            simplify,
            send_back,
            recommendation,
            findings
                .iter()
                .map(|finding| format!("- {}", finding.replace('\n', "\n  > ")))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        answer_type: OperatorAnswerType::multiple_choice(options),
    }
}
