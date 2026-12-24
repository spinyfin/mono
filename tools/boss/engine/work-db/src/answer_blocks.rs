//! Render answered-question addenda appended to resumed worker briefs,
//! preserving who actually answered so coordinator or engine answers are never
//! mislabelled as repo owner approval.

use boss_protocol::{OperatorAnswerType, OperatorQuestionView, StatusActor};

/// Coarse provenance category for whoever recorded an operator-question answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnswerAuthor {
    Human,
    BackgroundCoordinator,
    InteractiveCoordinator,
    Engine,
    Boothby,
    Progression,
    Unknown,
}

impl AnswerAuthor {
    pub(crate) fn from_actor(actor: &str) -> Self {
        match actor.parse::<StatusActor>() {
            Ok(StatusActor::Human) => Self::Human,
            Ok(StatusActor::BgCoordinator) => Self::BackgroundCoordinator,
            Ok(StatusActor::Boss) => Self::InteractiveCoordinator,
            Ok(StatusActor::Engine) => Self::Engine,
            Ok(StatusActor::Boothby) => Self::Boothby,
            Ok(StatusActor::Progression) => Self::Progression,
            Err(_) => Self::Unknown,
        }
    }

    pub(crate) fn is_human(self) -> bool {
        self == Self::Human
    }

    pub(crate) fn approval_heading(self) -> &'static str {
        match self {
            Self::Human => "Repo owner approval",
            Self::BackgroundCoordinator => "Background coordinator answer",
            Self::InteractiveCoordinator => "Interactive coordinator answer",
            Self::Engine | Self::Boothby | Self::Progression | Self::Unknown => "Recorded answer",
        }
    }

    pub(crate) fn recorded_heading(self) -> &'static str {
        match self {
            Self::Human | Self::Engine | Self::Boothby | Self::Progression | Self::Unknown => "Recorded answer",
            Self::BackgroundCoordinator => "Background coordinator answer",
            Self::InteractiveCoordinator => "Interactive coordinator answer",
        }
    }

    pub(crate) fn display_actor(self) -> &'static str {
        match self {
            Self::Human => "the repo owner",
            Self::BackgroundCoordinator => "the background coordinator",
            Self::InteractiveCoordinator => "the interactive coordinator",
            Self::Engine => "the engine",
            Self::Boothby => "Boothby",
            Self::Progression => "the progression service",
            Self::Unknown => "an unrecognised actor",
        }
    }

    pub(crate) fn display_actor_capitalized(self) -> &'static str {
        match self {
            Self::Human => "The repo owner",
            Self::BackgroundCoordinator => "The background coordinator",
            Self::InteractiveCoordinator => "The interactive coordinator",
            Self::Engine => "The engine",
            Self::Boothby => "Boothby",
            Self::Progression => "The progression service",
            Self::Unknown => "An unrecognised actor",
        }
    }
}

/// No on a plain yes-no or ordinary prerequisite question: record the
/// declined path and grant nothing, matching [`choice_block`].
pub(crate) fn declined_block(question: &OperatorQuestionView, timestamp: &str, actor: &str) -> String {
    let author = AnswerAuthor::from_actor(actor);
    let no_label = question.answer_type.option_labels().map(|labels| labels.no.as_str());
    let mut lines = format!(
        "\n\n---\n\n## {} ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Answer:** {}\n",
        author.recorded_heading(),
        question.text,
        no_label.unwrap_or("No")
    );
    if !author.is_human() {
        lines.push_str(&format!("- **Answered by:** {} (`{actor}`)\n", author.display_actor()));
    }
    let no_heading = format!("{}:", no_label.unwrap_or("No"));
    if let Some(no_path) = boss_protocol::explanation_section(&question.explanation, &no_heading) {
        lines.push_str(&format!(
            "- **The worker's {} path:** {no_path}\n",
            no_label.unwrap_or("No")
        ));
    }
    let footer = if author.is_human() {
        "The repo owner recorded this decline on the kanban. Proceed with the declined path named above. It grants no authorization: it does not authorize bypassing any check or exceeding any limit.\n".to_owned()
    } else {
        format!(
            "{} recorded this decline (not the repo owner). Proceed with the declined path named above. It grants no authorization: it does not authorize bypassing any check or exceeding any limit, and must not be cited as repo owner approval in the PR body.\n",
            author.display_actor_capitalized()
        )
    };
    lines.push_str(&format!(
        "- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
{footer}",
        question.explanation, question.execution_id
    ));
    lines
}

/// Body of `heading` inside a structured decision card explanation, stopping
/// at the next known card section heading so `Context:` does not absorb `Yes:`
/// or `No:` outcomes (or round-limit task lists).
fn card_section(explanation: &str, heading: &str) -> Option<String> {
    let mut in_section = false;
    let mut body = Vec::new();
    for line in explanation.lines() {
        let trimmed = line.trim();
        if !in_section {
            if trimmed == heading {
                in_section = true;
            }
            continue;
        }
        if matches!(trimmed, "Context:" | "Yes:" | "No:" | "Recommendation:" | "Details:") {
            break;
        }
        if !trimmed.is_empty() {
            body.push(trimmed);
        }
    }
    if body.is_empty() { None } else { Some(body.join(" ")) }
}

/// The brief addendum when the owner answers No to a project-plan card: the
/// question, the answer, what the card said it means, and the review findings,
/// so the next worker revises the plan instead of asking again.
pub(crate) fn plan_returned_block(
    question: &OperatorQuestionView,
    findings: &[String],
    review_summary: Option<&str>,
    timestamp: &str,
    actor: &str,
) -> String {
    let author = AnswerAuthor::from_actor(actor);
    let mut lines = format!(
        "\n\n---\n\n## {} on the project plan ({timestamp})\n\n- **Question asked:** {}\n- **Answer:** No\n",
        author.recorded_heading(),
        question.text,
    );
    if !author.is_human() {
        lines.push_str(&format!("- **Answered by:** {} (`{actor}`)\n", author.display_actor()));
    }
    for (label, section) in [("Context of the question", "Context:"), ("What No means", "No:")] {
        if let Some(text) = card_section(&question.explanation, section) {
            lines.push_str(&format!("- **{label}:** {text}\n"));
        }
    }
    if !findings.is_empty() {
        lines.push_str("\nEditorial review findings returned by owner decision:\n");
        for finding in findings {
            lines.push_str(&format!("- {finding}\n"));
        }
    } else if let Some(summary) = review_summary {
        lines.push_str(&format!("\nReview notes written before the decision:\n{summary}\n"));
    }
    lines.push_str(
        "\nThis decision is made; do not ask it again. Revise the implementation plan to match it and resubmit via `boss propose project-plan`.\n",
    );
    lines
}

/// The brief addendum for a multiple-choice answer: the chosen option,
/// verbatim, plus any structured per-option addendum. Unlike
/// [`authorization_block`] it grants nothing beyond the decision itself.
pub(crate) fn choice_block(question: &OperatorQuestionView, choice: &str, timestamp: &str, actor: &str) -> String {
    let author = AnswerAuthor::from_actor(actor);
    let options = match &question.answer_type {
        OperatorAnswerType::MultipleChoice { choices, .. } | OperatorAnswerType::PerItemChoice { choices, .. } => {
            choices.join(" / ")
        }
        _ => String::new(),
    };
    let addendum_line = question
        .answer_type
        .choice_option(choice)
        .and_then(|option| option.addendum.as_deref())
        .map_or_else(String::new, |addendum| format!("- **Option addendum:** {addendum}\n"));
    if author.is_human() {
        return format!(
            "\n\n---\n\n## Recorded answer ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Options offered:** {options}\n\
- **Operator chose:** {choice}\n\
{addendum_line}\
- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
The operator recorded this choice on the kanban. Proceed with the chosen option. It decides exactly the question above and nothing broader: it does not authorize bypassing any check or exceeding any limit.\n",
            question.text, question.explanation, question.execution_id
        );
    }
    format!(
        "\n\n---\n\n## {} ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Options offered:** {options}\n\
- **Answered by:** {} (`{actor}`)\n\
- **Choice:** {choice}\n\
{addendum_line}\
- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
{} recorded this choice (not the repo owner). Proceed with the chosen option. It decides exactly the question above and nothing broader: it does not authorize bypassing any check, exceeding any limit, or confirming an owner-only gate. Do not cite repo owner approval in the PR body for this answer.\n",
        author.recorded_heading(),
        question.text,
        author.display_actor(),
        question.explanation,
        question.execution_id,
        author.display_actor_capitalized(),
    )
}

/// The brief addendum for an affirmative yes/no answer. Only an answer recorded
/// by a human (`"human"`) is rendered as repo owner approval; coordinator and
/// engine answers explicitly disclaim human-granted approval.
pub(crate) fn authorization_block(question: &OperatorQuestionView, timestamp: &str, actor: &str) -> String {
    let author = AnswerAuthor::from_actor(actor);
    if author.is_human() {
        return format!(
            "\n\n---\n\n## Repo owner approval ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Answer:** Yes\n\
- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
The repo owner recorded this answer. It is explicit, human-granted approval for exactly what the question asks and nothing broader. Treat it as the authorization the worker rules require before relaxing a check or exceeding a limit for this task; state in the PR body that this was approved by the repo owner on the date above. It does not authorize bypassing any other check, and it does not change what the repository's checks enforce.\n",
            question.text, question.explanation, question.execution_id
        );
    }
    format!(
        "\n\n---\n\n## {} ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Answer:** Yes\n\
- **Answered by:** {} (`{actor}`)\n\
- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
This answer was recorded by {}, not by the repo owner. It is not human-granted approval: it does not authorize relaxing a check, exceeding a limit, or confirming an owner-only gate. Do not cite repo owner approval in the PR body for this answer. If a rule or gate requires repo owner approval, ask the owner instead.\n",
        author.approval_heading(),
        question.text,
        author.display_actor(),
        question.explanation,
        question.execution_id,
        author.display_actor(),
    )
}

/// The human-only bypass answer to a split-vs-file-count-bypass question: keep
/// this change in one PR, recording the approved file count separately from the
/// free-form bypass reason. Callers must enforce `actor == "human"` before
/// invoking this function.
pub(crate) fn file_count_bypass_authorization_block(
    question: &OperatorQuestionView,
    spec: &boss_protocol::FileCountBypassSpec,
    timestamp: &str,
) -> String {
    // Split / Bypass limit records the No option. No-coherent-split records Yes
    // (keep one PR). A question asked before options were named records "No".
    let answer = if question.answer_type.no_coherent_split().is_some() {
        "Yes"
    } else {
        question
            .answer_type
            .option_labels()
            .map_or("No", |labels| labels.no.as_str())
    };
    format!(
        "\n\n---\n\n## Repo owner approval ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Answer:** {answer} — keep this change in one PR\n\
- **Authorized exception:** change/file-count for this PR only, up to {} files (repository limit {})\n\
- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
The repo owner recorded this answer. It is explicit, human-granted approval to finish this change as a single PR by declaring `BYPASS_CHANGE_FILE_COUNT=Split-vs-bypass question answered {answer} by the repo owner on {timestamp}; one-PR exception for this PR only` in the commit description. Checkleft does not enforce the approved count. Before pushing, compare the non-deleted file count from `jj diff --stat` against the PR base with the approved bound above and ask again if it is over. It does not authorize bypassing any other check, raising any other limit, or using the exception on a different PR. State in the PR body that this file-count exception was approved by the repo owner on the date above.\n",
        question.text, spec.files, spec.limit, question.explanation, question.execution_id
    )
}

/// Answer-time policy shared by all owner-only refusal paths.
pub(crate) fn human_answer_guards_enabled(conn: &rusqlite::Connection) -> anyhow::Result<bool> {
    use rusqlite::OptionalExtension;
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = 'human_answer_guards'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

#[cfg(test)]
mod author_label_tests {
    use super::*;

    #[test]
    fn service_and_unknown_authors_are_distinct_from_engine() {
        assert_eq!(AnswerAuthor::from_actor("boothby").display_actor(), "Boothby");
        assert_eq!(
            AnswerAuthor::from_actor("progression").display_actor(),
            "the progression service"
        );
        assert_eq!(
            AnswerAuthor::from_actor("future_service").display_actor(),
            "an unrecognised actor"
        );
        assert_eq!(AnswerAuthor::from_actor("engine").display_actor(), "the engine");
    }
}
