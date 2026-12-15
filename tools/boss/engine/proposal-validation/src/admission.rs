//! Request admission: the one validator every question producer passes
//! through before its text is stored.
//!
//! This entry ships in shadow mode. The checks that already exist keep their
//! current hard-refusal behaviour at each call site (`validate_gatekeeper_card`
//! and its wired-effects companion at background-reviewer card inserts,
//! `validate_no_cli_instructions` where it already runs). The contract parse,
//! the two new lints, and the structural field rules only record a would-refuse
//! verdict in `request_json`; nothing new is refused. Enforcement is a later
//! entry behind `request_admission_enforce`.
//!
//! [`AdmittedRequest`] can only be built here. Its fields are private and there
//! is no public constructor, so a stored request always carries the verdict
//! this module computed.

use boss_protocol::{
    AdmissionVerdict, GatekeeperCardWiring, OperatorQuestion, RequestFields, RequestProducer, RequestSubject,
    RequestViolation, owner_voiced_label, parse_explanation_sections, process_vocabulary, question_internal_id_error,
    request_choice_labels, request_fields_from_question, unshown_content_reference,
};
use serde::Serialize;

/// Which pre-existing validators stay hard at a call site. Every site keeps
/// exactly the refusals it had before admission existed; the new contract
/// lints are always shadow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionPolicy {
    /// `validate_gatekeeper_card`, the background-reviewer card validator.
    pub gatekeeper_card: bool,
    /// `OperatorQuestion::validate_no_cli_instructions`.
    pub cli_instructions: bool,
}

impl AdmissionPolicy {
    /// Worker insert: upstream proposal validation already ran the existing
    /// lints, so admission only records.
    pub const fn worker_insert() -> Self {
        Self {
            gatekeeper_card: false,
            cli_instructions: false,
        }
    }

    /// Reviewer card insert: preserve the existing card refusals.
    pub const fn reviewer_card() -> Self {
        Self {
            gatekeeper_card: true,
            cli_instructions: false,
        }
    }

    /// Origin-gap cards, which already enforce both validators.
    pub const fn reviewer_card_with_cli() -> Self {
        Self {
            gatekeeper_card: true,
            cli_instructions: true,
        }
    }

    /// Re-derive fields for a row after its text was already admitted.
    pub const fn none() -> Self {
        Self {
            gatekeeper_card: false,
            cli_instructions: false,
        }
    }
}

/// Everything admission needs to derive the fields. The subject comes from
/// engine context, never from the question text.
#[derive(Debug, Clone)]
pub struct AdmissionInput<'a> {
    pub question: &'a OperatorQuestion,
    pub subject: Option<RequestSubject>,
    pub producer: RequestProducer,
    pub policy: AdmissionPolicy,
    /// Engine-wired answer effects for this card. Supplied only where the
    /// caller already enforces `validate_gatekeeper_card_wired_effects`; the
    /// check stays a hard refusal here, exactly as at that call site.
    pub wiring: Option<GatekeeperCardWiring<'a>>,
}

/// A question admitted by [`admit_request`]. The only way to obtain one is to
/// call that function; the fields are private and there is no `new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedRequest {
    question: OperatorQuestion,
    fields: RequestFields,
    verdict: AdmissionVerdict,
}

impl AdmittedRequest {
    pub fn question(&self) -> &OperatorQuestion {
        &self.question
    }

    pub fn fields(&self) -> &RequestFields {
        &self.fields
    }

    pub fn verdict(&self) -> &AdmissionVerdict {
        &self.verdict
    }

    pub fn subject(&self) -> Option<&RequestSubject> {
        self.fields.subject.as_ref()
    }

    pub fn subject_kind(&self) -> Option<&'static str> {
        self.fields.subject.as_ref().map(|subject| subject.kind.as_str())
    }

    pub fn subject_key(&self) -> Option<&str> {
        self.fields.subject.as_ref().map(|subject| subject.key.as_str())
    }

    /// The value stored in `operator_questions.request_json`: the fields plus
    /// the admission verdict that produced them.
    pub fn request_json(&self) -> serde_json::Result<String> {
        #[derive(Serialize)]
        struct StoredRequest<'a> {
            #[serde(flatten)]
            fields: &'a RequestFields,
            admission: &'a AdmissionVerdict,
        }
        serde_json::to_string(&StoredRequest {
            fields: &self.fields,
            admission: &self.verdict,
        })
    }
}

/// Admit a question and derive its request fields.
///
/// Returns `Err` only for the pre-existing checks selected by
/// [`AdmissionPolicy`] and the optional wired-effects context — exactly the
/// hard refusals the call site had before. Every other finding is shadow: the
/// returned value still carries the question, its fields, and a verdict with
/// `would_refuse` set.
pub fn admit_request(input: AdmissionInput<'_>) -> Result<AdmittedRequest, String> {
    if input.policy.gatekeeper_card {
        boss_protocol::validate_gatekeeper_card(input.question)?;
    }
    if let Some(wiring) = &input.wiring {
        boss_protocol::validate_gatekeeper_card_wired_effects(input.question, wiring)?;
    }
    if input.policy.cli_instructions {
        input.question.validate_no_cli_instructions()?;
    }

    let mut violations = Vec::new();
    if let Some((field, message)) = question_internal_id_error(input.question) {
        violations.push(RequestViolation::new("internal_id", field, message));
    }
    if let Err(message) = input.question.validate_no_cli_instructions() {
        violations.push(RequestViolation::new("owner_facing_leak", "question", message));
    }
    for label in request_choice_labels(&input.question.answer_type) {
        if let Some(opening) = owner_voiced_label(&label) {
            violations.push(RequestViolation::new(
                "owner_voiced_label",
                "question.answer_type.choices",
                format!("`{label}` speaks as the person answering (`{opening}`)"),
            ));
        }
    }

    let (fields, mut parse_violations) = request_fields_from_question(input.question, input.subject, input.producer);
    violations.append(&mut parse_violations);

    if fields.subject.is_none() {
        violations.push(RequestViolation::new(
            "missing_subject",
            "subject",
            "the request has no subject the owner can open",
        ));
    }
    if fields.reason.is_none() {
        violations.push(RequestViolation::new(
            "missing_reason_class",
            "question.explanation.why",
            "the request has no `Why:` reason class",
        ));
    }
    if fields.look_at.is_empty() {
        violations.push(RequestViolation::new(
            "missing_look_at",
            "question.explanation.look_at",
            "the request has no `Look at:` pointer to what the owner should inspect",
        ));
    } else if fields.look_at.len() > 5 {
        violations.push(RequestViolation::new(
            "too_many_look_at",
            "question.explanation.look_at",
            "the request names more than five things to inspect",
        ));
    }
    if !(2..=6).contains(&fields.choices.len()) {
        violations.push(RequestViolation::new(
            "invalid_choice_count",
            "question.answer_type",
            "the request must offer two to six choices",
        ));
    }
    for (index, choice) in fields.choices.iter().enumerate() {
        if choice.consequence.trim().is_empty() {
            violations.push(RequestViolation::new(
                "missing_consequence",
                format!("choices[{index}]"),
                format!("`{}` has no consequence", choice.label),
            ));
        }
    }
    if fields.recommendation.is_none() {
        violations.push(RequestViolation::new(
            "missing_recommendation",
            "question.explanation.recommendation",
            "the request has no `Recommendation:` section",
        ));
    }
    if fields.premises.is_empty() {
        violations.push(RequestViolation::new(
            "missing_premises",
            "premises",
            "the request has no premise the engine can check",
        ));
    }

    // Owner-visible text is everything except `Details:`, which holds
    // technical evidence. Parse the same labelled sections the fields came
    // from so `## Details` and label-like lines inside evidence are excluded.
    let parsed = parse_explanation_sections(
        &input.question.explanation,
        &request_choice_labels(&input.question.answer_type),
    );
    let mut visible = input.question.text.clone();
    for (heading, lines) in &parsed.sections {
        // `Why:` is a closed-set class, `Look at:` holds typed pointers
        // (a path may legitimately contain an internal file name), and
        // `Details:` is technical evidence. None of them is narrative.
        if matches!(heading.as_str(), "Details:" | "Why:" | "Look at:" | "Why no split:") {
            continue;
        }
        for line in lines {
            visible.push('\n');
            visible.push_str(line);
        }
    }
    for choice in &fields.choices {
        visible.push('\n');
        visible.push_str(&choice.label);
        visible.push('\n');
        visible.push_str(&choice.consequence);
    }
    if fields.look_at.is_empty()
        && let Some(reference) = unshown_content_reference(&visible)
    {
        violations.push(RequestViolation::new(
            "unshown_content_reference",
            "question",
            format!("the text refers to `{reference}`, but the request has no look-at pointer to that content"),
        ));
    }
    if let Some(phrase) = process_vocabulary(&visible) {
        violations.push(RequestViolation::new(
            "process_vocabulary",
            "question",
            format!("`{phrase}` describes how the request reached the owner, not the decision"),
        ));
    }

    let verdict = AdmissionVerdict {
        would_refuse: !violations.is_empty(),
        violations,
        producer: input.producer,
    };
    Ok(AdmittedRequest {
        question: input.question.clone(),
        fields,
        verdict,
    })
}
