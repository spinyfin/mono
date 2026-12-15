//! Typed content contract for an owner-facing request (design §3).
//!
//! A [`RequestFields`] value is stored beside an [`OperatorQuestion`](super::proposal::OperatorQuestion)
//! in `operator_questions.request_json`. It is deliberately not part of the
//! question itself: the question keeps its wire shape, while the engine derives
//! these fields once at admission and the app renders them instead of parsing
//! prose a second time.
//!
//! The parser in this module lives beside the protocol types so the CLI and
//! the engine share one definition. It maps the labelled explanation sections
//! (`Context:`, `Yes:`, `No:`, `Recommendation:`, `Details:`, `Why:`,
//! `Look at:`) to the fields, and is the only place that prose is parsed.

use serde::{Deserialize, Serialize};

/// What an owner can open to act on a request. The engine sets this from the
/// caller's context; it is never free text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestSubject {
    pub kind: RequestSubjectKind,
    /// Canonical work-item id, project id, or document path.
    pub key: String,
    /// The bound pull request, when the subject has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// The anchor inside a document subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
}

impl RequestSubject {
    pub fn work_item(id: impl Into<String>, pr_url: Option<String>) -> Self {
        Self {
            kind: RequestSubjectKind::WorkItem,
            key: id.into(),
            pr_url,
            anchor: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestSubjectKind {
    WorkItem,
    Project,
    Document,
}

impl RequestSubjectKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkItem => "work_item",
            Self::Project => "project",
            Self::Document => "document",
        }
    }
}

impl std::str::FromStr for RequestSubjectKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "work_item" => Ok(Self::WorkItem),
            "project" => Ok(Self::Project),
            "document" => Ok(Self::Document),
            _ => Err(format!("unknown request subject kind `{value}`")),
        }
    }
}

/// Why the owner is being asked, drawn from a closed set so the card can
/// render a fixed phrase instead of process narrative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestReasonClass {
    OwnerOnlyAction,
    BuildChangingChoice,
    AutomaticRemediesExhausted,
    ConflictingInstructions,
    ReleaseHeldForConfirmation,
}

impl RequestReasonClass {
    pub const ALL: [Self; 5] = [
        Self::OwnerOnlyAction,
        Self::BuildChangingChoice,
        Self::AutomaticRemediesExhausted,
        Self::ConflictingInstructions,
        Self::ReleaseHeldForConfirmation,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OwnerOnlyAction => "owner_only_action",
            Self::BuildChangingChoice => "build_changing_choice",
            Self::AutomaticRemediesExhausted => "automatic_remedies_exhausted",
            Self::ConflictingInstructions => "conflicting_instructions",
            Self::ReleaseHeldForConfirmation => "release_held_for_confirmation",
        }
    }

    /// Fixed owner-facing phrase for the class.
    pub const fn fixed_phrase(self) -> &'static str {
        match self {
            Self::OwnerOnlyAction => "Only you can take this action.",
            Self::BuildChangingChoice => "This choice changes what gets built.",
            Self::AutomaticRemediesExhausted => "Automatic remedies are exhausted.",
            Self::ConflictingInstructions => "The instructions conflict.",
            Self::ReleaseHeldForConfirmation => "A release is held for your confirmation.",
        }
    }

    /// Parse the `Why:` section spelling. Accepts the canonical snake-case
    /// value and the plain-language forms a worker may write.
    pub fn parse(text: &str) -> Option<Self> {
        let normalized = text
            .trim()
            .trim_end_matches(['.', ':', ';'])
            .to_ascii_lowercase()
            .replace(['-', ' '], "_");
        Self::ALL
            .into_iter()
            .find(|class| class.as_str() == normalized)
            .or_else(|| match normalized.as_str() {
                "an_action_only_the_owner_may_take" | "owner_only" | "only_you_can_take_this_action" => {
                    Some(Self::OwnerOnlyAction)
                }
                "a_choice_that_changes_what_gets_built" | "build_changing" | "this_choice_changes_what_gets_built" => {
                    Some(Self::BuildChangingChoice)
                }
                "automatic_remedies_are_exhausted" | "remedies_exhausted" => Some(Self::AutomaticRemediesExhausted),
                "instructions_conflict" | "instructions_that_conflict" | "the_instructions_conflict" => {
                    Some(Self::ConflictingInstructions)
                }
                "release_held" | "a_release_held_for_confirmation" | "a_release_is_held_for_your_confirmation" => {
                    Some(Self::ReleaseHeldForConfirmation)
                }
                _ => None,
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestReason {
    pub class: RequestReasonClass,
    /// At most two plain sentences on why this one is being asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A narrowed thing to inspect. A bare PR link is not a pointer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LookAtPointer {
    PrFile {
        path: String,
        start_line: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_line: Option<u32>,
    },
    CiJob {
        job: String,
    },
    ReviewFinding {
        finding_id: String,
    },
    DocumentAnchor {
        path: String,
        anchor: String,
    },
    WorkItem {
        id: String,
    },
    StagedBatch {
        id: String,
    },
    NothingToInspect {
        reason: String,
    },
}

impl std::fmt::Display for LookAtPointer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PrFile {
                path,
                start_line,
                end_line,
            } => match end_line {
                Some(end) if end != start_line => write!(f, "pr-file {path}:{start_line}-{end}"),
                _ => write!(f, "pr-file {path}:{start_line}"),
            },
            Self::CiJob { job } => write!(f, "ci-job {job}"),
            Self::ReviewFinding { finding_id } => write!(f, "finding {finding_id}"),
            Self::DocumentAnchor { path, anchor } => write!(f, "doc {path}#{anchor}"),
            Self::WorkItem { id } => write!(f, "work-item {id}"),
            Self::StagedBatch { id } => write!(f, "staged-batch {id}"),
            Self::NothingToInspect { reason } => write!(f, "nothing {reason}"),
        }
    }
}

/// Parse one line of the fixed `Look at:` form. Returns `Ok(None)` for a
/// blank line and an error for a bare PR link or an unknown pointer form.
pub fn parse_look_at_pointer(line: &str) -> Result<Option<LookAtPointer>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Err(
            "a bare PR link is not a pointer; name the PR file and lines, a CI job, a review finding, \
             a document anchor, a work item, or a staged batch"
                .into(),
        );
    }
    let (kind, rest) = trimmed
        .split_once(char::is_whitespace)
        .map(|(kind, rest)| (kind, rest.trim()))
        .unwrap_or((trimmed, ""));
    let require = |value: &str, what: &str| {
        if value.is_empty() {
            Err(format!("`{kind}` needs {what}"))
        } else {
            Ok(value.to_owned())
        }
    };
    let pointer = match kind {
        "pr-file" => {
            let (path, lines) = rest
                .rsplit_once(':')
                .ok_or_else(|| "`pr-file` needs `path:line` or `path:start-end`".to_owned())?;
            let path = require(path.trim(), "a path")?;
            let (start, end) = match lines.split_once('-') {
                Some((start, end)) => (start, Some(end)),
                None => (lines, None),
            };
            let parse_line = |value: &str| {
                value
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|line| *line > 0)
                    .ok_or_else(|| format!("`pr-file` line range `{lines}` must be positive line numbers"))
            };
            let start_line = parse_line(start)?;
            let end_line = end.map(parse_line).transpose()?;
            if end_line.is_some_and(|end| end < start_line) {
                return Err(format!("`pr-file` line range `{lines}` ends before it starts"));
            }
            LookAtPointer::PrFile {
                path,
                start_line,
                end_line,
            }
        }
        "ci-job" => LookAtPointer::CiJob {
            job: require(rest, "a job name or url")?,
        },
        "finding" => LookAtPointer::ReviewFinding {
            finding_id: require(rest, "a finding id")?,
        },
        "doc" => {
            let (path, anchor) = rest
                .split_once('#')
                .ok_or_else(|| "`doc` needs `path#anchor`".to_owned())?;
            LookAtPointer::DocumentAnchor {
                path: require(path.trim(), "a document path")?,
                anchor: require(anchor.trim(), "an anchor")?,
            }
        }
        "work-item" => LookAtPointer::WorkItem {
            id: require(rest, "a work item id")?,
        },
        "staged-batch" => LookAtPointer::StagedBatch {
            id: require(rest, "a staged batch id")?,
        },
        "nothing" | "nothing-to-inspect" => LookAtPointer::NothingToInspect {
            reason: require(rest, "a reason")?,
        },
        _ => {
            return Err(format!(
                "`{kind}` is not a look-at pointer; expected `pr-file`, `ci-job`, `finding`, `doc`, \
                 `work-item`, `staged-batch`, or `nothing`"
            ));
        }
    };
    Ok(Some(pointer))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestChoice {
    pub label: String,
    /// One sentence on what the engine does next when this choice is picked.
    pub consequence: String,
}

/// A recommendation, or an explicit "no recommendation" with its reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRecommendation {
    /// The recommended choice label; `None` means no recommendation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    pub reason: String,
}

/// A typed fact the engine can check. The default set is derived from the
/// subject; a producer may add more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestPremise {
    WorkItemOpen,
    PrOpen,
    AskingRunWaiting,
    CheckFailing { check: String },
    DependencyUnmet { prerequisite: String },
    FindingOpen { finding: String },
    ProducerReconciles,
}

/// Which kind of producer raised the request. Stored for measurement and
/// never rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestProducer {
    Worker,
    Reviewer,
    Engine,
    BgForwardedVerbatim,
    BgRewritten,
    BgRaised,
    FailOpenPassthrough,
}

/// The stored request-fields value. `request_json` also carries the admission
/// verdict beside these fields, so this type intentionally does not deny
/// unknown keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RequestFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<RequestSubject>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RequestReason>,
    #[serde(default)]
    pub look_at: Vec<LookAtPointer>,
    #[serde(default)]
    pub choices: Vec<RequestChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<RequestRecommendation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(default)]
    pub premises: Vec<RequestPremise>,
    pub producer: RequestProducer,
}

/// One reason a request would be refused. Recorded in shadow mode; hard
/// refusals reuse the existing validators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestViolation {
    pub rule: String,
    pub field: String,
    pub message: String,
}

impl RequestViolation {
    pub fn new(rule: impl Into<String>, field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            rule: rule.into(),
            field: field.into(),
            message: message.into(),
        }
    }
}

/// The shadow verdict stored inside `request_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionVerdict {
    pub would_refuse: bool,
    #[serde(default)]
    pub violations: Vec<RequestViolation>,
    pub producer: RequestProducer,
}

/// The labelled sections of an explanation. `sections` keeps every section in
/// order, including choice-labelled ones (`Yes:`, `No:`, or a multiple-choice
/// label), so callers can read a consequence by heading.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ParsedExplanation {
    pub context: Vec<String>,
    pub yes: Vec<String>,
    pub no: Vec<String>,
    pub recommendation: Vec<String>,
    pub details: Vec<String>,
    pub why: Vec<String>,
    pub look_at: Vec<String>,
    pub sections: Vec<(String, Vec<String>)>,
}

impl ParsedExplanation {
    /// Body lines of the first section whose heading matches `heading`
    /// (`Yes` or `Yes:` both work).
    pub fn section(&self, heading: &str) -> Option<&[String]> {
        let heading = heading.trim_end_matches(':');
        self.sections
            .iter()
            .find(|(name, _)| name.trim_end_matches(':') == heading)
            .map(|(_, lines)| lines.as_slice())
    }
}

/// Section labels the parser always recognizes. Choice labels are supplied by
/// the caller so arbitrary multiple-choice headings are recognized too.
const KNOWN_SECTIONS: [&str; 8] = [
    "Context:",
    "Yes:",
    "No:",
    "Recommendation:",
    "Details:",
    "Why:",
    "Look at:",
    "Why no split:",
];

/// Parse an explanation into its labelled sections. A body before the first
/// heading is treated as `Context:` so older free-form explanations still
/// yield a reason note.
pub fn parse_explanation_sections(explanation: &str, choice_labels: &[String]) -> ParsedExplanation {
    let choice_headings: Vec<String> = choice_labels.iter().map(|label| format!("{label}:")).collect();
    let mut parsed = ParsedExplanation::default();
    let mut current = "Context:".to_owned();
    let mut current_lines: Vec<String> = Vec::new();
    let mut in_details = false;

    let flush = |parsed: &mut ParsedExplanation, heading: &str, lines: &mut Vec<String>| {
        let body = std::mem::take(lines);
        if body.is_empty() {
            return;
        }
        match heading {
            "Context:" => parsed.context.extend(body.iter().cloned()),
            "Yes:" => parsed.yes.extend(body.iter().cloned()),
            "No:" => parsed.no.extend(body.iter().cloned()),
            "Recommendation:" => parsed.recommendation.extend(body.iter().cloned()),
            "Details:" => parsed.details.extend(body.iter().cloned()),
            "Why:" => parsed.why.extend(body.iter().cloned()),
            "Look at:" => parsed.look_at.extend(body.iter().cloned()),
            _ => {}
        }
        parsed.sections.push((heading.to_owned(), body));
    };

    for line in explanation.lines() {
        let trimmed = line.trim();
        // `Details:` is terminal: everything after it is verbatim evidence,
        // even lines that look like labels. This matches the CLI's rule that
        // technical evidence may contain arbitrary text.
        if in_details {
            if !trimmed.is_empty() {
                current_lines.push(trimmed.to_owned());
            }
            continue;
        }
        let is_details = trimmed == "## Details" || trimmed == "Details:" || trimmed.starts_with("Details:");
        let known =
            KNOWN_SECTIONS.contains(&trimmed) || choice_headings.iter().any(|heading| heading == trimmed) || is_details;
        if known {
            flush(&mut parsed, &current, &mut current_lines);
            current = if is_details {
                "Details:".to_owned()
            } else {
                trimmed.to_owned()
            };
            if is_details {
                in_details = true;
            }
            if let Some(rest) = trimmed.strip_prefix("Details:")
                && !rest.trim().is_empty()
            {
                current_lines.push(rest.trim().to_owned());
            }
            continue;
        }
        if !trimmed.is_empty() {
            current_lines.push(trimmed.to_owned());
        }
    }
    flush(&mut parsed, &current, &mut current_lines);
    parsed
}

/// The choice labels whose explanation headings carry their consequences.
pub fn request_choice_labels(answer_type: &super::proposal::OperatorAnswerType) -> Vec<String> {
    use super::proposal::OperatorAnswerType;
    match answer_type {
        OperatorAnswerType::YesNo => vec!["Yes".into(), "No".into()],
        OperatorAnswerType::MultipleChoice { choices, .. } => choices.clone(),
        OperatorAnswerType::CreatePrerequisiteTask { option_labels, .. } => match option_labels {
            Some(labels) => vec![labels.yes.clone(), labels.no.clone()],
            None => vec!["Yes".into(), "No".into()],
        },
        OperatorAnswerType::LinkPrerequisiteTask { .. } => vec!["Yes".into(), "No".into()],
        OperatorAnswerType::PerItemChoice { .. } => Vec::new(),
    }
}

/// Default premises the engine can check for a subject.
pub fn default_premises(subject: Option<&RequestSubject>) -> Vec<RequestPremise> {
    match subject.map(|subject| subject.kind) {
        Some(RequestSubjectKind::WorkItem | RequestSubjectKind::Project) => {
            vec![RequestPremise::WorkItemOpen]
        }
        Some(RequestSubjectKind::Document) | None => Vec::new(),
    }
}

fn joined(lines: &[String]) -> String {
    lines.join(" ")
}

/// The label a recommendation names. Accepts the forms workers use:
/// `Yes, because …`, `I recommend Yes because …`, `No recommendation: …`.
fn recommendation_choice(text: &str, labels: &[String]) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("no recommendation") {
        return None;
    }
    for label in labels {
        let label_lower = label.to_ascii_lowercase();
        for prefix in ["", "i recommend ", "recommend ", "i'd recommend ", "we recommend "] {
            let candidate = format!("{prefix}{label_lower}");
            if let Some(rest) = lower.strip_prefix(&candidate)
                && rest.chars().next().is_none_or(|c| !c.is_alphanumeric())
            {
                return Some(label.clone());
            }
        }
    }
    None
}

/// Derive the typed fields from a stored question and its caller context.
/// Parse problems that the owner-visible contract cares about are returned as
/// violations; the caller decides whether they are hard or shadow.
pub fn request_fields_from_question(
    question: &super::proposal::OperatorQuestion,
    subject: Option<RequestSubject>,
    producer: RequestProducer,
) -> (RequestFields, Vec<RequestViolation>) {
    let labels = request_choice_labels(&question.answer_type);
    let parsed = parse_explanation_sections(&question.explanation, &labels);
    let mut violations = Vec::new();

    let reason = match parsed.why.first().map(|line| RequestReasonClass::parse(line)) {
        Some(Some(class)) => {
            let note = joined(&parsed.context);
            Some(RequestReason {
                class,
                note: (!note.trim().is_empty()).then_some(note),
            })
        }
        Some(None) => {
            violations.push(RequestViolation::new(
                "invalid_reason_class",
                "question.explanation.why",
                format!(
                    "`Why:` must name one of: {}",
                    RequestReasonClass::ALL
                        .iter()
                        .map(|class| class.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
            None
        }
        None => None,
    };

    let mut look_at = Vec::new();
    for line in &parsed.look_at {
        match parse_look_at_pointer(line) {
            Ok(Some(pointer)) => look_at.push(pointer),
            Ok(None) => {}
            Err(message) => violations.push(RequestViolation::new(
                "invalid_look_at",
                "question.explanation.look_at",
                message,
            )),
        }
    }

    let choices = labels
        .iter()
        .map(|label| RequestChoice {
            label: label.clone(),
            consequence: parsed.section(label).map(joined).unwrap_or_default(),
        })
        .collect();

    let recommendation = {
        let text = joined(&parsed.recommendation);
        if text.trim().is_empty() {
            None
        } else {
            let choice = recommendation_choice(&text, &labels);
            Some(RequestRecommendation { choice, reason: text })
        }
    };

    let details = (!parsed.details.is_empty()).then(|| parsed.details.join("\n"));
    let premises = default_premises(subject.as_ref());
    (
        RequestFields {
            subject,
            reason,
            look_at,
            choices,
            recommendation,
            details,
            premises,
            producer,
        },
        violations,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::proposal::{OperatorAnswerType, OperatorQuestion};

    fn question(explanation: &str) -> OperatorQuestion {
        OperatorQuestion {
            text: "Proceed with the change?".into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: explanation.into(),
        }
    }

    #[test]
    fn parses_all_labelled_sections_into_fields() {
        let parsed = parse_explanation_sections(
            "Context:\nThe release is waiting.\nWhy:\nrelease_held_for_confirmation\n\
             Look at:\npr-file tools/boss/engine/work-db/src/lib.rs:10-20\nci-job buildkite/mono\n\
             Yes:\nShip it now.\nNo:\nHold the release.\nRecommendation:\nYes, because CI is green.\n\
             Details:\nFull log at https://example.test/log",
            &["Yes".into(), "No".into()],
        );
        assert_eq!(parsed.context, ["The release is waiting."]);
        assert_eq!(parsed.why, ["release_held_for_confirmation"]);
        assert_eq!(parsed.look_at.len(), 2);
        assert_eq!(parsed.yes, ["Ship it now."]);
        assert_eq!(parsed.no, ["Hold the release."]);
        assert_eq!(parsed.recommendation, ["Yes, because CI is green."]);
        assert_eq!(parsed.details, ["Full log at https://example.test/log"]);
    }

    #[test]
    fn reason_class_parses_its_own_fixed_phrase() {
        for class in RequestReasonClass::ALL {
            assert_eq!(RequestReasonClass::parse(class.fixed_phrase()), Some(class));
        }
    }

    #[test]
    fn parses_fixed_pointer_forms_and_rejects_a_bare_pr_link() {
        assert_eq!(
            parse_look_at_pointer("pr-file src/lib.rs:12-18").unwrap(),
            Some(LookAtPointer::PrFile {
                path: "src/lib.rs".into(),
                start_line: 12,
                end_line: Some(18),
            })
        );
        assert_eq!(
            parse_look_at_pointer("doc docs/design.md#section-3").unwrap(),
            Some(LookAtPointer::DocumentAnchor {
                path: "docs/design.md".into(),
                anchor: "section-3".into(),
            })
        );
        assert_eq!(
            parse_look_at_pointer("nothing the change is mechanical").unwrap(),
            Some(LookAtPointer::NothingToInspect {
                reason: "the change is mechanical".into(),
            })
        );
        let error = parse_look_at_pointer("https://github.com/o/r/pull/12").unwrap_err();
        assert!(error.contains("bare PR link"), "{error}");
    }

    #[test]
    fn derives_reason_consequences_recommendation_and_premises() {
        let (fields, violations) = request_fields_from_question(
            &question(
                "Context:\nOnly the owner can rotate the credential.\nWhy:\nowner_only_action\n\
                 Look at:\nwork-item task_example\nYes:\nRotate it now.\nNo:\nLeave it until Monday.\n\
                 Recommendation:\nYes, because the old credential expires tonight.",
            ),
            Some(RequestSubject::work_item("task_example", None)),
            RequestProducer::Worker,
        );
        assert!(violations.is_empty(), "{violations:?}");
        assert_eq!(
            fields.reason.as_ref().unwrap().class,
            RequestReasonClass::OwnerOnlyAction
        );
        assert_eq!(
            fields.reason.as_ref().unwrap().note.as_deref(),
            Some("Only the owner can rotate the credential.")
        );
        assert_eq!(fields.choices.len(), 2);
        assert_eq!(fields.choices[0].consequence, "Rotate it now.");
        assert_eq!(fields.recommendation.as_ref().unwrap().choice.as_deref(), Some("Yes"));
        assert_eq!(fields.premises, [RequestPremise::WorkItemOpen]);
    }

    #[test]
    fn details_is_terminal_and_keeps_label_like_lines() {
        let parsed = parse_explanation_sections(
            "Context:\nA decision.\nYes:\nDo it.\nNo:\nDon't.\nRecommendation:\nYes.\n\
             Details:\nEvidence\nContext:\nverbatim",
            &["Yes".into(), "No".into()],
        );
        assert_eq!(parsed.context, ["A decision."]);
        assert_eq!(parsed.details, ["Evidence", "Context:", "verbatim"]);
    }

    #[test]
    fn missing_why_and_look_at_are_left_for_admission_to_flag() {
        let (fields, violations) = request_fields_from_question(
            &question("Context:\nSomething.\nYes:\nDo it.\nNo:\nDon't.\nRecommendation:\nYes."),
            Some(RequestSubject::work_item("task_example", None)),
            RequestProducer::Worker,
        );
        assert!(violations.is_empty(), "{violations:?}");
        assert!(fields.reason.is_none());
        assert!(fields.look_at.is_empty());
    }

    #[test]
    fn recommendation_recognizes_an_explicit_no_recommendation() {
        let (fields, _) = request_fields_from_question(
            &question(
                "Context:\nUnclear.\nWhy:\nconflicting_instructions\nLook at:\nnothing to inspect\n\
                 Yes:\nTry A.\nNo:\nTry B.\nRecommendation:\nNo recommendation: the evidence is split.",
            ),
            Some(RequestSubject::work_item("task_example", None)),
            RequestProducer::Worker,
        );
        assert_eq!(fields.recommendation.unwrap().choice, None);
    }

    #[test]
    fn recommendation_recognizes_the_workers_i_recommend_form() {
        let (fields, _) = request_fields_from_question(
            &question(
                "Context:\nA choice.\nWhy:\nbuild_changing_choice\nLook at:\nwork-item task_example\n\
                 Yes:\nBuild it.\nNo:\nDon't.\nRecommendation:\nI recommend No because the risk is high.",
            ),
            Some(RequestSubject::work_item("task_example", None)),
            RequestProducer::Worker,
        );
        assert_eq!(fields.recommendation.unwrap().choice.as_deref(), Some("No"));
    }
}
