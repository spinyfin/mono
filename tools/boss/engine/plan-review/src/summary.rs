//! The short versions that lead the owner card. Reviewer text is shown whole
//! or not at all: an over-long version is refused, never cut.

use boss_protocol::{ProjectPlanConvergence, ProjectPlanConvergenceSummary};

const CAUSE_LIMIT: usize = 200;
const APPROACH_LIMIT: usize = 240;
const GIVES_UP_LIMIT: usize = 200;
const NO_APPROACH_LIMIT: usize = 240;

/// Check that the assessment carries the short versions its card needs.
pub fn validate_summary(assessment: &ProjectPlanConvergence) -> Result<(), String> {
    let summary = assessment.summary.as_ref().ok_or_else(|| {
        format!(
            "Add `summary` to the convergence JSON: short, complete sentences the owner reads first. {{\"cause\": why the plan is stuck (at most {CAUSE_LIMIT} characters)}}, plus \"approach\" ({APPROACH_LIMIT}) and \"gives_up\" ({GIVES_UP_LIMIT}) with a simpler_approach, or \"no_simpler_approach\" ({NO_APPROACH_LIMIT}) without one."
        )
    })?;
    check("summary.cause", Some(&summary.cause), CAUSE_LIMIT)?;
    let ProjectPlanConvergenceSummary {
        approach,
        gives_up,
        no_simpler_approach,
        ..
    } = summary;
    if assessment.simpler_approach.is_some() {
        check("summary.approach", approach.as_deref(), APPROACH_LIMIT)?;
        check("summary.gives_up", gives_up.as_deref(), GIVES_UP_LIMIT)?;
        absent("summary.no_simpler_approach", no_simpler_approach)
    } else {
        check(
            "summary.no_simpler_approach",
            no_simpler_approach.as_deref(),
            NO_APPROACH_LIMIT,
        )?;
        absent("summary.approach", approach)?;
        absent("summary.gives_up", gives_up)
    }
}

fn check(name: &str, text: Option<&str>, limit: usize) -> Result<(), String> {
    let text = text.map(str::trim).unwrap_or_default();
    if text.is_empty() {
        return Err(format!("{name} is required."));
    }
    let length = text.chars().count();
    if length > limit {
        return Err(format!(
            "{name} is {length} characters; the limit is {limit}. Rewrite it shorter; it is never trimmed for you."
        ));
    }
    let complete = text.ends_with(['.', '!', '?']) && !text.ends_with("...");
    if text.contains(['\n', '\r']) || !complete {
        return Err(format!(
            "{name} must be complete sentences on one line, ending in `.`, `!` or `?`."
        ));
    }
    Ok(())
}

fn absent(name: &str, text: &Option<String>) -> Result<(), String> {
    match text {
        Some(_) => Err(format!("{name} does not apply here; omit it.")),
        None => Ok(()),
    }
}

/// The card's question and the reasons under its recommendation.
pub(crate) struct Lead {
    pub question: String,
    /// `Why:` and `What you give up:` lines, or empty without usable short
    /// versions. Apps read their presence as "the question is complete".
    pub reasons: String,
}

impl Lead {
    pub(crate) fn new(assessment: &ProjectPlanConvergence, closed: bool) -> Self {
        // Unusable short versions (rounds recorded before they existed, or
        // the requirement switched off) are left out rather than trimmed.
        let summary = assessment
            .summary
            .as_ref()
            .filter(|_| validate_summary(assessment).is_ok());
        let simpler = assessment.simpler_approach.is_some();
        let ask = if closed {
            "This design is finished. Approve as-is or send back?"
        } else if simpler {
            "How should it proceed?"
        } else {
            "No better approach was found. Approve as-is or send back?"
        };
        let Some(summary) = summary else {
            return Self {
                question: format!("The plan is stuck. {ask}"),
                reasons: String::new(),
            };
        };
        let text = |value: &Option<String>| value.as_deref().unwrap_or_default().trim().to_owned();
        let (why, gives_up) = if closed {
            (
                "The design is finished, so nothing can be revised from this card, and approving accepts every open finding."
                    .to_owned(),
                "No implementation tasks are created, and the merged design cannot be resumed from this card."
                    .to_owned(),
            )
        } else if simpler {
            (text(&summary.approach), text(&summary.gives_up))
        } else {
            (
                text(&summary.no_simpler_approach),
                "Implementation waits for another round of design revision and review.".to_owned(),
            )
        };
        Self {
            question: format!("The plan is stuck. {} {ask}", summary.cause.trim()),
            reasons: format!("\nWhy: {why}\nWhat you give up: {gives_up}"),
        }
    }
}
