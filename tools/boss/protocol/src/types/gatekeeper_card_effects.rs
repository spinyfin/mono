//! Wired-effect validation for owner question cards raised or forwarded by
//! background-coordinator gatekeeper triage.
//!
//! Two invariants are enforced at triage time (`RaiseCard` and `Forward`):
//!
//! 1. **Splitting over-limit changes is the engine's job.** The background
//!    coordinator must never raise an owner card asking whether to build an
//!    over-limit change as one large pull request or split it into multiple PRs
//!    or a project. Only an engine-validated worker `CreatePrerequisiteTask`
//!    carrying `file_count_bypass` (`no_coherent_split` or near-limit clunky
//!    `Split` / `Bypass limit`) may put a file-count bypass decision to the
//!    owner.
//! 2. **Every offered answer's described effect must actually be wired.** When
//!    an answer button's explanation section describes an effect that has no
//!    engine implementation behind that button — restructuring or splitting work
//!    into multiple items or a project, creating a prerequisite or follow-up on
//!    a non-prerequisite button, granting a file-count or size exception without
//!    `file_count_bypass`, closing an item as done without
//!    `complete_item_on_yes`, archiving or parking an item without the matching
//!    `ChoiceDisposition`, leaving the item waiting on a plain yes/no button
//!    (both yes/no answers restart an ungated item), or dropping a dependency / merging
//!    a PR without a bound action or disposition — triage fails loudly instead
//!    of raising a misleading card.

use super::{
    answer_actions::{AnswerAction, OwnerAction},
    proposal::{ChoiceDisposition, OperatorAnswer, OperatorAnswerType, OperatorQuestion},
};

/// Engine-wired context for a card being raised or forwarded in gatekeeper triage.
#[derive(Clone, Copy, Debug, Default)]
pub struct GatekeeperCardWiring<'a> {
    pub bound_actions: &'a [AnswerAction],
    pub complete_item_on_yes: bool,
    pub is_raise_card: bool,
    /// The card asks about a revision, so its `archive` disposition archives a
    /// revision.
    pub target_is_revision: bool,
    /// An unresolved prerequisite currently gates the target item.
    pub has_gating_prerequisites: bool,
}

#[derive(Clone, Copy, Debug, Default, bon::Builder)]
#[builder(on(String, into))]
struct WiredButtonEffects {
    archives_item: bool,
    archives_revision: bool,
    authorizes_file_count_bypass: bool,
    completes_item: bool,
    creates_single_prerequisite: bool,
    merges_pr: bool,
    parks_item: bool,
    removes_dependency: bool,
    waits_on_dependency: bool,
}

const NEGATION_CUES: &[&str] = &[
    "not", "no", "never", "without", "neither", "nor", "won't", "wont", "cannot", "can't", "cant", "doesn't", "doesnt",
    "don't", "dont", "isn't", "isnt", "aren't", "arent", "instead", "rather",
];

const FILE_COUNT_BYPASS_PHRASES: &[&str] = &[
    "size exception",
    "size bypass",
    "large-pr exception",
    "large pr exception",
    "file-count exception",
    "file count exception",
    "file-count bypass",
    "file count bypass",
    "change/file-count exception",
    "change/file-count bypass",
    "bypass_change_file_count",
    "file-count allowance",
    "file count allowance",
    "bypass the file-count",
    "bypass the file count",
    "waive the file-count",
    "waive the file count",
    "override the file-count",
    "override the file count",
];

const LARGE_SINGLE_PR_PHRASES: &[&str] = &[
    "one large pull request",
    "one large pr",
    "single large pull request",
    "single large pr",
    "one big pull request",
    "one big pr",
    "one oversized pull request",
    "one oversized pr",
];

const MULTI_ITEM_SPLIT_PREFIXES: &[&str] = &[
    "restructure into",
    "restructured into",
    "restructure this into",
    "restructure the chore into",
    "restructure the task into",
    "restructure the work into",
    "split into",
    "splits into",
    "splitting into",
    "split this into",
    "split the chore into",
    "split the task into",
    "split the change into",
    "split the work into",
    "split the pr into",
    "split the pull request into",
    "break into",
    "broken into",
    "break this into",
    "break the chore into",
    "break the task into",
    "break the change into",
    "divide into",
    "divided into",
    "decompose into",
    "decomposed into",
];

const THREE_OR_MORE_OR_PROJECT_TARGETS: &[&str] = &[
    "project", "three", "four", "five", "six", "3", "4", "5", "6", "multiple", "several", "many",
];

const TWO_WAY_TARGETS: &[&str] = &["two", "2", "a pair"];

const MULTI_ITEM_TARGETS: &[&str] = &[
    "project",
    "pieces",
    "prs",
    "pull requests",
    "tasks",
    "chores",
    "items",
    "slices",
    "phases",
    "parts",
    "two",
    "2",
    "three",
    "four",
    "multiple",
    "several",
    "separate",
];

const PROJECT_CREATION_PHRASES: &[&str] = &[
    "create a project",
    "creates a project",
    "create a small project",
    "creates a small project",
    "convert to a project",
    "converted to a project",
    "convert this into a project",
    "turn into a project",
    "turned into a project",
    "turn this into a project",
];

const SINGLE_ITEM_CREATION_PHRASES: &[&str] = &[
    "create a prerequisite",
    "creates a prerequisite",
    "create prerequisite",
    "creates prerequisite",
    "file a prerequisite",
    "files a prerequisite",
    "spawn a prerequisite",
    "spawns a prerequisite",
    "create a follow-up",
    "creates a follow-up",
    "create follow-up",
    "creates follow-up",
    "create a followup",
    "creates a followup",
    "file a follow-up",
    "files a follow-up",
    "file a followup",
    "files a followup",
];

const COMPLETE_ITEM_PHRASES: &[&str] = &[
    "close this item",
    "closes this item",
    "close the item",
    "closes the item",
    "close this chore",
    "closes this chore",
    "close the chore",
    "closes the chore",
    "close this task",
    "closes this task",
    "close the task",
    "closes the task",
    "item closes without",
    "chore closes without",
    "task closes without",
    "mark this item done",
    "marks this item done",
    "mark the item done",
    "marks the item done",
    "mark this chore done",
    "marks this chore done",
    "mark the chore done",
    "marks the chore done",
    "mark this task done",
    "marks this task done",
    "mark the task done",
    "marks the task done",
    "item is marked done",
    "chore is marked done",
    "task is marked done",
    "complete this item without",
    "completes this item without",
    "complete this chore without",
    "completes this chore without",
];

const ARCHIVE_ITEM_PHRASES: &[&str] = &[
    "archive this item",
    "archives this item",
    "archive the item",
    "archives the item",
    "archive this chore",
    "archives this chore",
    "archive the chore",
    "archives the chore",
    "archive this task",
    "archives this task",
    "archive the task",
    "archives the task",
    "item is archived",
    "chore is archived",
    "task is archived",
    "drop this item",
    "drops this item",
    "drop this chore",
    "drops this chore",
    "drop this task",
    "drops this task",
    "cancel this item",
    "cancels this item",
    "cancel this chore",
    "cancels this chore",
    "cancel this task",
    "cancels this task",
    "abandon this item",
    "abandons this item",
    "abandon this chore",
    "abandons this chore",
    "abandon this task",
    "abandons this task",
];

const ARCHIVE_REVISION_PHRASES: &[&str] = &[
    "archive this revision",
    "archives this revision",
    "archive the revision",
    "archives the revision",
    "drop this revision",
    "drops this revision",
    "close this revision",
    "closes this revision",
];

const PARK_ITEM_PHRASES: &[&str] = &[
    "park this item",
    "parks this item",
    "park the item",
    "parks the item",
    "park this chore",
    "parks this chore",
    "park the chore",
    "parks the chore",
    "park this task",
    "parks this task",
    "park the task",
    "parks the task",
    "item is parked",
    "chore is parked",
    "task is parked",
    "item stays parked",
    "chore stays parked",
    "task stays parked",
    "hold this item",
    "holds this item",
    "hold this chore",
    "holds this chore",
    "hold this task",
    "holds this task",
    "hold this work",
    "holds this work",
    "keep blocked",
    "keeps it blocked",
    "stays blocked",
    "stay blocked",
    "remain blocked",
    "remains blocked",
    "leave it parked",
    "leaves it parked",
    "leave this parked",
    "leaves this parked",
];

/// Wording for "the item stays blocked and no worker runs". On a plain yes/no
/// card both answers restart it (`restart_after_answer`), but an existing
/// prerequisite can keep that restart gated. Such promises are rejected unless
/// the button parks the item or leaves its prerequisite gate intact.
const STAY_WAITING_PHRASES: &[&str] = &[
    "leaves this work waiting",
    "leave this work waiting",
    "leaves the work waiting",
    "leave the work waiting",
    "leaves this item waiting",
    "leave this item waiting",
    "leaves this chore waiting",
    "leave this chore waiting",
    "leaves this task waiting",
    "leave this task waiting",
    "leaves it waiting",
    "leave it waiting",
    "stays waiting",
    "stay waiting",
    "remains waiting",
    "remain waiting",
    "keeps waiting",
    "keep waiting",
];

const REMOVE_DEPENDENCY_PHRASES: &[&str] = &[
    "remove the dependency",
    "removes the dependency",
    "drop the dependency",
    "drops the dependency",
    "clear the dependency",
    "clears the dependency",
    "unlink the prerequisite",
    "unlinks the prerequisite",
];

const MERGE_PR_PHRASES: &[&str] = &[
    "merge the pull request",
    "merges the pull request",
    "merge this pull request",
    "merges this pull request",
    "merge the pr",
    "merges the pr",
    "merge this pr",
    "merges this pr",
];

fn normalize_text(raw: &str) -> String {
    raw.to_lowercase().replace(['’', '‘'], "'")
}

/// Recognize numeric file limits from any repository or older question.
fn numeric_file_phrases(text: &str) -> Vec<&str> {
    let mut phrases = Vec::new();
    for suffix in ["-file", " file"] {
        for (end, _) in text.match_indices(suffix) {
            let start = text[..end].trim_end_matches(|c: char| c.is_ascii_digit()).len();
            if start < end
                && (start == 0 || !text.as_bytes()[start - 1].is_ascii_alphanumeric())
                && (end + suffix.len() == text.len() || !text.as_bytes()[end + suffix.len()].is_ascii_alphanumeric())
            {
                phrases.push(&text[start..end + suffix.len()]);
            }
        }
    }
    phrases
}

fn file_count_bypass_phrases(text: &str) -> Vec<String> {
    let mut phrases: Vec<String> = FILE_COUNT_BYPASS_PHRASES.iter().map(|s| (*s).into()).collect();
    for limit in numeric_file_phrases(&normalize_text(text)) {
        for verb in ["bypass", "waive", "override"] {
            phrases.push(format!("{verb} the {limit}"));
        }
    }
    phrases
}

/// True when `phrase` occurs in a clause of `text` without an immediately
/// preceding negation word in that same clause.
fn has_unnegated_phrase(text: &str, phrase: &str) -> bool {
    let normalized = normalize_text(text);
    for clause in normalized.split(['.', '?', '!', ';', '\n']) {
        let mut search_from = 0;
        while let Some(rel) = clause[search_from..].find(phrase) {
            let idx = search_from + rel;
            let at_start = idx == 0 || !clause.as_bytes()[idx - 1].is_ascii_alphanumeric();
            let end = idx + phrase.len();
            let at_end = end == clause.len() || !clause.as_bytes()[end].is_ascii_alphanumeric();
            if at_start && at_end && !preceded_by_negation(&clause[..idx]) {
                return true;
            }
            search_from = idx + phrase.len();
        }
    }
    false
}

fn preceded_by_negation(prefix: &str) -> bool {
    let words: Vec<&str> = prefix
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .collect();
    let window_start = words.len().saturating_sub(6);
    words[window_start..]
        .iter()
        .any(|word| NEGATION_CUES.contains(word) || word.ends_with("n't"))
}

fn clause_promises_unwired_multi_item_split(text: &str, creates_single_prerequisite: bool) -> bool {
    if PROJECT_CREATION_PHRASES
        .iter()
        .any(|phrase| has_unnegated_phrase(text, phrase))
    {
        return true;
    }
    let normalized = normalize_text(text);
    for clause in normalized.split(['.', '?', '!', ';', '\n']) {
        for prefix in MULTI_ITEM_SPLIT_PREFIXES {
            if let Some(idx) = clause.find(prefix) {
                let at_start = idx == 0 || !clause.as_bytes()[idx - 1].is_ascii_alphanumeric();
                if at_start && !preceded_by_negation(&clause[..idx]) {
                    let tail = &clause[idx + prefix.len()..];
                    if THREE_OR_MORE_OR_PROJECT_TARGETS
                        .iter()
                        .any(|target| contains_whole_phrase(tail, target))
                    {
                        return true;
                    }
                    if creates_single_prerequisite
                        && TWO_WAY_TARGETS.iter().any(|target| contains_whole_phrase(tail, target))
                    {
                        continue;
                    }
                    if MULTI_ITEM_TARGETS
                        .iter()
                        .any(|target| contains_whole_phrase(tail, target))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn contains_whole_phrase(haystack: &str, phrase: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = haystack[from..].find(phrase) {
        let idx = from + rel;
        let at_start = idx == 0 || !haystack.as_bytes()[idx - 1].is_ascii_alphanumeric();
        let end = idx + phrase.len();
        let at_end = end == haystack.len() || !haystack.as_bytes()[end].is_ascii_alphanumeric();
        if at_start && at_end {
            return true;
        }
        from = end;
    }
    false
}

/// True when a question title asks whether to split an over-limit change or
/// build it as one large pull request / grant a file-count bypass.
pub fn question_asks_over_limit_split(text: &str) -> bool {
    let lower = normalize_text(text);
    if LARGE_SINGLE_PR_PHRASES
        .iter()
        .any(|phrase| contains_whole_phrase(&lower, phrase))
    {
        return true;
    }
    if file_count_bypass_phrases(&lower)
        .iter()
        .any(|phrase| contains_whole_phrase(&lower, phrase))
    {
        return true;
    }
    let mentions_file_limit = [
        "file-count",
        "file count",
        "over-limit",
        "over limit",
        "change/file-count",
    ]
    .iter()
    .any(|kw| contains_whole_phrase(&lower, kw))
        || !numeric_file_phrases(&lower).is_empty();
    let mentions_split = [
        "split",
        "splitting",
        "one pull request",
        "one pr",
        "single pull request",
        "single pr",
    ]
    .iter()
    .any(|kw| contains_whole_phrase(&lower, kw));
    mentions_file_limit && mentions_split
}

fn button_specs(question: &OperatorQuestion) -> Result<Vec<(String, OperatorAnswer)>, String> {
    match &question.answer_type {
        OperatorAnswerType::MultipleChoice { choices, .. } => Ok(choices
            .iter()
            .map(|choice| (choice.clone(), OperatorAnswer::MultipleChoice { value: choice.clone() }))
            .collect()),
        OperatorAnswerType::CreatePrerequisiteTask {
            option_labels: Some(labels),
            ..
        } => {
            let (yes, no) = labels.headings();
            Ok(vec![
                (
                    yes.trim_end_matches(':').to_owned(),
                    OperatorAnswer::YesNo { value: true },
                ),
                (
                    no.trim_end_matches(':').to_owned(),
                    OperatorAnswer::YesNo { value: false },
                ),
            ])
        }
        OperatorAnswerType::PerItemChoice { .. } => {
            Err("Per-item owner cards cannot be rewritten by the gatekeeper.".into())
        }
        OperatorAnswerType::Prompt => Err("Free-text owner cards cannot be rewritten by the gatekeeper.".into()),
        _ => Ok(vec![
            ("Yes".into(), OperatorAnswer::YesNo { value: true }),
            ("No".into(), OperatorAnswer::YesNo { value: false }),
        ]),
    }
}

fn extract_button_sections(
    explanation: &str,
    buttons: &[(String, OperatorAnswer)],
) -> Vec<(String, OperatorAnswer, String)> {
    let mut headings = vec!["Context:".to_owned()];
    headings.extend(buttons.iter().map(|(label, _)| format!("{label}:")));
    headings.push("Recommendation:".to_owned());

    let lines: Vec<&str> = explanation.lines().map(str::trim).collect();
    let mut cursor = 0;
    let mut sections = Vec::with_capacity(buttons.len());

    for heading in &headings {
        while lines.get(cursor) == Some(&"") {
            cursor += 1;
        }
        if lines.get(cursor) != Some(&heading.as_str()) {
            return sections;
        }
        cursor += 1;
        let start = cursor;
        while cursor < lines.len() && !headings.iter().any(|h| h == lines[cursor]) && lines[cursor] != "Details:" {
            cursor += 1;
        }
        if let Some((label, answer)) = buttons.iter().find(|(label, _)| format!("{label}:") == *heading) {
            sections.push((label.clone(), answer.clone(), lines[start..cursor].join("\n")));
        }
    }
    sections
}

fn wired_effects_for_button(
    question: &OperatorQuestion,
    answer: &OperatorAnswer,
    wiring: &GatekeeperCardWiring<'_>,
) -> WiredButtonEffects {
    let disposition = match answer {
        OperatorAnswer::MultipleChoice { value } => question.answer_type.choice_disposition(value),
        _ => None,
    };
    let bound_action = wiring
        .bound_actions
        .iter()
        .find(|bound| bound.applies_to(answer))
        .map(|bound| &bound.action);

    let human_wait = matches!(
        (&question.answer_type, answer),
        (
            OperatorAnswerType::YesNoWait { .. },
            OperatorAnswer::YesNo { value: false }
        )
    );
    let creates_single_prerequisite = human_wait
        || matches!(
            (&question.answer_type, answer),
            (OperatorAnswerType::CreatePrerequisiteTask { name, .. }, OperatorAnswer::YesNo { value: true })
                if !name.trim().is_empty()
        );
    let parks_behind_prerequisite = creates_single_prerequisite
        || matches!(
            (&question.answer_type, answer),
            (
                OperatorAnswerType::LinkPrerequisiteTask { .. },
                OperatorAnswer::YesNo { value: true }
            )
        );
    let authorizes_file_count_bypass = match answer {
        OperatorAnswer::YesNo { value: true } => question.answer_type.no_coherent_split().is_some(),
        OperatorAnswer::YesNo { value: false } => question.answer_type.no_authorizes_file_count_bypass(),
        _ => false,
    };
    let completes_item = wiring.complete_item_on_yes
        && question.answer_type == OperatorAnswerType::YesNo
        && *answer == OperatorAnswer::YesNo { value: true };

    WiredButtonEffects {
        archives_item: disposition == Some(ChoiceDisposition::Archive),
        archives_revision: disposition == Some(ChoiceDisposition::ArchiveRevision)
            || (wiring.target_is_revision && disposition == Some(ChoiceDisposition::Archive))
            || matches!(bound_action, Some(OwnerAction::ArchiveRevision { .. })),
        authorizes_file_count_bypass,
        completes_item,
        creates_single_prerequisite,
        merges_pr: disposition == Some(ChoiceDisposition::ForceMerge)
            || matches!(bound_action, Some(OwnerAction::Merge { .. })),
        parks_item: disposition == Some(ChoiceDisposition::Park) || parks_behind_prerequisite,
        // With no action on this answer, restart preserves an unresolved gate.
        // Do not infer waiting for actions that could change the dependency.
        waits_on_dependency: wiring.has_gating_prerequisites && bound_action.is_none() && !completes_item,
        removes_dependency: disposition == Some(ChoiceDisposition::RemoveDependency)
            || matches!(bound_action, Some(OwnerAction::Undepend { .. })),
    }
}

/// Validate that a gatekeeper-raised or gatekeeper-forwarded worker card does
/// not ask the owner to decide an over-limit split (which belongs to the
/// engine's automatic over-limit split path) and does not describe answer
/// effects that have no implementation wired behind the corresponding button.
pub fn validate_gatekeeper_card_wired_effects(
    question: &OperatorQuestion,
    wiring: &GatekeeperCardWiring<'_>,
) -> Result<(), String> {
    if (wiring.is_raise_card || question.answer_type.file_count_bypass().is_none())
        && question_asks_over_limit_split(&question.text)
    {
        return Err(
            "The background coordinator must not ask the owner whether to split an over-limit change or build it as \
             one large pull request: enact the split directly with `boss gatekeeper resolve <event-id> --outcome \
             split --split-plan-file <path> --summary-file <path>` (or defer to the engine's automatic over-limit \
             split path) instead of raising a card."
                .into(),
        );
    }

    let buttons = button_specs(question)?;
    for (label, answer, body) in extract_button_sections(&question.explanation, &buttons) {
        let effects = wired_effects_for_button(question, &answer, wiring);

        if clause_promises_unwired_multi_item_split(&body, effects.creates_single_prerequisite) {
            return Err(format!(
                "`{label}:` describes splitting or restructuring work into multiple items or a project, which has no \
                 implementation behind `{label}` (answering `{label}` only records the decision on this item; \
                 splitting over-limit changes is the engine's automatic over-limit split path)."
            ));
        }
        if !effects.creates_single_prerequisite
            && SINGLE_ITEM_CREATION_PHRASES
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            return Err(format!(
                "`{label}:` promises creating a prerequisite or follow-up work item, which has no implementation \
                 behind `{label}`."
            ));
        }
        if !effects.authorizes_file_count_bypass
            && file_count_bypass_phrases(&body)
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            return Err(format!(
                "`{label}:` promises a file-count or size exception, which has no implementation behind `{label}`."
            ));
        }
        if !effects.completes_item
            && COMPLETE_ITEM_PHRASES
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            return Err(format!(
                "`{label}:` promises closing or completing the work item without a worker, which has no \
                 implementation behind `{label}` (pass `--complete-on-yes` only when `Yes` should close an eligible \
                 PR-less chore)."
            ));
        }
        if !effects.archives_item
            && ARCHIVE_ITEM_PHRASES
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            return Err(format!(
                "`{label}:` promises archiving or dropping the work item, which has no implementation behind \
                 `{label}` (use a multiple-choice option with `archive` disposition when choosing it should archive \
                 the item)."
            ));
        }
        if !effects.archives_revision
            && ARCHIVE_REVISION_PHRASES
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            let remedy = if wiring.target_is_revision {
                " To retire the revision this card asks about, use the `archive` disposition; `archive_revision` and \
                 `archive-revision` are for a different revision in its chain."
            } else {
                ""
            };
            return Err(format!(
                "`{label}:` promises archiving or closing a revision, which has no bound `archive-revision` action or \
                 `archive_revision` disposition behind `{label}`.{remedy}"
            ));
        }
        if !effects.parks_item
            && PARK_ITEM_PHRASES
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            return Err(format!(
                "`{label}:` promises parking or holding the work item, which has no implementation behind `{label}` \
                 (answering `{label}` resumes work; use a multiple-choice option with `park` disposition when choosing \
                 it should park the item)."
            ));
        }
        if question.answer_type == OperatorAnswerType::YesNo
            && !effects.parks_item
            && !effects.waits_on_dependency
            && STAY_WAITING_PHRASES
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            return Err(format!(
                "`{label}:` promises that the work stays waiting, but a plain yes/no answer restarts the item \
                 (and dispatches a worker when it is ungated), so a declined start would still dispatch. Use a \
                 multiple-choice option with `park` disposition for a stay-waiting choice, or describe the work \
                 this answer resumes."
            ));
        }
        if !effects.removes_dependency
            && REMOVE_DEPENDENCY_PHRASES
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            return Err(format!(
                "`{label}:` promises removing a dependency, which has no bound `undepend` action or \
                 `remove_dependency` disposition behind `{label}`."
            ));
        }
        if !effects.merges_pr
            && MERGE_PR_PHRASES
                .iter()
                .any(|phrase| has_unnegated_phrase(&body, phrase))
        {
            return Err(format!(
                "`{label}:` promises merging the pull request, which has no bound `merge` action behind `{label}`."
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnswerOptionLabels, FileCountBypassSpec, OperatorChoiceOption};

    fn plain_yes_no(text: &str, yes: &str, no: &str) -> OperatorQuestion {
        OperatorQuestion {
            text: text.into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: format!("Context:\nDecision needed.\nYes:\n{yes}\nNo:\n{no}\nRecommendation:\nChoose Yes."),
        }
    }

    #[test]
    fn recognizes_numeric_file_limits_independently_of_repository_limit() {
        for limit in [30, 45, 100] {
            for separator in ["-", " "] {
                let wording = format!("{limit}{separator}file limit");
                let question = format!("Exceeds the {wording}, split or keep one PR?");
                assert!(question_asks_over_limit_split(&question), "{question}");
                let card = plain_yes_no(&question, "Resume work.", "Resume work.");
                assert!(validate_gatekeeper_card_wired_effects(&card, &GatekeeperCardWiring::default()).is_err());
                for verb in ["bypass", "waive", "override"] {
                    let promise = format!("{verb} the {wording}.");
                    assert!(question_asks_over_limit_split(&promise), "{promise}");
                    let card = plain_yes_no("Continue?", &promise, "Resume work.");
                    let err =
                        validate_gatekeeper_card_wired_effects(&card, &GatekeeperCardWiring::default()).unwrap_err();
                    assert!(err.contains("size exception"), "{err}");
                    let negated = plain_yes_no("Continue?", &format!("Do not {promise}"), "Resume work.");
                    assert!(validate_gatekeeper_card_wired_effects(&negated, &GatekeeperCardWiring::default()).is_ok());
                }
            }
        }
        assert!(!question_asks_over_limit_split("Split a 45-filed report?"));
        assert!(!question_asks_over_limit_split("Split an abc45-file report?"));
    }

    #[test]
    fn rejects_incident_one_large_pr_vs_three_piece_project_card() {
        let card = plain_yes_no(
            "Build the 'act on non-blocking review findings' buttons as one large pull request?",
            "Build the change in one large pull request with a size exception.",
            "The chore is restructured into a small project of three pieces.",
        );
        let err = validate_gatekeeper_card_wired_effects(
            &card,
            &GatekeeperCardWiring {
                is_raise_card: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("over-limit") && err.contains("--outcome split"), "{err}");

        // Even with a neutral question title, both unwired button promises fail loudly.
        let unwired_yes = plain_yes_no(
            "Proceed with the current implementation approach?",
            "Continue in a single PR with a size exception.",
            "A worker resumes with the narrower approach.",
        );
        let err = validate_gatekeeper_card_wired_effects(&unwired_yes, &GatekeeperCardWiring::default()).unwrap_err();
        assert!(err.contains("`Yes:`") && err.contains("size exception"), "{err}");

        let unwired_no = plain_yes_no(
            "Proceed with the current implementation approach?",
            "A worker resumes with the current approach.",
            "The chore is restructured into a small project of three pieces.",
        );
        let err = validate_gatekeeper_card_wired_effects(&unwired_no, &GatekeeperCardWiring::default()).unwrap_err();
        assert!(
            err.contains("`No:`") && err.contains("multiple items or a project"),
            "{err}"
        );
    }

    #[test]
    fn rejects_unwired_close_archive_park_dependency_and_merge_promises() {
        for (yes, no, expected_fragment) in [
            (
                "Close this chore without running another worker.",
                "Resume work on the chore.",
                "--complete-on-yes",
            ),
            (
                "Resume work on the chore.",
                "Archive this chore so it never runs again.",
                "`archive` disposition",
            ),
            (
                "Resume work on the chore.",
                "Park this chore until next quarter.",
                "`park` disposition",
            ),
            (
                "Remove the dependency and start immediately.",
                "Keep the existing order and resume.",
                "`undepend`",
            ),
            (
                "Merge the pull request immediately.",
                "Resume work on the revision.",
                "`merge`",
            ),
            (
                "Create a prerequisite chore for the schema half.",
                "Resume without a prerequisite.",
                "creating a prerequisite",
            ),
        ] {
            let card = plain_yes_no("How should this item proceed?", yes, no);
            let err = validate_gatekeeper_card_wired_effects(&card, &GatekeeperCardWiring::default()).unwrap_err();
            assert!(
                err.contains(expected_fragment),
                "expected `{expected_fragment}` in `{err}`"
            );
        }
    }

    #[test]
    fn rejects_stay_waiting_promises_on_plain_yes_no_buttons() {
        for (yes, no, label) in [
            (
                "Start switching off the old paths now.",
                "Leaves this work waiting. Nothing else changes.",
                "No",
            ),
            (
                "Leaves this work waiting. Nothing else changes.",
                "Start switching off the old paths now.",
                "Yes",
            ),
            (
                "Start switching off the old paths now.",
                "Keep waiting for the 24-hour production trial.",
                "No",
            ),
        ] {
            let card = plain_yes_no("Start switching off the old PR-reporting paths now?", yes, no);
            let err = validate_gatekeeper_card_wired_effects(&card, &GatekeeperCardWiring::default()).unwrap_err();
            assert!(
                err.contains(&format!("`{label}:`")) && err.contains("stays waiting"),
                "expected `{label}:` stay-waiting rejection, got: {err}"
            );
        }
    }

    #[test]
    fn waiting_decline_requires_a_gate_and_no_action_on_that_answer() {
        let card = plain_yes_no("Merge the test fix and continue?", "Merge the fix.", "Keep waiting.");
        let actions = [AnswerAction::parse("yes=merge prerequisite").unwrap()];
        let wiring = GatekeeperCardWiring {
            bound_actions: &actions,
            has_gating_prerequisites: true,
            ..GatekeeperCardWiring::default()
        };
        assert!(validate_gatekeeper_card_wired_effects(&card, &wiring).is_ok());
        assert!(
            validate_gatekeeper_card_wired_effects(
                &card,
                &GatekeeperCardWiring {
                    has_gating_prerequisites: false,
                    ..wiring
                }
            )
            .is_err()
        );

        let actions = [
            actions[0].clone(),
            AnswerAction::parse("no=undepend dependent prerequisite").unwrap(),
        ];
        assert!(
            validate_gatekeeper_card_wired_effects(
                &card,
                &GatekeeperCardWiring {
                    bound_actions: &actions,
                    ..wiring
                }
            )
            .is_err()
        );
    }

    #[test]
    fn stay_waiting_text_is_allowed_on_a_wired_park_option() {
        let card = OperatorQuestion {
            text: "How should this blocked item proceed?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Start now"),
                OperatorChoiceOption::new("Keep waiting", ChoiceDisposition::Park),
            ]),
            explanation: "Context:\nThe production trial has not finished.\nStart now:\nA worker starts the \
                           migration.\nKeep waiting:\nLeaves this work waiting. Nothing else \
                           changes.\nRecommendation:\nChoose Keep waiting."
                .into(),
        };
        assert!(validate_gatekeeper_card_wired_effects(&card, &GatekeeperCardWiring::default()).is_ok());
    }

    #[test]
    fn keep_waiting_resume_option_is_not_a_yes_no_stay_waiting_promise() {
        let card = OperatorQuestion {
            text: "Resume the dependent work, or keep waiting for the build fix?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Resume dependent work"),
                OperatorChoiceOption::resume("Keep waiting"),
            ]),
            explanation: "Context:\nThe build fix is in flight.\nResume dependent work:\nA worker resumes \
                           the dependent work.\nKeep waiting:\nKeep waiting for the build \
                           fix.\nRecommendation:\nChoose Keep waiting."
                .into(),
        };
        assert!(validate_gatekeeper_card_wired_effects(&card, &GatekeeperCardWiring::default()).is_ok());
    }

    #[test]
    fn allows_wired_close_dispositions_bound_actions_and_engine_file_count_cards() {
        // 1. `--complete-on-yes` wires closure on Yes, while negated closure on No is permitted.
        let close_card = plain_yes_no(
            "Close this item because the work is already complete?",
            "Close this item without starting another worker.",
            "Do not close this item; a worker resumes to finish the remaining work.",
        );
        assert!(
            validate_gatekeeper_card_wired_effects(
                &close_card,
                &GatekeeperCardWiring {
                    complete_item_on_yes: true,
                    is_raise_card: true,
                    ..Default::default()
                },
            )
            .is_ok()
        );

        // 2. Multiple-choice card with wired Resume / Park / Archive dispositions.
        let mc = OperatorQuestion {
            text: "How should this stuck item proceed?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Resume"),
                OperatorChoiceOption::new("Hold", ChoiceDisposition::Park),
                OperatorChoiceOption::new("Archive", ChoiceDisposition::Archive),
            ]),
            explanation: "Context:\nThe item hit repeated failures.\nResume:\nA worker resumes the build.\nHold:\nPark this item for later review.\nArchive:\nArchive this item.\nRecommendation:\nChoose Resume."
                .into(),
        };
        assert!(validate_gatekeeper_card_wired_effects(&mc, &GatekeeperCardWiring::default()).is_ok());

        // 3. Forwarded progression card with bound `--on-answer` actions.
        let bound_card = plain_yes_no(
            "Skip the obsolete revision and drop the wait?",
            "Archive this revision so conflict work can proceed.",
            "Remove the dependency and start the dependent work.",
        );
        let bound_actions = [
            AnswerAction::parse("yes=archive-revision task_rev").unwrap(),
            AnswerAction::parse("no=undepend task_dep task_prereq").unwrap(),
        ];
        assert!(
            validate_gatekeeper_card_wired_effects(
                &bound_card,
                &GatekeeperCardWiring {
                    bound_actions: &bound_actions,
                    ..Default::default()
                },
            )
            .is_ok()
        );

        // 4. Forwarded engine clunky-split card (`Split` / `Bypass limit`) actually wires both!
        let clunky = OperatorQuestion {
            text: "Split out 'Storage layer' first, or keep one PR (35 files, 17% over the 30-file limit)?".into(),
            answer_type: OperatorAnswerType::CreatePrerequisiteTask {
                name: "Storage layer".into(),
                brief: "Land the storage schema.".into(),
                file_count_bypass: Some(FileCountBypassSpec {
                    files: 35,
                    limit: 30,
                    split_clunky_reason: Some("Tightly coupled types".into()),
                }),
                option_labels: Some(AnswerOptionLabels::split_or_bypass()),
                existing_id: None,
                existing_pr: None,
            },
            explanation: "Context:\n35 files.\nSplit:\nCreate a prerequisite for the storage layer.\nBypass limit:\nKeep one PR with a file-count bypass.\nRecommendation:\nSplit."
                .into(),
        };
        assert!(validate_gatekeeper_card_wired_effects(&clunky, &GatekeeperCardWiring::default()).is_ok());
    }

    #[test]
    fn clunky_split_card_allows_two_way_wording_but_rejects_three_or_more_and_project_wording() {
        let make_clunky = |split_body: &str| OperatorQuestion {
            text: "Split out 'Storage layer' first, or keep one PR (34 files, 13% over the 30-file limit)?".into(),
            answer_type: OperatorAnswerType::CreatePrerequisiteTask {
                name: "Storage layer".into(),
                brief: "Land the storage schema.".into(),
                file_count_bypass: Some(FileCountBypassSpec {
                    files: 34,
                    limit: 30,
                    split_clunky_reason: Some("Tightly coupled types".into()),
                }),
                option_labels: Some(AnswerOptionLabels::split_or_bypass()),
                existing_id: None,
                existing_pr: None,
            },
            explanation: format!(
                "Context:\n34 files.\nSplit:\n{split_body}\nBypass limit:\nKeep one PR with a file-count bypass.\nRecommendation:\nSplit."
            ),
        };

        // Two-way split wording is accurately wired by CreatePrerequisiteTask (1 prerequisite + parked original).
        for allowed in [
            "Split the change into two pull requests.",
            "Split this into 2 PRs so each stays under the limit.",
        ] {
            let card = make_clunky(allowed);
            assert!(
                validate_gatekeeper_card_wired_effects(&card, &GatekeeperCardWiring::default()).is_ok(),
                "expected two-way wording to be allowed: {allowed}"
            );
        }

        // Three-or-more or project wording still exceeds what CreatePrerequisiteTask actually wires.
        for rejected in [
            "Split the change into three pull requests.",
            "Split this into 3 PRs.",
            "Split the work into multiple pull requests.",
            "Restructure the chore into a small project of two pieces.",
            "Create a project for the split work.",
        ] {
            let card = make_clunky(rejected);
            let err = validate_gatekeeper_card_wired_effects(&card, &GatekeeperCardWiring::default()).unwrap_err();
            assert!(
                err.contains("`Split:`") && err.contains("multiple items or a project"),
                "expected rejection for `{rejected}`, got: {err}"
            );
        }

        // On a plain YesNo card (creates_single_prerequisite = false), two-way split wording is still rejected.
        let plain_two_way = plain_yes_no(
            "How should this item proceed?",
            "Split the change into two pull requests.",
            "Resume work as-is.",
        );
        let err = validate_gatekeeper_card_wired_effects(&plain_two_way, &GatekeeperCardWiring::default()).unwrap_err();
        assert!(
            err.contains("`Yes:`") && err.contains("multiple items or a project"),
            "{err}"
        );
    }
}
