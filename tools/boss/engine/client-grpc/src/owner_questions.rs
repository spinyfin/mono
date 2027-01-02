//! Mapping, ordering, deduplication, and kill-switch stripping for open owner
//! questions served over phone `BoardService`.
//!
//! Only `Task::operator_question` on non-archived family members qualifies,
//! matching `review_section.rs::has_open_owner_question` and the macOS client's
//! `ChatViewModel+SortHelpers.swift::hasOpenOwnerQuestion`. Non-question
//! `NavigatorSection::NeedsAttention` entries (agents waiting for input, parked
//! items, failed recoveries, exhausted CI repair, and follow-up groups) stay
//! excluded, and `pending_gatekeeper` rows never reach `open_operator_questions`.

use std::collections::BTreeSet;

use boss_work_db::AnswerConsequence;

use boss_protocol::{
    AnswerAction, AnswerCardKind, AnswerOptionLabels, ChoiceDisposition, OperatorAnswerType, OperatorChoiceItem,
    OperatorQuestionOriginalSnapshot, OperatorQuestionProvenance, OperatorQuestionProvenanceOrigin,
    OperatorQuestionSubject, OperatorQuestionView, OwnerAction, ScopeDeferralRecord, ScopeDeferralStatus, Task,
    TaskStatus,
};
use boss_protocol_client::v1::{
    NavigatorCard, NavigatorFrame, NavigatorSection, OwnerQuestion, OwnerQuestionAnswerChoice, OwnerQuestionChoiceItem,
    OwnerQuestionKind, OwnerQuestionOptionLabels, OwnerQuestionOriginalSnapshot, OwnerQuestionPrerequisiteTask,
    OwnerQuestionProvenance, OwnerQuestionProvenanceOrigin, OwnerQuestionScopeDeferral,
    OwnerQuestionScopeDeferralRecord, OwnerQuestionSubject, OwnerQuestionSummary, WorkItem, navigator_frame,
};

/// Both full `WorkItem.owner_questions` and compact stream summaries for one
/// family, deduplicated by `question_id` and sorted oldest `asked_at` first
/// (missing/unparseable timestamps last), then `question_id` ascending.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct FamilyOwnerQuestions {
    pub full: Vec<OwnerQuestion>,
    pub summaries: Vec<OwnerQuestionSummary>,
}

/// Collect open owner questions across a family's non-archived tasks.
///
/// If the same `question_id` appears via more than one route/member, it is
/// emitted once.
pub fn for_family<'a>(members: impl IntoIterator<Item = &'a Task>) -> FamilyOwnerQuestions {
    let mut entries: Vec<(Option<i64>, &Task, &OperatorQuestionView)> = members
        .into_iter()
        .filter(|task| task.status != TaskStatus::Archived)
        .filter_map(|task| {
            let question = task.operator_question.as_ref()?;
            Some((parse_asked_at_epoch_seconds(&question.asked_at), task, question))
        })
        .collect();
    entries.sort_by(|left, right| {
        compare_asked_at(left.0, right.0)
            .then_with(|| left.2.id.cmp(&right.2.id))
            .then_with(|| left.1.id.cmp(&right.1.id))
    });
    let mut seen_ids = BTreeSet::new();
    let mut full = Vec::new();
    let mut summaries = Vec::new();
    for (_, task, question) in entries {
        if !seen_ids.insert(question.id.clone()) {
            continue;
        }
        let item = owner_question_from_view(&task.id, question);
        summaries.push(summary_from_full(&item));
        full.push(item);
    }
    FamilyOwnerQuestions { full, summaries }
}

/// Group open owner questions across a product tree by family root id.
///
/// Archived tasks and tasks without `operator_question` are skipped. Each
/// question is grouped under `task.navigator.root_task_id`, falling back to
/// `task.id` when no navigator projection is attached.
pub fn group_by_root<'a>(
    tasks: impl IntoIterator<Item = &'a Task>,
) -> std::collections::HashMap<&'a str, FamilyOwnerQuestions> {
    // Prefer the held PR card over its scope-decision chore. Stable task ids
    // break all remaining ties, independently of tree iteration order.
    let mut candidates: Vec<&Task> = tasks
        .into_iter()
        .filter(|task| task.status != TaskStatus::Archived && task.operator_question.is_some())
        .collect();
    candidates.sort_by_key(|task| (task.created_via.starts_with("pr_review:scope:"), &task.id));
    let mut seen_ids = BTreeSet::new();
    let mut grouped: std::collections::HashMap<&'a str, Vec<&'a Task>> = std::collections::HashMap::new();
    for task in candidates {
        let question = task.operator_question.as_ref().expect("filtered open question");
        if !seen_ids.insert(&question.id) {
            continue;
        }
        let root_id = task
            .navigator
            .as_deref()
            .map(|nav| nav.root_task_id.as_str())
            .unwrap_or(task.id.as_str());
        grouped.entry(root_id).or_default().push(task);
    }
    grouped
        .into_iter()
        .map(|(root_id, members)| (root_id, for_family(members)))
        .collect()
}

/// Build the `NavigatorCard.sort_key` for a Needs Attention card so byte-wise
/// ascending order matches `needsAttentionDateSort`: oldest question `asked_at`
/// first, missing/unparseable timestamps last, then `root_id` ascending.
pub fn sort_key(questions: &[OwnerQuestionSummary], root_id: &str) -> String {
    let oldest = questions
        .iter()
        .map(|q| parse_asked_at_epoch_seconds(&q.asked_at))
        .min_by(|left, right| compare_asked_at(*left, *right))
        .flatten();
    match oldest {
        Some(ts) => format!("0|{}|{root_id}", ordered(ts)),
        None => format!("1|{root_id}"),
    }
}

/// Convert a compact summary view from a full [`OwnerQuestion`].
pub fn summary_from_full(question: &OwnerQuestion) -> OwnerQuestionSummary {
    OwnerQuestionSummary {
        question_id: question.question_id.clone(),
        work_item_id: question.work_item_id.clone(),
        text: question.text.clone(),
        kind: question.kind,
        asked_at: question.asked_at.clone(),
        preparing: question.preparing,
        content_version: question.content_version.clone(),
    }
}

/// Strip owner-question data, and the cards a subscriber must not see, from a
/// frame.
///
/// A subscriber that did not request Needs Attention gets none of its cards.
/// One that did, while `client_owner_questions` is disabled, keeps actionable
/// human-task cards (without their questions, in human-task order) and loses
/// every other Needs Attention card.
///
/// Delta frames move stripped cards into `removed_root_ids` so clients
/// immediately drop them if the kill switch flips off mid-stream.
pub fn strip_owner_questions_from_frame(
    frame: &mut NavigatorFrame,
    needs_attention_requested: bool,
    questions_enabled: bool,
) {
    if needs_attention_requested && questions_enabled {
        return;
    }
    // Clears the card's questions and reports whether it stays on the stream.
    let strip = |card: &mut NavigatorCard| {
        card.owner_questions.clear();
        if NavigatorSection::try_from(card.section) != Ok(NavigatorSection::NeedsAttention) {
            return true;
        }
        match &card.human_task_sort_key {
            Some(key) if needs_attention_requested => {
                card.sort_key.clone_from(key);
                true
            }
            _ => false,
        }
    };
    match frame.body.as_mut() {
        Some(navigator_frame::Body::Snapshot(snapshot)) => {
            snapshot.cards.retain_mut(strip);
        }
        Some(navigator_frame::Body::Delta(delta)) => {
            let mut removed: BTreeSet<String> = delta.removed_root_ids.drain(..).collect();
            let mut kept = Vec::with_capacity(delta.upserted_cards.len());
            for mut card in delta.upserted_cards.drain(..) {
                if strip(&mut card) {
                    kept.push(card);
                } else {
                    removed.insert(card.root_id);
                }
            }
            delta.upserted_cards = kept;
            delta.removed_root_ids = removed.into_iter().collect();
        }
        Some(navigator_frame::Body::CaughtUp(_)) | None => {}
    }
}

/// Clear all owner-question fields from a `WorkItem` response when
/// `client_owner_questions` is disabled. An actionable human-task card stays in
/// Needs Attention; any other Needs Attention card loses its section.
pub fn strip_owner_questions_from_work_item(item: &mut WorkItem) {
    item.owner_questions.clear();
    if let Some(card) = item.card.as_mut() {
        card.owner_questions.clear();
        if NavigatorSection::try_from(card.section) == Ok(NavigatorSection::NeedsAttention) {
            match &card.human_task_sort_key {
                Some(key) => card.sort_key.clone_from(key),
                None => card.section = NavigatorSection::Unspecified as i32,
            }
        }
    }
}

/// Map a projected `OperatorQuestionView` onto the full client proto message.
pub fn owner_question_from_view(work_item_id: &str, question: &OperatorQuestionView) -> OwnerQuestion {
    let mut prerequisite_task = None;
    let mut choices = Vec::new();
    let mut choice_items = Vec::new();
    let mut bulk_labels = Vec::new();
    let mut option_labels = None;
    let mut subject = None;
    let mut scope_deferral = None;

    let kind = match &question.answer_type {
        OperatorAnswerType::YesNo => OwnerQuestionKind::YesNo,
        OperatorAnswerType::YesNoWait { name, brief } => {
            prerequisite_task = Some(OwnerQuestionPrerequisiteTask {
                name: name.clone(),
                brief: brief.clone(),
                pr_url: None,
                existing: false,
                confirmed_by_person: true,
            });
            OwnerQuestionKind::YesNoWait
        }
        OperatorAnswerType::CreatePrerequisiteTask {
            name,
            brief,
            option_labels: labels,
            ..
        } => {
            prerequisite_task = Some(OwnerQuestionPrerequisiteTask {
                name: name.clone(),
                brief: brief.clone(),
                pr_url: None,
                existing: false,
                confirmed_by_person: false,
            });
            option_labels = labels.as_ref().map(map_option_labels);
            OwnerQuestionKind::CreatePrerequisiteTask
        }
        OperatorAnswerType::LinkPrerequisiteTask { name, pr_url, .. } => {
            prerequisite_task = Some(OwnerQuestionPrerequisiteTask {
                name: name.clone(),
                brief: String::new(),
                pr_url: pr_url.clone(),
                existing: true,
                confirmed_by_person: false,
            });
            OwnerQuestionKind::LinkPrerequisiteTask
        }
        OperatorAnswerType::MultipleChoice {
            choices: wire_choices,
            scope_deferral: deferral,
            ..
        } => {
            choices = wire_choices.clone();
            scope_deferral = deferral.as_deref().map(map_scope_deferral);
            OwnerQuestionKind::MultipleChoice
        }
        OperatorAnswerType::PerItemChoice {
            items,
            choices: wire_choices,
            bulk_labels: wire_bulk,
            subject: wire_subject,
        } => {
            choices = wire_choices.clone();
            bulk_labels = wire_bulk.clone();
            subject = wire_subject.as_ref().map(map_subject);
            choice_items = items.iter().map(map_choice_item).collect();
            OwnerQuestionKind::PerItemChoice
        }
        OperatorAnswerType::Prompt => OwnerQuestionKind::Prompt,
    };

    OwnerQuestion {
        question_id: question.id.clone(),
        work_item_id: work_item_id.to_owned(),
        text: question.text.clone(),
        kind: kind as i32,
        asked_at: question.asked_at.clone(),
        preparing: question.preparing,
        content_version: content_version(work_item_id, question),
        explanation: question.explanation.clone(),
        run_summary: question.run_summary.clone(),
        prerequisite_task,
        choices,
        choice_items,
        bulk_labels,
        option_labels,
        subject,
        scope_deferral,
        provenance: question.provenance.as_deref().map(map_provenance),
        storage_kind: question.question_kind.clone(),
        execution_id: (!question.execution_id.is_empty()).then(|| question.execution_id.clone()),
        answer_choices: answer_choices_from_view(question),
    }
}

/// The "no" button on a wait question. The apps compare this with the label
/// they recommend, so the two must read the same.
const NO_WAIT_LABEL: &str = "No, wait";
const EFFECT_ARCHIVE: &str = "This archives the work.";
pub(crate) const EFFECT_PARK: &str = "This parks the work.";
pub(crate) const EFFECT_ARCHIVE_REVISION: &str = "This archives the revision.";
pub(crate) const EFFECT_MERGE: &str = "This requests a merge.";
const EFFECT_MERGE_PR: &str = "This approves the pull request and merges it once checks pass.";
const EFFECT_LEAVE_IN_REVIEW: &str = "This leaves the pull request in review and does not merge it.";
const EFFECT_FORCE_MERGE: &str = "This runs the conflict fix again, resolving the conflicts in place.";
const EFFECT_REWRITE_ONTO_BASE: &str = "This archives the parked conflict fix and starts a rewrite on the new base.";
const EFFECT_DECLINE_FOLLOWUP: &str = "This declines the follow-up and archives its task.";
const EFFECT_DECLINE_DESIGN_FOLLOWUP: &str = "This declines the follow-up and archives its whole project.";
const EFFECT_ARCHIVE_FOLLOWUPS: &str = "This archives the follow-up tasks for the deferred work.";
const EFFECT_ALLOWS_MERGE: &str = "If no finding stays in scope, the pull request can then merge.";
const EFFECT_CLOSE_ITEM: &str = "This closes the item.";
const EFFECT_UNKNOWN: &str = "Boss could not check what this answer does.";
pub(crate) const EFFECT_STOP_WORKER: &str = "This stops the worker.";
pub(crate) const EFFECT_FILE_COUNT: &str = "This grants an exception to the file-count limit.";
pub(crate) const EFFECT_PREREQUISITE: &str = "This parks this work until the other task is done.";

/// Engine-authored answer buttons from the stored question type. Bound
/// `stop-worker` / `merge` confirmations are overlaid later from the proposal
/// payload because they are not on `OperatorQuestionView`.
pub fn answer_choices_from_view(question: &OperatorQuestionView) -> Vec<OwnerQuestionAnswerChoice> {
    match &question.answer_type {
        OperatorAnswerType::YesNo => yes_no_choices(None, None, None),
        OperatorAnswerType::YesNoWait { .. } => {
            vec![choice("Yes", None), choice(NO_WAIT_LABEL, Some(EFFECT_PREREQUISITE))]
        }
        OperatorAnswerType::CreatePrerequisiteTask {
            name,
            brief,
            file_count_bypass,
            option_labels,
            ..
        } => {
            let empty_split = name.trim().is_empty() && brief.trim().is_empty();
            let yes_effect = if empty_split && file_count_bypass.is_some() {
                Some(EFFECT_FILE_COUNT)
            } else {
                Some(EFFECT_PREREQUISITE)
            };
            let no_effect = if file_count_bypass.is_some() && !empty_split {
                Some(EFFECT_FILE_COUNT)
            } else {
                None
            };
            yes_no_choices(option_labels.as_ref(), yes_effect, no_effect)
        }
        OperatorAnswerType::LinkPrerequisiteTask { .. } => yes_no_choices(None, Some(EFFECT_PREREQUISITE), None),
        OperatorAnswerType::MultipleChoice { choices, options, .. } => {
            if options.is_empty() {
                choices.iter().map(|label| choice(label, None)).collect()
            } else {
                options
                    .iter()
                    .map(|option| choice(&option.label, confirmation_for_disposition(option.disposition)))
                    .collect()
            }
        }
        OperatorAnswerType::PerItemChoice { choices, .. } => choices.iter().map(|label| choice(label, None)).collect(),
        OperatorAnswerType::Prompt => Vec::new(),
    }
}

/// Overlay the effects that follow from which decision card this is, on top
/// of the marks its option dispositions already gave.
pub fn apply_card_confirmations(question: &mut OwnerQuestion, card: &AnswerCardKind) {
    match card {
        AnswerCardKind::Plain => {}
        AnswerCardKind::MergeDecision {
            merge_label,
            leave_label,
        } => {
            upsert_choice(question, merge_label, EFFECT_MERGE_PR);
            upsert_choice(question, leave_label, EFFECT_LEAVE_IN_REVIEW);
        }
        AnswerCardKind::ForwardedFollowup { design_project } => {
            let effect = if *design_project {
                EFFECT_DECLINE_DESIGN_FOLLOWUP
            } else {
                EFFECT_DECLINE_FOLLOWUP
            };
            for label in labels_for_bound_answer(question, "no") {
                upsert_choice(question, &label, effect);
            }
        }
    }
}

/// Overlay what else the answer transaction does for particular answers.
pub fn apply_consequence_confirmations(question: &mut OwnerQuestion, consequences: &[(String, AnswerConsequence)]) {
    // A card that states what each choice does is the only source for that:
    // the general follow-up wording would be false on it.
    let card_states_effects = question
        .scope_deferral
        .iter()
        .chain(
            question
                .choice_items
                .iter()
                .filter_map(|item| item.scope_deferral.as_ref()),
        )
        .any(|scope| !scope.choice_effects.is_empty());
    for (answer, consequence) in consequences {
        let effect = match consequence {
            AnswerConsequence::ArchivesFollowups if card_states_effects => continue,
            AnswerConsequence::ArchivesFollowups => EFFECT_ARCHIVE_FOLLOWUPS,
            AnswerConsequence::AllowsMerge => EFFECT_ALLOWS_MERGE,
            AnswerConsequence::ClosesItem => EFFECT_CLOSE_ITEM,
        };
        for label in labels_for_bound_answer(question, answer) {
            upsert_choice(question, &label, effect);
        }
    }
}

/// Require confirmation for every answer: used when the card behind the
/// question could not be read, so no answer is known to be harmless.
pub fn mark_answer_effects_unknown(question: &mut OwnerQuestion) {
    for choice in &mut question.answer_choices {
        if !choice.needs_confirmation {
            choice.needs_confirmation = true;
            choice.confirmation_effect = EFFECT_UNKNOWN.to_owned();
        }
    }
}

/// Overlay confirmation marks from bound `answer_actions` on the proposal
/// payload. Matching is by answer token (`yes`/`no` or the option label).
pub fn apply_bound_action_confirmations(question: &mut OwnerQuestion, actions: &[AnswerAction]) {
    for action in actions {
        let Some(effect) = confirmation_for_owner_action(&action.action) else {
            continue;
        };
        for label in labels_for_bound_answer(question, &action.answer) {
            upsert_choice(question, &label, effect);
        }
    }
}

fn yes_no_choices(
    labels: Option<&AnswerOptionLabels>,
    yes_effect: Option<&'static str>,
    no_effect: Option<&'static str>,
) -> Vec<OwnerQuestionAnswerChoice> {
    let yes = labels
        .map(|labels| labels.yes.as_str())
        .filter(|label| !label.is_empty())
        .unwrap_or("Yes");
    let no = labels
        .map(|labels| labels.no.as_str())
        .filter(|label| !label.is_empty())
        .unwrap_or("No");
    vec![choice(yes, yes_effect), choice(no, no_effect)]
}

fn choice(label: impl Into<String>, effect: Option<&'static str>) -> OwnerQuestionAnswerChoice {
    OwnerQuestionAnswerChoice {
        label: label.into(),
        needs_confirmation: effect.is_some(),
        confirmation_effect: effect.unwrap_or("").to_owned(),
    }
}

fn confirmation_for_disposition(disposition: ChoiceDisposition) -> Option<&'static str> {
    match disposition {
        ChoiceDisposition::Archive => Some(EFFECT_ARCHIVE),
        ChoiceDisposition::Park => Some(EFFECT_PARK),
        ChoiceDisposition::ArchiveRevision => Some(EFFECT_ARCHIVE_REVISION),
        ChoiceDisposition::ForceMerge => Some(EFFECT_FORCE_MERGE),
        ChoiceDisposition::RewriteOntoBase => Some(EFFECT_REWRITE_ONTO_BASE),
        ChoiceDisposition::Resume
        | ChoiceDisposition::RemoveDependency
        | ChoiceDisposition::Restart
        | ChoiceDisposition::RetryCi => None,
    }
}

fn confirmation_for_owner_action(action: &OwnerAction) -> Option<&'static str> {
    match action {
        OwnerAction::ArchiveRevision { .. } => Some(EFFECT_ARCHIVE_REVISION),
        OwnerAction::StopWorker { .. } => Some(EFFECT_STOP_WORKER),
        OwnerAction::Merge { .. } => Some(EFFECT_MERGE),
        OwnerAction::Start { .. } | OwnerAction::Undepend { .. } | OwnerAction::SetPriority { .. } => None,
    }
}

fn labels_for_bound_answer(question: &OwnerQuestion, answer: &str) -> Vec<String> {
    let token = answer.trim();
    let yes = question
        .option_labels
        .as_ref()
        .map(|labels| labels.yes.as_str())
        .filter(|label| !label.is_empty())
        .unwrap_or("Yes");
    let no = question
        .option_labels
        .as_ref()
        .map(|labels| labels.no.as_str())
        .filter(|label| !label.is_empty())
        .unwrap_or(if question.kind == OwnerQuestionKind::YesNoWait as i32 {
            NO_WAIT_LABEL
        } else {
            "No"
        });
    if token.eq_ignore_ascii_case("yes") {
        vec![yes.to_owned()]
    } else if token.eq_ignore_ascii_case("no") {
        vec![no.to_owned()]
    } else {
        vec![token.to_owned()]
    }
}

fn upsert_choice(question: &mut OwnerQuestion, label: &str, effect: &'static str) {
    if let Some(existing) = question.answer_choices.iter_mut().find(|choice| choice.label == label) {
        existing.needs_confirmation = true;
        existing.confirmation_effect = effect.to_owned();
        return;
    }
    question.answer_choices.push(choice(label, Some(effect)));
}

/// Parse `asked_at` (decimal epoch seconds or lenient ISO 8601 / RFC 3339).
/// Returns `None` when empty or unparseable so callers sort it last.
pub(crate) fn parse_asked_at_epoch_seconds(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .parse::<i64>()
        .ok()
        .or_else(|| boss_engine_utils::iso8601::parse_iso8601_lenient(trimmed))
}

fn compare_asked_at(left: Option<i64>, right: Option<i64>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(l), Some(r)) => l.cmp(&r),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn ordered(value: i64) -> String {
    format!("{:020}", (i128::from(value) - i128::from(i64::MIN)) as u128)
}

/// Deterministic non-cryptographic content version digest (two independent
/// 64-bit FNV-1a lanes plus byte length) over the owning id and serialized
/// question payload. Changes whenever wording, explanation, options,
/// provenance, or `preparing` change in place under the same question id.
fn content_version(work_item_id: &str, question: &OperatorQuestionView) -> String {
    let bytes = serde_json::to_vec(&(work_item_id, question)).unwrap_or_default();
    let lane_a = fnv1a_64(0xcbf2_9ce4_8422_2325, 0x0000_0100_0000_01b3, &bytes);
    let lane_b = fnv1a_64(0x8422_2325_cbf2_9ce4, 0x0000_0100_0000_021d, &bytes);
    format!("v1-{lane_a:016x}{lane_b:016x}-{}", bytes.len())
}

fn fnv1a_64(seed: u64, prime: u64, bytes: &[u8]) -> u64 {
    let mut hash = seed;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(prime);
    }
    hash
}

fn map_option_labels(labels: &AnswerOptionLabels) -> OwnerQuestionOptionLabels {
    OwnerQuestionOptionLabels {
        yes: labels.yes.clone(),
        no: labels.no.clone(),
    }
}

fn map_subject(subject: &OperatorQuestionSubject) -> OwnerQuestionSubject {
    OwnerQuestionSubject {
        pr_number: subject.pr_number,
        pr_url: subject.pr_url.clone(),
        work_item_id: subject.work_item_id.clone(),
        work_item_name: subject.work_item_name.clone(),
    }
}

fn map_scope_deferral_record(record: &ScopeDeferralRecord) -> OwnerQuestionScopeDeferralRecord {
    OwnerQuestionScopeDeferralRecord {
        id: record.id.clone(),
        work_item_id: record.work_item_id.clone(),
        summary: record.summary.clone(),
        display_id: record.display_id.clone(),
        status: record.status.clone(),
        pr_url: record.pr_url.clone(),
        reason: record.reason.clone(),
    }
}

fn map_scope_deferral(status: &ScopeDeferralStatus) -> OwnerQuestionScopeDeferral {
    OwnerQuestionScopeDeferral {
        claimed_tracking: status.claimed_tracking,
        required_by_original_brief: status.required_by_original_brief,
        gives_up: status.gives_up.clone(),
        confirm_effect: status.confirm_effect.clone(),
        reject_effect: status.reject_effect.clone(),
        archived_task_ids: status.archived_task_ids.clone(),
        records: status.records.iter().map(map_scope_deferral_record).collect(),
        choice_effects: status.choice_effects.clone(),
    }
}

fn map_choice_item(item: &OperatorChoiceItem) -> OwnerQuestionChoiceItem {
    OwnerQuestionChoiceItem {
        id: item.id.clone(),
        label: item.label.clone(),
        severity: item.severity.clone(),
        summary: item.summary.clone(),
        file: item.file.clone(),
        detail: item.detail.clone(),
        evidence: item.evidence.clone(),
        recommendation: item.recommendation.clone(),
        recommended_choice: item.recommended_choice.clone(),
        source_url: item.source_url.clone(),
        source_label: item.source_label.clone(),
        scope_deferral: item.scope_deferral.as_deref().map(map_scope_deferral),
    }
}

fn map_provenance_origin(origin: OperatorQuestionProvenanceOrigin) -> OwnerQuestionProvenanceOrigin {
    match origin {
        OperatorQuestionProvenanceOrigin::Rewritten => OwnerQuestionProvenanceOrigin::Rewritten,
        OperatorQuestionProvenanceOrigin::RaisedByCoordinator => OwnerQuestionProvenanceOrigin::RaisedByCoordinator,
        OperatorQuestionProvenanceOrigin::SupersededByNewerEvent => {
            OwnerQuestionProvenanceOrigin::SupersededByNewerEvent
        }
        OperatorQuestionProvenanceOrigin::PassthroughUnavailable => {
            OwnerQuestionProvenanceOrigin::PassthroughUnavailable
        }
        OperatorQuestionProvenanceOrigin::PassthroughTimeout => OwnerQuestionProvenanceOrigin::PassthroughTimeout,
        OperatorQuestionProvenanceOrigin::PassthroughLoopCap => OwnerQuestionProvenanceOrigin::PassthroughLoopCap,
        OperatorQuestionProvenanceOrigin::PassthroughRateLimit => OwnerQuestionProvenanceOrigin::PassthroughRateLimit,
    }
}

fn map_original_snapshot(snapshot: &OperatorQuestionOriginalSnapshot) -> OwnerQuestionOriginalSnapshot {
    OwnerQuestionOriginalSnapshot {
        text: snapshot.text.clone(),
        explanation: snapshot.explanation.clone(),
        run_summary: snapshot.run_summary.clone(),
    }
}

fn map_provenance(provenance: &OperatorQuestionProvenance) -> OwnerQuestionProvenance {
    OwnerQuestionProvenance {
        forwarded_rewrite: provenance.forwarded_rewrite,
        gatekeeper_event_id: provenance.gatekeeper_event_id.clone(),
        origin: map_provenance_origin(provenance.origin) as i32,
        decision_summary: provenance.decision_summary.clone(),
        original_question: provenance.original_question.as_ref().map(map_original_snapshot),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        MergeIntent, NavigatorProjection, NavigatorReason, NavigatorRevisionSummary, NavigatorRoot, TaskKind,
    };
    use boss_protocol_client::v1::{Cursor, NavigatorCard, NavigatorDelta, NavigatorSnapshot};

    fn task_with_question(
        id: &str,
        status: TaskStatus,
        kind: TaskKind,
        question: Option<OperatorQuestionView>,
    ) -> Task {
        let mut task = Task::builder()
            .id(id)
            .product_id("prod-1")
            .name(format!("Task {id}"))
            .description("brief")
            .created_at("1")
            .updated_at("1")
            .kind(kind)
            .status(status)
            .build();
        task.operator_question = question;
        task
    }

    fn question(id: &str, text: &str, asked_at: &str) -> OperatorQuestionView {
        OperatorQuestionView::builder()
            .id(id)
            .text(text)
            .answer_type(OperatorAnswerType::YesNo)
            .explanation(
                "Context:\nDetails about the decision.\nYes:\nProceed.\nNo:\nStop.\nRecommendation:\nYes, proceed.",
            )
            .asked_at(asked_at)
            .execution_id("exec-1")
            .build()
    }

    #[test]
    fn collects_revision_questions_dedups_and_orders_oldest_first_then_id() {
        let root = task_with_question("root", TaskStatus::InReview, TaskKind::Task, None);
        let rev_new = task_with_question(
            "rev-new",
            TaskStatus::Blocked,
            TaskKind::Revision,
            Some(question("q-2", "Newer?", "200")),
        );
        let rev_old_b = task_with_question(
            "rev-b",
            TaskStatus::Blocked,
            TaskKind::Revision,
            Some(question("q-b", "Tie B?", "100")),
        );
        let rev_old_a = task_with_question(
            "rev-a",
            TaskStatus::Blocked,
            TaskKind::Revision,
            Some(question("q-a", "Tie A?", "100")),
        );
        let rev_dup = task_with_question(
            "rev-dup",
            TaskStatus::Blocked,
            TaskKind::Revision,
            Some(question("q-a", "Duplicate route", "100")),
        );
        let rev_bad_ts = task_with_question(
            "rev-bad",
            TaskStatus::Blocked,
            TaskKind::Revision,
            Some(question("q-z", "Unparseable time?", "not-a-timestamp")),
        );
        let rev_archived = task_with_question(
            "rev-arch",
            TaskStatus::Archived,
            TaskKind::Revision,
            Some(question("q-arch", "Archived should not appear", "50")),
        );

        let result = for_family([
            &root,
            &rev_new,
            &rev_old_b,
            &rev_old_a,
            &rev_dup,
            &rev_bad_ts,
            &rev_archived,
        ]);
        let ids: Vec<&str> = result.summaries.iter().map(|q| q.question_id.as_str()).collect();
        assert_eq!(ids, vec!["q-a", "q-b", "q-2", "q-z"]);
        assert_eq!(result.full.len(), 4);
        assert_eq!(result.summaries[0].work_item_id, "rev-a");
        assert!(result.full[0].explanation.contains("Details about the decision"));
    }

    #[test]
    fn projected_scope_question_has_one_owner_across_separate_families() {
        let shared = question("q-scope", "Keep the finding in scope?", "100");
        let mut held = task_with_question("held-pr", TaskStatus::InReview, TaskKind::Task, Some(shared.clone()));
        held.pr_url = Some("https://github.com/spinyfin/mono/pull/5790".into());
        let mut decision = task_with_question("decision", TaskStatus::Blocked, TaskKind::Chore, Some(shared));
        decision.created_via = "pr_review:scope:held-pr:proposal".into();
        for task in [&mut held, &mut decision] {
            task.navigator = Some(Box::new(NavigatorProjection {
                version: boss_protocol::NAVIGATOR_PROJECTION_VERSION,
                root_task_id: task.id.clone(),
                root: Some(
                    NavigatorRoot::builder()
                        .default_detail(boss_protocol::NavigatorDetail::Attention)
                        .reason(NavigatorReason::Human {
                            action: boss_protocol::NavigatorHumanAction::Intervention,
                        })
                        .reason_label("Question")
                        .revisions(NavigatorRevisionSummary::default())
                        .section(boss_protocol::NavigatorSection::NeedsAttention)
                        .sort_key("0")
                        .build(),
                ),
            }));
        }
        for tasks in [[&decision, &held], [&held, &decision]] {
            let grouped = group_by_root(tasks);
            assert_eq!(grouped.keys().copied().collect::<Vec<_>>(), vec!["held-pr"]);
            assert_eq!(grouped["held-pr"].summaries[0].question_id, "q-scope");
            assert_eq!(grouped["held-pr"].full[0].work_item_id, "held-pr");
            let rows: Vec<_> = tasks
                .into_iter()
                .filter_map(|task| {
                    let summaries = grouped
                        .get(task.id.as_str())
                        .map(|q| q.summaries.as_slice())
                        .unwrap_or(&[]);
                    crate::board_service::navigator_card_from_task_with_facts(task, true, None, summaries)
                })
                .collect();
            assert_eq!(
                rows.iter().map(|row| row.root_id.as_str()).collect::<Vec<_>>(),
                vec!["held-pr"]
            );
            assert_eq!(rows[0].section, NavigatorSection::NeedsAttention as i32);
        }
        // Without a projected PR card, the decision chore still owns its question.
        assert!(group_by_root([&decision]).contains_key("decision"));
    }

    #[test]
    fn group_by_root_places_revision_question_on_root_and_skips_archived() {
        let root = task_with_question("root-1", TaskStatus::InReview, TaskKind::Task, None);
        let mut revision = task_with_question(
            "rev-1",
            TaskStatus::Blocked,
            TaskKind::Revision,
            Some(question("q-rev", "Keep change?", "100")),
        );
        revision.navigator = Some(Box::new(NavigatorProjection {
            version: boss_protocol::NAVIGATOR_PROJECTION_VERSION,
            root_task_id: "root-1".into(),
            root: None,
        }));
        let mut archived_revision = task_with_question(
            "rev-arch",
            TaskStatus::Archived,
            TaskKind::Revision,
            Some(question("q-arch", "Archived?", "50")),
        );
        archived_revision.navigator = Some(Box::new(NavigatorProjection {
            version: boss_protocol::NAVIGATOR_PROJECTION_VERSION,
            root_task_id: "root-1".into(),
            root: None,
        }));
        let standalone = task_with_question(
            "task-solo",
            TaskStatus::Blocked,
            TaskKind::Task,
            Some(question("q-solo", "Solo?", "200")),
        );

        let grouped = group_by_root([&root, &revision, &archived_revision, &standalone]);
        assert_eq!(grouped.len(), 2);

        let root_questions = grouped.get("root-1").expect("revision question grouped on root");
        assert_eq!(
            root_questions
                .summaries
                .iter()
                .map(|q| q.question_id.as_str())
                .collect::<Vec<_>>(),
            vec!["q-rev"]
        );
        assert_eq!(root_questions.full[0].work_item_id, "rev-1");

        let solo_questions = grouped.get("task-solo").expect("standalone task grouped on itself");
        assert_eq!(
            solo_questions
                .summaries
                .iter()
                .map(|q| q.question_id.as_str())
                .collect::<Vec<_>>(),
            vec!["q-solo"]
        );
        assert!(!grouped.contains_key("rev-1"));
        assert!(!grouped.contains_key("rev-arch"));
    }

    #[test]
    fn sort_key_orders_oldest_first_missing_last_and_breaks_ties_by_root_id() {
        let older = summary_from_full(&owner_question_from_view("r1", &question("q1", "Old?", "1700000000")));
        let newer = summary_from_full(&owner_question_from_view(
            "r2",
            &question("q2", "New?", "2024-01-01T00:00:00Z"),
        ));
        let missing = summary_from_full(&owner_question_from_view("r3", &question("q3", "No date?", "")));

        let k_old_a = sort_key(std::slice::from_ref(&older), "a");
        let k_old_b = sort_key(&[older], "b");
        let k_new = sort_key(&[newer], "0");
        let k_missing = sort_key(&[missing], "0");

        assert!(k_old_a < k_old_b);
        assert!(k_old_b < k_new);
        assert!(k_new < k_missing);
    }

    #[test]
    fn content_version_changes_when_wording_or_preparing_updates_in_place() {
        let base = question("q1", "Ship it?", "100");
        let mut reworded = base.clone();
        reworded.text = "Ship it now?".into();
        let mut explained = base.clone();
        explained.explanation = "Context:\nUpdated explanation.".into();
        let mut preparing = base.clone();
        preparing.preparing = true;

        let v_base = owner_question_from_view("t1", &base).content_version;
        assert_ne!(v_base, owner_question_from_view("t1", &reworded).content_version);
        assert_ne!(v_base, owner_question_from_view("t1", &explained).content_version);
        assert_ne!(v_base, owner_question_from_view("t1", &preparing).content_version);
    }

    #[test]
    fn open_question_wins_over_active_merge_and_non_question_needs_attention_stays_excluded() {
        let mut task = task_with_question("task-1", TaskStatus::InReview, TaskKind::Task, None);
        task.pr_url = Some("https://github.com/spinyfin/mono/pull/1".into());
        task.merge_queue_state = Some("queued".into());
        task.merge_intent = Some(
            MergeIntent::builder()
                .id("mi-1")
                .work_item_id("task-1")
                .pr_url("https://github.com/spinyfin/mono/pull/1")
                .status("active")
                .requested_at("100")
                .build(),
        );
        task.navigator = Some(Box::new(NavigatorProjection {
            version: boss_protocol::NAVIGATOR_PROJECTION_VERSION,
            root_task_id: "task-1".into(),
            root: Some(
                NavigatorRoot::builder()
                    .default_detail(boss_protocol::NavigatorDetail::Attention)
                    .reason(NavigatorReason::Human {
                        action: boss_protocol::NavigatorHumanAction::Intervention,
                    })
                    .reason_label("Intervention")
                    .revisions(NavigatorRevisionSummary::default())
                    .section(boss_protocol::NavigatorSection::NeedsAttention)
                    .sort_key("2|001|000")
                    .build(),
            ),
        }));

        // Without an open owner question, NeedsAttention is excluded.
        assert!(crate::board_service::navigator_card_from_task(&task, true).is_none());

        // With an open owner question, the card moves to NeedsAttention even with an active merge.
        let summary = summary_from_full(&owner_question_from_view(
            "rev-1",
            &question("q-1", "Merge despite warning?", "100"),
        ));
        let facts = boss_work_db::BoardMergeFacts::default();
        let card = crate::board_service::navigator_card_from_task_with_facts(
            &task,
            true,
            Some(&facts),
            std::slice::from_ref(&summary),
        )
        .expect("question card");
        assert_eq!(card.section, NavigatorSection::NeedsAttention as i32);
        assert_eq!(card.owner_questions, vec![summary.clone()]);
        assert_eq!(card.sort_key, sort_key(&[summary], "task-1"));
        assert!(card.merge.is_some());
    }

    #[test]
    fn strip_removes_needs_attention_cards_and_clears_summaries() {
        let summary = summary_from_full(&owner_question_from_view("t1", &question("q1", "Help?", "100")));
        let q_card = NavigatorCard {
            root_id: "q".into(),
            product_id: "p".into(),
            title: "Q".into(),
            section: NavigatorSection::NeedsAttention as i32,
            sort_key: "0".into(),
            reason_label: "Question".into(),
            activities: vec![],
            pr_url: None,
            ci_status: String::new(),
            merge_readiness: String::new(),
            merge_readiness_tone: String::new(),
            short_id: None,
            merge: None,
            owner_questions: vec![summary.clone()],
            human_driven: false,
            human_task_sort_key: None,
        };
        let mut r_card = q_card.clone();
        r_card.root_id = "r".into();
        r_card.section = NavigatorSection::Ready as i32;

        let mut snap = NavigatorFrame {
            cursor: Some(Cursor {
                epoch_id: "e".into(),
                seq: 1,
            }),
            body: Some(navigator_frame::Body::Snapshot(NavigatorSnapshot {
                cards: vec![q_card.clone(), r_card.clone()],
                reset_reason: 0,
            })),
        };
        strip_owner_questions_from_frame(&mut snap, false, true);
        let Some(navigator_frame::Body::Snapshot(body)) = snap.body else {
            panic!("snapshot");
        };
        assert_eq!(body.cards.len(), 1);
        assert_eq!(body.cards[0].root_id, "r");
        assert!(body.cards[0].owner_questions.is_empty());

        let mut delta = NavigatorFrame {
            cursor: Some(Cursor {
                epoch_id: "e".into(),
                seq: 2,
            }),
            body: Some(navigator_frame::Body::Delta(NavigatorDelta {
                base_seq: 1,
                upserted_cards: vec![q_card, r_card],
                removed_root_ids: vec!["old".into()],
            })),
        };
        strip_owner_questions_from_frame(&mut delta, false, true);
        let Some(navigator_frame::Body::Delta(body)) = delta.body else {
            panic!("delta");
        };
        assert_eq!(body.upserted_cards.len(), 1);
        assert_eq!(body.upserted_cards[0].root_id, "r");
        assert!(body.upserted_cards[0].owner_questions.is_empty());
        assert_eq!(body.removed_root_ids, vec!["old", "q"]);
    }

    #[test]
    fn answer_choices_mark_confirmation_from_type_not_wording() {
        let yes_no = owner_question_from_view("t", &question("q1", "Ship?", "100"));
        assert_eq!(
            yes_no
                .answer_choices
                .iter()
                .map(|c| (c.label.as_str(), c.needs_confirmation, c.confirmation_effect.as_str()))
                .collect::<Vec<_>>(),
            vec![("Yes", false, ""), ("No", false, "")]
        );

        let mut wait = question("q2", "Wait?", "100");
        wait.answer_type = OperatorAnswerType::YesNoWait {
            name: "Enable push".into(),
            brief: "Turn on the capability.".into(),
        };
        let wait = owner_question_from_view("t", &wait);
        assert!(!wait.answer_choices[0].needs_confirmation);
        assert!(wait.answer_choices[1].needs_confirmation);
        assert_eq!(wait.answer_choices[1].confirmation_effect, EFFECT_PREREQUISITE);
        assert_eq!(wait.answer_choices[1].label, "No, wait");

        let mut archive = question("q3", "What next?", "100");
        archive.answer_type = OperatorAnswerType::MultipleChoice {
            choices: vec!["Keep going".into(), "Archive it".into()],
            options: vec![
                boss_protocol::OperatorChoiceOption::resume("Keep going"),
                boss_protocol::OperatorChoiceOption::archive("Archive it"),
            ],
            scope_deferral: None,
        };
        let archive = owner_question_from_view("t", &archive);
        assert!(!archive.answer_choices[0].needs_confirmation);
        assert!(archive.answer_choices[1].needs_confirmation);
        assert_eq!(archive.answer_choices[1].confirmation_effect, EFFECT_ARCHIVE);

        let mut bypass = question("q4", "Split?", "100");
        bypass.answer_type = OperatorAnswerType::CreatePrerequisiteTask {
            name: String::new(),
            brief: String::new(),
            file_count_bypass: Some(boss_protocol::FileCountBypassSpec::new(48, 45)),
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        };
        let bypass = owner_question_from_view("t", &bypass);
        assert!(bypass.answer_choices[0].needs_confirmation);
        assert_eq!(bypass.answer_choices[0].confirmation_effect, EFFECT_FILE_COUNT);
        assert!(!bypass.answer_choices[1].needs_confirmation);
    }

    #[test]
    fn bound_actions_overlay_stop_worker_and_merge_confirmation() {
        let mut mapped = owner_question_from_view("t", &question("q1", "Stop the worker?", "100"));
        apply_bound_action_confirmations(
            &mut mapped,
            &[
                AnswerAction {
                    answer: "yes".into(),
                    action: OwnerAction::StopWorker { item: "task_1".into() },
                },
                AnswerAction {
                    answer: "no".into(),
                    action: OwnerAction::Merge { item: "task_1".into() },
                },
            ],
        );
        assert_eq!(mapped.answer_choices[0].confirmation_effect, EFFECT_STOP_WORKER);
        assert_eq!(mapped.answer_choices[1].confirmation_effect, EFFECT_MERGE);
        assert!(mapped.answer_choices.iter().all(|c| c.needs_confirmation));
    }

    fn marks(question: &OwnerQuestion) -> Vec<(&str, &str)> {
        assert!(
            question
                .answer_choices
                .iter()
                .all(|c| c.needs_confirmation == !c.confirmation_effect.is_empty())
        );
        question
            .answer_choices
            .iter()
            .map(|c| (c.label.as_str(), c.confirmation_effect.as_str()))
            .collect()
    }

    fn card_with_options(options: Vec<boss_protocol::OperatorChoiceOption>) -> OwnerQuestion {
        let mut view = question("q1", "What next?", "100");
        view.answer_type = OperatorAnswerType::MultipleChoice {
            choices: options.iter().map(|option| option.label.clone()).collect(),
            options,
            scope_deferral: None,
        };
        owner_question_from_view("t", &view)
    }

    #[test]
    fn merge_decision_card_confirms_the_merge_and_says_leaving_keeps_the_pr_in_review() {
        let mut card = card_with_options(vec![
            boss_protocol::OperatorChoiceOption::resume("Merge"),
            boss_protocol::OperatorChoiceOption::archive("Leave"),
        ]);
        apply_card_confirmations(
            &mut card,
            &AnswerCardKind::MergeDecision {
                merge_label: "Merge",
                leave_label: "Leave",
            },
        );
        assert_eq!(
            marks(&card),
            [("Merge", EFFECT_MERGE_PR), ("Leave", EFFECT_LEAVE_IN_REVIEW)]
        );
    }

    #[test]
    fn declining_a_forwarded_follow_up_needs_confirmation() {
        for (design_project, effect) in [(false, EFFECT_DECLINE_FOLLOWUP), (true, EFFECT_DECLINE_DESIGN_FOLLOWUP)] {
            let mut card = owner_question_from_view("t", &question("q1", "Accept it?", "100"));
            apply_card_confirmations(&mut card, &AnswerCardKind::ForwardedFollowup { design_project });
            assert_eq!(marks(&card), [("Yes", ""), ("No", effect)]);
        }
    }

    #[test]
    fn conflict_mismatch_card_confirms_both_choices_with_their_own_effects() {
        let card = card_with_options(vec![
            boss_protocol::OperatorChoiceOption::new("Rewrite", ChoiceDisposition::RewriteOntoBase),
            boss_protocol::OperatorChoiceOption::new("Force", ChoiceDisposition::ForceMerge),
        ]);
        assert_eq!(
            marks(&card),
            [("Rewrite", EFFECT_REWRITE_ONTO_BASE), ("Force", EFFECT_FORCE_MERGE)]
        );
    }
}
