//! The decision card raised when a run stops without finishing.
//!
//! Pure card wording. The engine decides which card applies and carries out
//! the consequences; this crate builds the card and keeps one promise: every
//! sentence an answer adds to the item's brief is shown on the card under that
//! button before the owner presses it.

use boss_protocol::{ChoiceDisposition, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion};

#[cfg(test)]
mod tests;

pub const FIX_IT: &str = "Fix it";
pub const LEAVE_IT: &str = "Leave it";
pub const SEND_ANSWER: &str = "Send answer";
pub const PARK: &str = "Park";
pub const RERUN: &str = "Re-run as is";

/// Headline of a stop with no question and no prepared change.
pub const OPEN_HEADLINE: &str = "The worker could not finish. What should the next run do differently?";
/// Headline of a stop the worker declared temporary.
pub const TEMPORARY_HEADLINE: &str = "The worker hit a temporary failure. Run it again?";
/// Recommendation of a card nobody has reviewed yet. A forwarding coordinator
/// must replace it with its own.
pub const UNREVIEWED_RECOMMENDATION: &str = "Review the worker's explanation before choosing.";

const CONTEXT: &str = "Context:";
const RECOMMENDATION: &str = "Recommendation:";
const DETAILS: &str = "Details:";
const WAITING: &str = "The run stopped and is waiting for this answer.";
const QUEUED: &str = "This is added to the item's brief and a new run is queued.";
const FINISH_REST: &str = "Do not build the change this question asked about; finish the other findings without it.";

/// What declining a finding does to the item that was asked to fix it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decline {
    /// The finding was the item's whole scope and it has no pull request.
    Archive,
    /// The finding was the whole scope, but a pull request exists.
    Park,
    /// Other findings remain to be fixed.
    FinishRest,
}

struct Sections {
    context: String,
    /// One per button, in button order.
    actions: Vec<String>,
    recommendation: String,
    details: Option<String>,
}

fn parse(explanation: &str, buttons: &[String]) -> Option<Sections> {
    let headings: Vec<String> = std::iter::once(CONTEXT.to_owned())
        .chain(buttons.iter().map(|button| format!("{button}:")))
        .chain([RECOMMENDATION.to_owned()])
        .collect();
    let lines: Vec<&str> = explanation.lines().collect();
    let mut cursor = 0;
    let mut bodies = Vec::with_capacity(headings.len());
    for (index, heading) in headings.iter().enumerate() {
        let start = cursor + lines[cursor..].iter().position(|line| line.trim() == heading)? + 1;
        let next = headings.get(index + 1).map_or(DETAILS, String::as_str);
        cursor = lines[start..]
            .iter()
            .position(|line| line.trim() == next)
            .map_or(lines.len(), |offset| start + offset);
        bodies.push(lines[start..cursor].join("\n").trim().to_owned());
    }
    let details = lines
        .get(cursor + 1..)
        .map(|rest| rest.join("\n").trim().to_owned())
        .filter(|rest| !rest.is_empty());
    let recommendation = bodies.pop()?;
    let context = bodies.remove(0);
    Some(Sections {
        context,
        actions: bodies,
        recommendation,
        details,
    })
}

fn render(context: &str, actions: &[(&str, String)], recommendation: &str, details: &str) -> String {
    let mut out = format!("{CONTEXT}\n{context}\n");
    for (button, body) in actions {
        out.push_str(&format!("{button}:\n{body}\n"));
    }
    out.push_str(&format!("{RECOMMENDATION}\n{recommendation}"));
    if !details.trim().is_empty() {
        out.push_str(&format!("\n{DETAILS}\n{details}"));
    }
    out
}

/// An option that queues a run with `addendum` added to the brief. An addendum
/// too long to be stored on the option is left off; the engine then adds the
/// recorded answer, which carries the whole card.
fn restart_adding(label: &str, addendum: &str) -> OperatorChoiceOption {
    let addendum = addendum.trim();
    let fits = !addendum.is_empty() && addendum.chars().count() <= OperatorAnswerType::MAX_CHOICE_ADDENDUM_CHARS;
    OperatorChoiceOption {
        addendum: fits.then(|| addendum.to_owned()),
        ..OperatorChoiceOption::new(label, ChoiceDisposition::Restart)
    }
}

fn card(text: &str, options: Vec<OperatorChoiceOption>, explanation: String) -> OperatorQuestion {
    let answer_type = OperatorAnswerType::multiple_choice(options);
    OperatorQuestion {
        text: text.to_owned(),
        explanation: with_visible_changes(&explanation, &answer_type),
        answer_type,
    }
}

/// Reword a Yes/No recommendation in terms of the two buttons that replace
/// Yes and No.
fn translated_recommendation(recommendation: &str) -> String {
    for (word, button) in [("no", LEAVE_IT), ("yes", FIX_IT)] {
        for lead in ["", "i recommend "] {
            let prefix = format!("{lead}{word}");
            let Some(head) = recommendation.get(..prefix.len()) else {
                continue;
            };
            let rest = &recommendation[prefix.len()..];
            if head.eq_ignore_ascii_case(&prefix) && !rest.starts_with(|c: char| c.is_alphanumeric()) {
                let lead = if lead.is_empty() { "" } else { "I recommend " };
                return format!("{lead}{button}{rest}");
            }
        }
    }
    format!("{recommendation}\n{FIX_IT} means Yes and {LEAVE_IT} means No.")
}

/// The one card for a stop whose run already asked `asked`. `finding` is set
/// when the question decides whether a review finding gets fixed.
///
/// Returns `None` when the question is not in the labelled card shape, so the
/// caller leaves both as they are.
pub fn paired_card(asked: &OperatorQuestion, finding: Option<Decline>, details: &str) -> Option<OperatorQuestion> {
    let buttons = match &asked.answer_type {
        OperatorAnswerType::YesNo => vec!["Yes".to_owned(), "No".to_owned()],
        OperatorAnswerType::MultipleChoice { choices, .. } => choices.clone(),
        _ => return None,
    };
    let sections = parse(&asked.explanation, &buttons)?;
    let context = format!("{}\n{WAITING}", sections.context);
    let details = match &sections.details {
        Some(asked_details) => format!("{asked_details}\n\n{details}"),
        None => details.to_owned(),
    };
    let mut recommendation = sections.recommendation.clone();
    let actions: Vec<(OperatorChoiceOption, String)> = match (&asked.answer_type, finding) {
        (OperatorAnswerType::YesNo, Some(decline)) => {
            recommendation = translated_recommendation(&recommendation);
            let (yes, no) = (&sections.actions[0], &sections.actions[1]);
            let leave = match decline {
                Decline::Archive => (
                    OperatorChoiceOption::archive(LEAVE_IT),
                    format!(
                        "{no}\nNothing more is built. The finding is recorded as declined and this item is archived."
                    ),
                ),
                Decline::Park => (
                    OperatorChoiceOption::park(LEAVE_IT),
                    format!(
                        "{no}\nThe finding is recorded as declined and this item is parked. Its pull request stays as it is."
                    ),
                ),
                Decline::FinishRest => (
                    restart_adding(LEAVE_IT, FINISH_REST),
                    format!("{no}\n{FINISH_REST}\n{QUEUED}"),
                ),
            };
            vec![(restart_adding(FIX_IT, yes), format!("{yes}\n{QUEUED}")), leave]
        }
        (OperatorAnswerType::YesNo, None) => buttons
            .iter()
            .zip(&sections.actions)
            .map(|(button, body)| (restart_adding(button, body), format!("{body}\n{QUEUED}")))
            .collect(),
        (OperatorAnswerType::MultipleChoice { options, .. }, _) => options
            .iter()
            .zip(&sections.actions)
            .map(|(option, body)| match option.disposition {
                ChoiceDisposition::Resume | ChoiceDisposition::Restart => {
                    let added = option.addendum.as_deref().unwrap_or(body);
                    Some((restart_adding(&option.label, added), format!("{body}\n{QUEUED}")))
                }
                ChoiceDisposition::Archive
                | ChoiceDisposition::Park
                | ChoiceDisposition::RemoveDependency
                | ChoiceDisposition::ArchiveRevision
                | ChoiceDisposition::RetryCi
                | ChoiceDisposition::Reply => Some((option.clone(), body.clone())),
                // A stop card cannot carry these out, so such a question
                // keeps its own card.
                ChoiceDisposition::ForceMerge | ChoiceDisposition::RewriteOntoBase => None,
            })
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    let labelled: Vec<(&str, String)> = actions
        .iter()
        .map(|(option, body)| (option.label.as_str(), body.clone()))
        .collect();
    let explanation = render(&context, &labelled, &recommendation, &details);
    let options = actions.iter().map(|(option, _)| option.clone()).collect();
    Some(card(&asked.text, options, explanation))
}

/// The card for a stop with no earlier question and no prepared change: it
/// asks for the missing direction and takes a typed answer.
pub fn open_card(details: &str) -> OperatorQuestion {
    let explanation = render(
        "The worker stopped before finishing and did not ask a specific question. Running it again unchanged would stop at the same point.",
        &[
            (
                SEND_ANSWER,
                "What you type is added to this item's brief and a new run is queued.".to_owned(),
            ),
            (PARK, "The item is parked and no new run starts.".to_owned()),
        ],
        UNREVIEWED_RECOMMENDATION,
        details,
    );
    card(
        OPEN_HEADLINE,
        vec![
            OperatorChoiceOption::new(SEND_ANSWER, ChoiceDisposition::Reply),
            OperatorChoiceOption::park(PARK),
        ],
        explanation,
    )
}

/// The card for a stop the worker declared temporary: the only one that offers
/// to run the same brief again.
pub fn temporary_card(details: &str) -> OperatorQuestion {
    let explanation = render(
        "The worker stopped because of a failure it expects to pass, not because of the work itself.",
        &[
            (RERUN, "A new run is queued with the same brief.".to_owned()),
            (PARK, "The item is parked and no new run starts.".to_owned()),
        ],
        "Re-run as is, because the worker expects the problem to pass.",
        details,
    );
    card(
        TEMPORARY_HEADLINE,
        vec![
            OperatorChoiceOption::new(RERUN, ChoiceDisposition::Restart),
            OperatorChoiceOption::park(PARK),
        ],
        explanation,
    )
}

/// The answer type of a card whose brief change somebody prepared after the
/// stop: apply it, or leave the item as it is.
pub fn prepared_answer_type(brief_change: &str) -> OperatorAnswerType {
    OperatorAnswerType::multiple_choice(vec![
        restart_adding(FIX_IT, brief_change),
        OperatorChoiceOption::park(LEAVE_IT),
    ])
}

/// Add to each button's section any brief addition it does not already show.
pub fn with_visible_changes(explanation: &str, answer_type: &OperatorAnswerType) -> String {
    let OperatorAnswerType::MultipleChoice { options, .. } = answer_type else {
        return explanation.to_owned();
    };
    let headings: Vec<String> = options
        .iter()
        .map(|option| format!("{}:", option.label))
        .chain([RECOMMENDATION.to_owned(), DETAILS.to_owned()])
        .collect();
    let mut lines: Vec<String> = explanation.lines().map(str::to_owned).collect();
    for (option, heading) in options.iter().zip(&headings) {
        let Some(addendum) = option.addendum.as_deref() else {
            continue;
        };
        let Some(start) = lines.iter().position(|line| line.trim() == heading) else {
            continue;
        };
        let end = lines[start + 1..]
            .iter()
            .position(|line| headings.iter().any(|known| known == line.trim()))
            .map_or(lines.len(), |offset| start + 1 + offset);
        if !lines[start + 1..end].join("\n").contains(addendum) {
            // The blank line keeps it a paragraph of its own when rendered.
            lines.splice(end..end, [String::new(), format!("Added to the brief: {addendum}")]);
        }
    }
    lines.join("\n")
}
