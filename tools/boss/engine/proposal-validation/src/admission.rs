//! One admission boundary for owner cards. Existing refusals remain hard;
//! request content findings are observational until enforcement is introduced.

use boss_protocol::*;

/// Only admission can construct this value. Consumers may persist its fields
/// but cannot turn unchecked content into an admitted request.
#[derive(Debug)]
pub struct AdmittedRequest {
    fields: RequestFields,
}

impl AdmittedRequest {
    pub fn fields(&self) -> &RequestFields {
        &self.fields
    }
}

/// Preserve the existing validation policy of each producer. Engine-owned
/// per-finding cards and legacy worker ingress never used gatekeeper rules.
pub enum RequestAdmissionRules<'a> {
    Shadow,
    ShadowWithWiring(GatekeeperCardWiring<'a>),
    Gatekeeper { wiring: Option<GatekeeperCardWiring<'a>> },
}

/// A missing subject is useful at wire validation, before the engine resolves
/// the caller. Storage always supplies the engine-derived subject.
pub fn admit_request(
    question: &OperatorQuestion,
    subject: Option<RequestSubject>,
    producer: RequestProducer,
    rules: RequestAdmissionRules<'_>,
) -> Result<AdmittedRequest, String> {
    if let RequestAdmissionRules::Gatekeeper { wiring } = &rules {
        validate_gatekeeper_card(question)?;
        // All wired-effects enforcement enters here; callers retain their
        // existing runtime switch and pass the actual bound actions.
        if let Some(wiring) = wiring {
            validate_gatekeeper_card_wired_effects(question, wiring)?;
        }
    }
    let mut findings = Vec::new();
    let mut report = |rule, field: &str, message: String| {
        findings.push(RequestFinding {
            rule,
            field: field.into(),
            message,
        })
    };
    let labels = choice_labels(&question.answer_type);
    let mut headings = vec!["Context:".to_owned()];
    for optional in ["Why:", "Look at:", "Why no split:"] {
        if explanation_user_facing_text(&question.explanation)
            .lines()
            .any(|line| line.trim() == optional)
        {
            headings.push(optional.into());
        }
    }
    headings.extend(labels.iter().map(|label| format!("{label}:")));
    headings.extend(["Recommendation:".into(), "Details:".into()]);
    let sections = match parse_explanation_sections(&question.explanation, &headings) {
        Ok(sections) => sections,
        Err(message) => {
            report(RequestRule::ExplanationSections, "explanation", message);
            // Preserve useful labelled content even when a legacy producer
            // omits consequences. Details remains opaque in this fallback.
            labelled_sections(&question.explanation, &headings)
        }
    };
    let section = |heading: &str| {
        sections
            .iter()
            .find(|s| s.heading == heading)
            .map(|s| s.body.clone())
            .unwrap_or_default()
    };
    let reason_class =
        serde_json::from_value::<RequestReasonClass>(serde_json::Value::String(section("Why:").trim().into())).ok();
    let context = section("Context:");
    if reason_class.is_none()
        || context.trim().is_empty()
        || context.split(['.', '!', '?']).filter(|s| !s.trim().is_empty()).count() > 2
    {
        report(
            RequestRule::Reason,
            "reason",
            "Supply a reason class and at most two sentences of context.".into(),
        );
    }
    let look_at = parse_look_at(&section("Look at:"));
    if look_at.as_ref().is_none_or(|value| !valid_look_at(value)) {
        report(
            RequestRule::LookAt,
            "look_at",
            "Supply one to five narrowed pointers, or nothing_to_inspect with a reason.".into(),
        );
    }
    let wiring = match &rules {
        RequestAdmissionRules::Gatekeeper { wiring } => wiring.unwrap_or_default(),
        RequestAdmissionRules::ShadowWithWiring(wiring) => *wiring,
        RequestAdmissionRules::Shadow => GatekeeperCardWiring::default(),
    };
    let mut choices = request_choices(&question.answer_type, &labels, &section);
    for choice in &mut choices {
        choice.actions = wiring
            .bound_actions
            .iter()
            .filter(|action| choice.answer.as_ref().is_some_and(|answer| action.applies_to(answer)))
            .map(|action| action.action.clone())
            .collect();
    }
    if !(2..=6).contains(&choices.len()) || choices.iter().any(|c| c.consequence.trim().is_empty()) {
        report(
            RequestRule::Choices,
            "choices",
            "Supply two to six choices with a consequence for each.".into(),
        );
    }
    let recommendation = parse_recommendation(&section("Recommendation:"), &labels);
    if recommendation.is_none() {
        report(
            RequestRule::Recommendation,
            "recommendation",
            "Name one choice and a reason, or explain why there is no recommendation.".into(),
        );
    }
    if subject.as_ref().is_none_or(|s| s.kind_and_key().1.trim().is_empty()) {
        report(
            RequestRule::Subject,
            "subject",
            "A request needs an engine-derived subject.".into(),
        );
    }
    let premises = subject
        .as_ref()
        .map(RequestSubject::default_premises)
        .unwrap_or_default();
    if premises.is_empty() {
        report(
            RequestRule::Premises,
            "premises",
            "A request needs at least one premise.".into(),
        );
    }
    if let Some((field, message)) = question_internal_id_error(question) {
        report(RequestRule::InternalId, field, message);
    }
    if let Err(message) = question.validate_no_cli_instructions() {
        report(RequestRule::CliInstructions, "question", message);
    }
    for label in &labels {
        if let Some(message) = owner_voiced_label(label) {
            report(RequestRule::OwnerVoicedLabel, "choices", message);
        }
    }
    let visible = format!(
        "{}\n{}\n{}",
        question.text,
        explanation_user_facing_text(&question.explanation),
        labels.join("\n")
    );
    let has_pointer = matches!(&look_at, Some(RequestLookAt::Pointers { pointers }) if !pointers.is_empty() && pointers.iter().all(valid_pointer));
    if let Some(phrase) = missing_content_reference(&visible, has_pointer) {
        report(
            RequestRule::MissingContentReference,
            "question",
            format!("The visible text refers to {phrase:?} without a pointer."),
        );
    }
    if let Some(phrase) = request_process_vocabulary(&visible) {
        report(
            RequestRule::ProcessVocabulary,
            "question",
            format!("Move process wording {phrase:?} to Details."),
        );
    }
    Ok(AdmittedRequest {
        fields: RequestFields::builder()
            .answer_type(question.answer_type.clone())
            .complete_item_on_yes(wiring.complete_item_on_yes)
            .choices(choices)
            .details(section("Details:"))
            .premises(premises)
            .producer(producer)
            .reason(RequestReason {
                class: reason_class,
                explanation: context,
            })
            .maybe_subject(subject)
            .maybe_look_at(look_at)
            .maybe_recommendation(recommendation)
            .verdict(RequestShadowVerdict { findings })
            .build(),
    })
}

fn choice_labels(answer_type: &OperatorAnswerType) -> Vec<String> {
    match answer_type {
        OperatorAnswerType::MultipleChoice { choices, .. } | OperatorAnswerType::PerItemChoice { choices, .. } => {
            choices.clone()
        }
        OperatorAnswerType::CreatePrerequisiteTask {
            option_labels: Some(labels),
            ..
        } => {
            let (yes, no) = labels.headings();
            vec![yes.trim_end_matches(':').into(), no.trim_end_matches(':').into()]
        }
        _ => vec!["Yes".into(), "No".into()],
    }
}

fn request_choices(
    answer_type: &OperatorAnswerType,
    labels: &[String],
    section: &impl Fn(&str) -> String,
) -> Vec<RequestChoice> {
    labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let (answer, option) = match answer_type {
                OperatorAnswerType::MultipleChoice { options, .. } => (
                    Some(OperatorAnswer::MultipleChoice { value: label.clone() }),
                    options.iter().find(|o| &o.label == label).cloned(),
                ),
                OperatorAnswerType::PerItemChoice { .. } => (None, None),
                _ => (Some(OperatorAnswer::YesNo { value: index == 0 }), None),
            };
            RequestChoice {
                actions: Vec::new(),
                answer,
                consequence: section(&format!("{label}:")),
                label: label.clone(),
                option,
            }
        })
        .collect()
}

fn labelled_sections(raw: &str, headings: &[String]) -> Vec<ExplanationSection> {
    let mut sections: Vec<ExplanationSection> = Vec::new();
    for line in raw.lines() {
        if sections.last().is_none_or(|s| s.heading != "Details:") && headings.iter().any(|h| h == line.trim()) {
            sections.push(ExplanationSection {
                heading: line.trim().into(),
                body: String::new(),
            });
        } else if let Some(section) = sections.last_mut() {
            if !section.body.is_empty() {
                section.body.push('\n');
            }
            section.body.push_str(line);
        }
    }
    for section in &mut sections {
        section.body = section.body.trim_matches('\n').into();
    }
    sections
}

fn parse_look_at(raw: &str) -> Option<RequestLookAt> {
    if raw.trim().is_empty() {
        return None;
    }
    // A typed value or one JSON pointer per line. Bare PR URLs never qualify.
    serde_json::from_str(raw).ok().or_else(|| {
        raw.lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<RequestPointer>, _>>()
            .ok()
            .map(|pointers| RequestLookAt::Pointers { pointers })
    })
}

fn valid_look_at(value: &RequestLookAt) -> bool {
    match value {
        RequestLookAt::NothingToInspect { reason } => !reason.trim().is_empty(),
        RequestLookAt::Pointers { pointers } => (1..=5).contains(&pointers.len()) && pointers.iter().all(valid_pointer),
    }
}

fn valid_pointer(pointer: &RequestPointer) -> bool {
    let nonempty = |text: &str| !text.trim().is_empty();
    match pointer {
        RequestPointer::PrFile {
            pr_url,
            path,
            start_line,
            end_line,
        } => nonempty(pr_url) && nonempty(path) && *start_line > 0 && end_line >= start_line,
        RequestPointer::CiJob { url } => nonempty(url),
        RequestPointer::ReviewFinding { finding_id } => nonempty(finding_id),
        RequestPointer::DocumentAnchor { path, anchor } => nonempty(path) && nonempty(anchor),
        RequestPointer::WorkItem { work_item_id } => nonempty(work_item_id),
        RequestPointer::StagedBatch { planner_run_id } => nonempty(planner_run_id),
    }
}

fn parse_recommendation(raw: &str, labels: &[String]) -> Option<RequestRecommendation> {
    let raw = raw.trim();
    let lower = raw.to_lowercase();
    if let Some(reason) = lower.strip_prefix("no recommendation") {
        if reason.trim_matches([' ', ':', ',', '.']).is_empty() {
            return None;
        }
        return Some(RequestRecommendation::NoRecommendation { reason: raw.into() });
    }
    let candidate = lower
        .strip_prefix("i recommend ")
        .or_else(|| lower.strip_prefix("recommend "))
        .unwrap_or(&lower);
    labels.iter().find_map(|label| {
        let label_lower = label.to_lowercase();
        let reason = candidate.strip_prefix(&label_lower)?;
        if reason.starts_with(char::is_alphanumeric) || reason.trim_matches([' ', ':', ',', '.']).is_empty() {
            return None;
        }
        Some(RequestRecommendation::Choice {
            label: label.clone(),
            reason: raw.into(),
        })
    })
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
