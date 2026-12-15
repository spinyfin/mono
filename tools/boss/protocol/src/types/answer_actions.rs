//! Board changes the engine makes itself when the owner answers a question.
//!
//! A question to the owner is a decision, never a to-do. When an answer means
//! the board should change (close a dead revision, start a row, drop a
//! dependency), the run that asks binds that change to the answer as an
//! [`AnswerAction`], and the engine applies it in the transaction that records
//! the answer. An answer either takes effect or is refused with the reason;
//! it is never recorded and then left for someone to carry out.
//!
//! The bound actions ride beside the typed `run_done` payload under
//! [`ANSWER_ACTIONS_KEY`], the way the question criterion does, so the many
//! existing payload literals are unaffected.
//!
//! [`owner_handoff_wording`] and [`owner_voiced_label`] are the other half of
//! the rule: they name wording that hands a board change to the owner
//! ("please delete that row on the board", "I will delete the row now"). The
//! engine refuses a progression question worded that way, and a test runs every
//! engine-defined option set through the same two functions.

use serde::{Deserialize, Serialize};

use super::proposal::{OperatorAnswer, OperatorAnswerType};

/// Key of the stored `run_done` payload that carries the bound actions.
pub const ANSWER_ACTIONS_KEY: &str = "answer_actions";

/// A board change the engine applies as the owner when the option it is bound
/// to is chosen. Ids are a canonical `task_…` id or a friendly short id; the
/// engine resolves them, and every one must be inside the neighbourhood of the
/// run that asked.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerAction {
    /// Close a revision of the item's own PR chain and release what waits on it.
    ArchiveRevision { revision: String },
    /// Start an item, as an explicit start by the owner.
    Start { item: String },
    /// Remove the dependency of `dependent` on `prerequisite`.
    Undepend { dependent: String, prerequisite: String },
    /// Set an item's priority (`low`, `medium`, `high` or `critical`), as the
    /// owner. Only the owner can raise an item to `critical`.
    SetPriority { item: String, priority: String },
    /// Stop the worker that is on an item: cancel its execution and tear its
    /// pane and lease down. The item goes back to waiting for a worker.
    StopWorker { item: String },
    /// Record the owner's request to merge an item's pull request, the same
    /// standing request an accepted Merge When Ready leaves.
    Merge { item: String },
}

/// The priorities `set-priority` accepts: the engine's own vocabulary.
const PRIORITIES: [&str; 4] = ["low", "medium", "high", "critical"];

impl OwnerAction {
    /// The spellings [`Self::parse`] accepts, for help and error text.
    pub const SPELLINGS: &'static str = "`archive-revision <id>`, `start <id>`, `undepend <dependent-id> <prerequisite-id>`, \
         `set-priority <id> <low|medium|high|critical>`, `stop-worker <id>` or `merge <id>`";

    /// Parse the command-line spelling of a change.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let words: Vec<&str> = spec.split_whitespace().collect();
        match words.as_slice() {
            ["archive-revision", revision] => Ok(Self::ArchiveRevision {
                revision: (*revision).to_owned(),
            }),
            ["start", item] => Ok(Self::Start {
                item: (*item).to_owned(),
            }),
            ["undepend", dependent, prerequisite] => Ok(Self::Undepend {
                dependent: (*dependent).to_owned(),
                prerequisite: (*prerequisite).to_owned(),
            }),
            ["set-priority", item, priority] => {
                let priority = priority.to_ascii_lowercase();
                if !PRIORITIES.contains(&priority.as_str()) {
                    return Err(format!(
                        "`{priority}` is not a priority; `set-priority` takes one of low, medium, high or critical"
                    ));
                }
                Ok(Self::SetPriority {
                    item: (*item).to_owned(),
                    priority,
                })
            }
            ["stop-worker", item] => Ok(Self::StopWorker {
                item: (*item).to_owned(),
            }),
            ["merge", item] => Ok(Self::Merge {
                item: (*item).to_owned(),
            }),
            _ => Err(format!(
                "`{spec}` is not a change the engine can make; expected {}",
                Self::SPELLINGS
            )),
        }
    }

    /// Every work item the change names.
    pub fn targets(&self) -> Vec<&str> {
        match self {
            Self::ArchiveRevision { revision } => vec![revision],
            Self::Start { item }
            | Self::SetPriority { item, .. }
            | Self::StopWorker { item }
            | Self::Merge { item } => vec![item],
            Self::Undepend {
                dependent,
                prerequisite,
            } => vec![dependent, prerequisite],
        }
    }

    /// The change in the words of [`Self::parse`], for messages and records.
    pub fn spelling(&self) -> String {
        match self {
            Self::ArchiveRevision { revision } => format!("archive-revision {revision}"),
            Self::Start { item } => format!("start {item}"),
            Self::SetPriority { item, priority } => format!("set-priority {item} {priority}"),
            Self::StopWorker { item } => format!("stop-worker {item}"),
            Self::Merge { item } => format!("merge {item}"),
            Self::Undepend {
                dependent,
                prerequisite,
            } => format!("undepend {dependent} {prerequisite}"),
        }
    }
}

/// One answer of a question and the change the engine makes when it is chosen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AnswerAction {
    /// `yes` or `no` for a Yes/No question; the option label, verbatim, for a
    /// multiple-choice one.
    pub answer: String,
    pub action: OwnerAction,
}

impl AnswerAction {
    /// Parse `<answer>=<change>`, for example `yes=archive-revision <id>`. The
    /// split is at the last `=`, so an option label may contain one.
    pub fn parse(flag: &str) -> Result<Self, String> {
        let Some((answer, spec)) = flag.rsplit_once('=') else {
            return Err(format!(
                "`{flag}` must be `<answer>=<change>`, for example `yes=archive-revision <id>`"
            ));
        };
        let answer = answer.trim();
        if answer.is_empty() {
            return Err(format!("`{flag}` names no answer before the `=`"));
        }
        Ok(Self {
            answer: answer.to_owned(),
            action: OwnerAction::parse(spec)?,
        })
    }

    /// Whether this is the change bound to `answer`.
    pub fn applies_to(&self, answer: &OperatorAnswer) -> bool {
        match answer {
            OperatorAnswer::YesNo { value } => self.answer.eq_ignore_ascii_case(if *value { "yes" } else { "no" }),
            OperatorAnswer::MultipleChoice { value } => &self.answer == value,
            // Per-item decisions are the engine's own scope gate; no bound change rides on them.
            OperatorAnswer::PerItemChoice { .. } => false,
        }
    }
}

/// Check bound actions against the question they belong to: only a plain
/// Yes/No or a multiple-choice question carries them, each names one of the
/// question's answers, and no answer has two.
pub fn validate_answer_actions(answer_type: &OperatorAnswerType, actions: &[AnswerAction]) -> Result<(), String> {
    for (index, bound) in actions.iter().enumerate() {
        match answer_type {
            OperatorAnswerType::YesNo => {
                if !["yes", "no"].iter().any(|name| bound.answer.eq_ignore_ascii_case(name)) {
                    return Err(format!(
                        "`{}` is not an answer of a yes-no question; bind the change to `yes` or `no`",
                        bound.answer
                    ));
                }
            }
            OperatorAnswerType::MultipleChoice { choices, .. } => {
                if !choices.contains(&bound.answer) {
                    return Err(format!("`{}` is not one of the offered choices", bound.answer));
                }
            }
            OperatorAnswerType::CreatePrerequisiteTask { .. }
            | OperatorAnswerType::LinkPrerequisiteTask { .. }
            | OperatorAnswerType::PerItemChoice { .. } => {
                return Err(
                    "a prerequisite or per-item question already says what each answer does; it cannot also bind a change".into(),
                );
            }
        }
        if bound.action.targets().iter().any(|target| target.trim().is_empty()) {
            return Err(format!("the change bound to `{}` names an empty id", bound.answer));
        }
        if actions[..index]
            .iter()
            .any(|earlier| earlier.answer.eq_ignore_ascii_case(&bound.answer))
        {
            return Err(format!("`{}` has more than one change bound to it", bound.answer));
        }
    }
    Ok(())
}

/// The actions a stored `run_done` payload binds to its question's answers.
/// Empty when it binds none. An unreadable value is an error, never an empty
/// list: an answer whose change cannot be read must not be recorded as applied.
pub fn run_done_answer_actions(payload_json: &str) -> Result<Vec<AnswerAction>, String> {
    let payload: serde_json::Value =
        serde_json::from_str(payload_json).map_err(|err| format!("stored declaration is not JSON: {err}"))?;
    match payload.get(ANSWER_ACTIONS_KEY) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|err| format!("stored `{ANSWER_ACTIONS_KEY}` cannot be read: {err}")),
    }
}

/// Verbs that change the board. Matched as whole words.
const BOARD_VERBS: &[&str] = &[
    "archive",
    "cancel",
    "close",
    "delete",
    "drag",
    "drop",
    "move",
    "park",
    "reap",
    "redispatch",
    "remove",
    "reopen",
    "restart",
    "start",
    "stop",
    "unblock",
    "unpark",
];

/// Words that may stand between "you" or "please" and the verb it governs.
const FILLERS: &[&str] = &[
    "also", "can", "could", "first", "go", "have", "just", "ll", "may", "might", "must", "need", "now", "should",
    "then", "to", "will", "would",
];

/// Phrases that put the change in the owner's hands whatever the verb.
const BY_HAND: &[&str] = &["by hand", "manually", "yourself"];

/// Where the owner would have to go to make a change themselves.
const BOARD_PLACES: &[&str] = &[
    "on the board",
    "from the board",
    "off the board",
    "on the kanban",
    "in the app",
];

/// Commands the owner would have to run themselves.
const OWNER_COMMANDS: &[&str] = &["bossctl", "boss task ", "boss chore ", "boss engine "];

fn is_ing_form(word: &str, verb: &str) -> bool {
    let without_e = verb.strip_suffix('e').unwrap_or(verb);
    let doubled = verb.chars().last().map(|last| format!("{verb}{last}ing"));
    word == format!("{verb}ing") || word == format!("{without_e}ing") || doubled.as_deref() == Some(word)
}

/// Why `text` hands a board change to the owner, as the phrase that does it,
/// or `None` when it does not.
///
/// Four shapes are named, each of them wording under which the owner, not the
/// engine, would make the change:
///
/// - "by hand", "manually", "yourself";
/// - "you" or "please" governing a board verb ("you archive", "please delete",
///   "you will need to start");
/// - a sentence that opens with a board verb and says where to do it ("Delete
///   the cancelled row on the board", "Deleting the row on the board lets …");
/// - a command to run (`bossctl …`, `boss task …`).
///
/// A board verb on its own is fine: "Archive the cancelled build-fix" names
/// what the engine does when the change is bound to that answer.
pub fn owner_handoff_wording(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    for sentence in lower.split(['.', '?', '!', ';', '\n']) {
        if let Some(phrase) = BY_HAND
            .iter()
            .chain(OWNER_COMMANDS)
            .find(|phrase| sentence.contains(**phrase))
        {
            return Some(phrase.trim().to_owned());
        }
        let words: Vec<&str> = sentence
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        for (index, word) in words.iter().enumerate() {
            if !matches!(*word, "you" | "please") {
                continue;
            }
            let governed = words[index + 1..].iter().find(|next| !FILLERS.contains(next));
            if let Some(verb) = governed.filter(|next| BOARD_VERBS.contains(next)) {
                return Some(format!("{word} {verb}"));
            }
        }
        let opens_with_board_verb = words.first().and_then(|first| {
            BOARD_VERBS
                .iter()
                .find(|verb| first == *verb || is_ing_form(first, verb))
        });
        if let Some(verb) = opens_with_board_verb
            && let Some(place) = BOARD_PLACES.iter().find(|place| sentence.contains(**place))
        {
            return Some(format!("{verb} … {place}"));
        }
    }
    None
}

/// Why `text` points at content the owner cannot see ("above", "below",
/// "attached", "the changes") when the request carries no look-at pointer.
///
/// The admission check calls this only when the pointer list is empty: a
/// request that names the file, check, finding, or document anchor may still
/// say "the changes" because the owner can open the thing it refers to.
pub fn unshown_content_reference(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for phrase in ["above", "below", "attached", "the changes"] {
        let found = lower.match_indices(phrase).any(|(index, _)| {
            let before_ok = index == 0 || !lower[..index].chars().next_back().is_some_and(|c| c.is_alphanumeric());
            let after = index + phrase.len();
            let after_ok = after == lower.len() || !lower[after..].chars().next().is_some_and(|c| c.is_alphanumeric());
            before_ok && after_ok
        });
        if found {
            return Some(phrase.to_owned());
        }
    }
    None
}

/// Why `text` uses the engine's internal process vocabulary outside
/// `Details:` — "forwarded", "relied on", or the name of an internal role.
///
/// Owner-facing text says what is being decided and what happens next, not how
/// the request reached the owner. The typed reason class and producer field
/// carry the process facts instead.
pub fn process_vocabulary(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for phrase in [
        "forwarded",
        "relied on",
        "gatekeeper",
        "background coordinator",
        "background reviewer",
        "coordinator",
        "passthrough",
        "pass-through",
        "progression agent",
        "boothby",
    ] {
        let found = lower.match_indices(phrase).any(|(index, _)| {
            let before_ok = index == 0 || !lower[..index].chars().next_back().is_some_and(|c| c.is_alphanumeric());
            let after = index + phrase.len();
            let after_ok = after == lower.len() || !lower[after..].chars().next().is_some_and(|c| c.is_alphanumeric());
            before_ok && after_ok
        });
        if found {
            return Some(phrase.to_owned());
        }
    }
    None
}

/// Why a button label speaks as the owner promising to act ("I will delete
/// the cancelled row now"), or `None`. A label names what the engine does when
/// it is chosen, so it is never in the first person.
pub fn owner_voiced_label(label: &str) -> Option<String> {
    let lower = label.trim().to_lowercase().replace('’', "'");
    ["i will ", "i'll ", "i'm ", "i am ", "i can ", "i ", "let me "]
        .iter()
        .find(|opening| lower.starts_with(**opening))
        .map(|opening| opening.trim().to_owned())
}

/// The parts of a labelled explanation that say what an answer does.
///
/// `Details:` is always evidence and is dropped. For a Yes/No question,
/// `Context:` describes the situation and is dropped too; `Yes:`, `No:` and
/// `Recommendation:` are what the owner reads as "what happens if I pick
/// this". A multiple-choice question has no `Yes:` / `No:` sections: it says
/// in `Context:` what each option leads to, so that section is kept.
pub fn explanation_decision_text(explanation: &str, answer_type: &OperatorAnswerType) -> String {
    let keep_context = matches!(answer_type, OperatorAnswerType::MultipleChoice { .. });
    let mut kept = Vec::new();
    let mut in_context = false;
    for line in explanation.lines() {
        match line.trim() {
            "Details:" => break,
            "Context:" => in_context = !keep_context,
            "Yes:" | "No:" | "Recommendation:" | "Split:" | "Bypass limit:" => in_context = false,
            body if !in_context && !body.is_empty() => kept.push(body),
            _ => {}
        }
    }
    kept.join("\n")
}

/// The user-facing portion of a labelled explanation: every line before `Details:`.
///
/// `Details:` holds expandable technical evidence and is excluded so that
/// plain-language checks only govern what the owner reads to make the decision.
pub fn explanation_user_facing_text(explanation: &str) -> String {
    let mut kept = Vec::new();
    for line in explanation.lines() {
        if line.trim() == "Details:" {
            break;
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// Returns the first internal execution id (`exec_…`) or task id (`task_…`,
/// `T<n>`, `P<n>` with 2+ digits) found in `text`, or `None` when the text
/// contains none.
pub fn internal_id_in_question_text(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < bytes.len() {
        let at_boundary = i == 0 || !is_word(bytes[i - 1]);
        if at_boundary {
            let rest = &text[i..];
            if rest.starts_with("exec_") || rest.starts_with("task_") {
                let prefix_len = 5;
                let end = rest[prefix_len..]
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .map_or(rest.len(), |n| prefix_len + n);
                if end > prefix_len {
                    return Some(rest[..end].to_owned());
                }
            } else if rest.starts_with('T') || rest.starts_with('P') {
                let digits_len = rest[1..].bytes().take_while(|b| b.is_ascii_digit()).count();
                let after = i + 1 + digits_len;
                let end_boundary = after == bytes.len() || !is_word(bytes[after]);
                if digits_len >= 2 && end_boundary {
                    let token = &rest[..1 + digits_len];
                    let is_percentile = rest.starts_with('P')
                        && matches!(&rest[1..1 + digits_len], "50" | "75" | "90" | "95" | "99" | "999");
                    if !is_percentile {
                        return Some(token.to_owned());
                    }
                }
            }
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// Why `question`'s user-facing text leaks an internal execution or task id,
/// returning `(field, message)` when it does.
pub fn question_internal_id_error(question: &super::proposal::OperatorQuestion) -> Option<(&'static str, String)> {
    let refusal = |id: &str| {
        format!(
            "user-facing question text must use plain language and not include internal id `{id}`; move technical \
             references to `Details:`"
        )
    };
    if let Some(id) = internal_id_in_question_text(&question.text) {
        return Some(("question.text", refusal(&id)));
    }
    if let OperatorAnswerType::MultipleChoice { choices, .. } = &question.answer_type {
        for choice in choices {
            if let Some(id) = internal_id_in_question_text(choice) {
                return Some(("question.answer_type.choices", refusal(&id)));
            }
        }
    }
    let user_facing = explanation_user_facing_text(&question.explanation);
    if let Some(id) = internal_id_in_question_text(&user_facing) {
        return Some(("question.explanation", refusal(&id)));
    }
    None
}

/// Labels of the question the engine files when progression runs out of attempts.
pub const LADDER_PARK_IT: &str = "Park it";
pub const LADDER_ARCHIVE_IT: &str = "Archive it";
pub const LADDER_KEEP_TRYING: &str = "Keep trying";

/// Nouns the engine puts on item-local Park / Archive options.
pub const ITEM_DISPOSITION_NOUNS: &[&str] = &["item", "chore", "task", "revision", "followup"];

/// Park / Archive labels the engine carries out without a bound change.
pub fn item_disposition_labels() -> Vec<String> {
    ITEM_DISPOSITION_NOUNS
        .iter()
        .flat_map(|noun| [format!("Archive this {noun}"), format!("Park this {noun}")])
        .collect()
}

/// Every option set the engine itself puts on a question. Producers read
/// their labels from here; the wording guard iterates the same list.
pub fn engine_option_sets() -> Vec<(&'static str, Vec<String>)> {
    let labels = super::answer_labels::AnswerOptionLabels::split_or_bypass();
    vec![
        (
            "out of attempts",
            vec![
                LADDER_PARK_IT.to_owned(),
                LADDER_ARCHIVE_IT.to_owned(),
                LADDER_KEEP_TRYING.to_owned(),
            ],
        ),
        (
            "architectural mismatch",
            vec![
                super::conflict_mismatch::CONFLICT_MISMATCH_CHOICE_REWRITE.to_owned(),
                super::conflict_mismatch::CONFLICT_MISMATCH_CHOICE_FORCE_MERGE.to_owned(),
            ],
        ),
        ("split or bypass", vec![labels.yes, labels.no]),
        ("item dispositions", item_disposition_labels()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yes() -> OperatorAnswer {
        OperatorAnswer::YesNo { value: true }
    }

    fn choose(value: &str) -> OperatorAnswer {
        OperatorAnswer::MultipleChoice { value: value.into() }
    }

    #[test]
    fn a_change_is_parsed_from_its_command_line_spelling_and_back() {
        let revision = String::from("task-rev");
        let dependent = String::from("task-dependent");
        let archive = format!("archive-revision {revision}");
        let undepend = format!("undepend {dependent} {revision}");
        for spec in [
            archive.as_str(),
            "start task_abc",
            undepend.as_str(),
            "set-priority task_abc critical",
            "stop-worker task_abc",
            "merge task_abc",
        ] {
            assert_eq!(OwnerAction::parse(spec).unwrap().spelling(), spec);
        }
        assert_eq!(
            OwnerAction::parse(&undepend).unwrap().targets(),
            vec![dependent.as_str(), revision.as_str()]
        );
        for spec in ["set-priority task_abc low", "stop-worker task_abc", "merge task_abc"] {
            assert_eq!(OwnerAction::parse(spec).unwrap().targets(), vec!["task_abc"]);
        }
        assert_eq!(
            OwnerAction::parse("set-priority task_abc HIGH").unwrap().spelling(),
            "set-priority task_abc high"
        );
        for bad in [
            "",
            "archive-revision",
            &format!("delete {revision}"),
            "start task-one task-two",
            &format!("undepend {dependent}"),
            "set-priority task_abc",
            "stop-worker",
            "merge task_abc task_def",
        ] {
            let error = OwnerAction::parse(bad).unwrap_err();
            assert!(error.contains("archive-revision <id>"), "{error}");
        }
    }

    #[test]
    fn an_unknown_priority_is_refused_with_the_priorities_it_takes() {
        let error = OwnerAction::parse("set-priority task_abc urgent").unwrap_err();
        assert!(error.contains("low, medium, high or critical"), "{error}");
    }

    #[test]
    fn a_bound_action_splits_at_the_last_equals_and_matches_its_answer() {
        let revision = String::from("task-rev");
        let bound = AnswerAction::parse(&format!("yes=archive-revision {revision}")).unwrap();
        assert_eq!(bound.answer, "yes");
        assert!(bound.applies_to(&yes()));
        assert!(!bound.applies_to(&OperatorAnswer::YesNo { value: false }));
        assert!(!bound.applies_to(&choose("Yes, skip it")));

        let labelled = AnswerAction::parse(&format!("Skip a=b build-fix=start {revision}")).unwrap();
        assert_eq!(labelled.answer, "Skip a=b build-fix");
        assert!(labelled.applies_to(&choose("Skip a=b build-fix")));
        assert!(!labelled.applies_to(&choose("skip a=b build-fix")));

        assert!(AnswerAction::parse(&format!("archive-revision {revision}")).is_err());
        assert!(AnswerAction::parse(&format!("=start {revision}")).is_err());
    }

    #[test]
    fn bound_actions_must_name_an_answer_the_question_offers() {
        let archive = |answer: &str| AnswerAction {
            answer: answer.into(),
            action: OwnerAction::ArchiveRevision {
                revision: String::from("task-rev"),
            },
        };
        assert!(validate_answer_actions(&OperatorAnswerType::YesNo, &[archive("Yes"), archive("no")]).is_ok());
        assert!(validate_answer_actions(&OperatorAnswerType::YesNo, &[archive("maybe")]).is_err());
        assert!(validate_answer_actions(&OperatorAnswerType::YesNo, &[archive("yes"), archive("YES")]).is_err());

        let choices = OperatorAnswerType::multiple_choice(vec![
            super::super::proposal::OperatorChoiceOption::resume("Skip the build-fix"),
            super::super::proposal::OperatorChoiceOption::resume("Run it first"),
        ]);
        assert!(validate_answer_actions(&choices, &[archive("Skip the build-fix")]).is_ok());
        assert!(validate_answer_actions(&choices, &[archive("yes")]).is_err());

        let prerequisite = OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: Some("task_revision".into()),
            existing_pr: None,
            work_item_id: String::new(),
            name: String::new(),
            pr_url: None,
        };
        assert!(validate_answer_actions(&prerequisite, &[archive("yes")]).is_err());
        assert!(validate_answer_actions(&prerequisite, &[]).is_ok());
    }

    #[test]
    fn stored_actions_are_read_from_beside_the_typed_payload() {
        let revision = String::from("task-rev");
        let stored = format!(
            r#"{{"outcome":"blocked","summary":"s","answer_actions":[
            {{"answer":"yes","action":{{"kind":"archive_revision","revision":"{revision}"}}}},
            {{"answer":"no","action":{{"kind":"start","item":"{revision}"}}}}]}}"#
        );
        let actions = run_done_answer_actions(&stored).unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[1].action, OwnerAction::Start { item: revision });
        assert_eq!(
            run_done_answer_actions(r#"{"outcome":"blocked","summary":"s"}"#).unwrap(),
            vec![]
        );
        // An unreadable value is refused rather than read as "nothing bound".
        assert!(run_done_answer_actions(r#"{"answer_actions":[{"answer":"yes"}]}"#).is_err());
        assert!(
            run_done_answer_actions(r#"{"answer_actions":[{"answer":"yes","action":{"kind":"delete"}}]}"#).is_err()
        );
    }

    /// The wording of the questions that reached the owner when a cancelled
    /// CI-fix revision blocked the conflict work on a pull request.
    #[test]
    fn wording_that_hands_the_change_to_the_owner_is_named() {
        for (text, phrase) in [
            (
                "Answering yes did not remove the cancelled build-fix. Please delete that row on the board so \
                 conflict work can start, or start that row to run the build-fix first?",
                "please delete",
            ),
            ("You archive the cancelled build-fix.", "you archive"),
            (
                "Delete the cancelled row on the board, because the pull request already passes its checks.",
                "delete … on the board",
            ),
            (
                "Deleting the cancelled row on the board lets the conflict work start.",
                "delete … on the board",
            ),
            ("You will need to start the build-fix again.", "you start"),
            ("Remove the dependency by hand, then answer.", "by hand"),
            ("Run `bossctl work start task_revision` to resume.", "bossctl"),
            ("The row has to be closed manually.", "manually"),
        ] {
            assert_eq!(owner_handoff_wording(text).as_deref(), Some(phrase), "{text}");
        }
    }

    #[test]
    fn wording_that_names_what_the_engine_does_is_left_alone() {
        for text in [
            "Skip that build-fix so we can resolve the conflicts with main?",
            "Skip the unstarted build-fix. The already-created conflict-resolution revision then starts.",
            "Archive the cancelled build-fix, because the pull request head already passes its checks.",
            "Start the cancelled build-fix",
            "The cancelled row stays on the board until the conflict work lands.",
            "The engine archives the cancelled build-fix and the conflict work starts.",
            "Do you want the redesign kept?",
            "Progression could not unstick this item. Park it, archive it, or keep trying?",
        ] {
            assert_eq!(owner_handoff_wording(text), None, "{text}");
        }
    }

    #[test]
    fn a_label_in_the_first_person_is_the_owner_promising_to_act() {
        for label in [
            "I will delete the cancelled row now",
            "I’ll archive it",
            "Let me start it",
        ] {
            assert!(owner_voiced_label(label).is_some(), "{label}");
        }
        for label in [
            "Start the cancelled build-fix",
            "Archive this item",
            "Keep trying",
            "Ignore it",
        ] {
            assert_eq!(owner_voiced_label(label), None, "{label}");
        }
    }

    #[test]
    fn an_unshown_reference_is_only_a_reference_when_no_pointer_exists() {
        for text in [
            "Please look above for the details.",
            "See below.",
            "The attached log shows it.",
            "The changes are small.",
        ] {
            assert!(unshown_content_reference(text).is_some(), "{text}");
        }
        for text in [
            "The release is waiting on the failing check.",
            "The value is aboveboard.",
            "The attachment is generated by the build.",
        ] {
            assert_eq!(unshown_content_reference(text), None, "{text}");
        }
    }

    #[test]
    fn process_vocabulary_is_rejected_outside_details() {
        for text in [
            "The background reviewer forwarded this.",
            "We relied on the gatekeeper.",
            "The coordinator escalated it.",
            "This passed through the progression agent.",
        ] {
            assert!(process_vocabulary(text).is_some(), "{text}");
        }
        for text in [
            "The engine retries the failed check.",
            "The next worker picks this up.",
            "The pull request is ready to merge.",
        ] {
            assert_eq!(process_vocabulary(text), None, "{text}");
        }
    }

    #[test]
    fn decision_text_is_every_section_but_context_and_details() {
        let explanation = "Context:\nPlease delete nothing here.\nYes:\nThe build-fix is skipped.\nNo:\nIt runs \
                           first.\nRecommendation:\nSkip it.\nDetails:\nbossctl output";
        assert_eq!(
            explanation_decision_text(explanation, &OperatorAnswerType::YesNo),
            "The build-fix is skipped.\nIt runs first.\nSkip it."
        );
        assert_eq!(
            explanation_decision_text(
                "Context:\nc\nRecommendation:\nPick the first.",
                &OperatorAnswerType::YesNo
            ),
            "Pick the first."
        );
    }

    #[test]
    fn a_multiple_choice_context_that_hands_a_change_to_the_owner_is_in_the_decision_text() {
        let explanation = "Context:\nSkip: you delete the cancelled row on the board.\nKeep: the engine archives \
                           it.\nRecommendation:\nKeep it.";
        let multiple = OperatorAnswerType::multiple_choice(vec![
            super::super::proposal::OperatorChoiceOption::resume("Skip"),
            super::super::proposal::OperatorChoiceOption::resume("Keep"),
        ]);
        let decision = explanation_decision_text(explanation, &multiple);
        assert!(
            decision.contains("you delete the cancelled row on the board"),
            "{decision}"
        );
        assert_eq!(
            explanation_decision_text(explanation, &OperatorAnswerType::YesNo),
            "Keep it."
        );
    }

    #[test]
    fn internal_id_lint_rejects_exec_and_task_ids_in_user_facing_text() {
        for (text, expected) in [
            (
                "Check exec_18ed5ebfcb24f3e8_52 on the host?",
                "exec_18ed5ebfcb24f3e8_52",
            ),
            ("Unblock task_abc123 first?", "task_abc123"),
            ("Wait for T42 to land?", "T42"),
            ("Check P12 before resuming?", "P12"),
        ] {
            assert_eq!(internal_id_in_question_text(text).as_deref(), Some(expected), "{text}");
        }
        for clean in [
            "Copy sandbox.sh onto the four Linux build hosts?",
            "2026-12-01T00:00:00Z timestamp",
            "T1 test",
            "exec_ is not an id without a suffix",
            "Raise the P99 latency budget?",
            "Keep P50, P75, P90, and P95 latency under budget?",
        ] {
            assert_eq!(internal_id_in_question_text(clean), None, "{clean}");
        }
        let three_nines = format!("Keep P{} latency under 500ms?", 999);
        assert_eq!(internal_id_in_question_text(&three_nines), None);

        let with_details = super::super::proposal::OperatorQuestion {
            text: "Copy sandbox.sh onto the four Linux build hosts?".into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: "Context:\nThe Linux build hosts need the sandbox script.\nYes:\nWork resumes.\nNo:\nWork \
                          stops.\nRecommendation:\nYes.\nDetails:\nFailed in exec_123 on task_456 (T42)."
                .into(),
        };
        assert_eq!(question_internal_id_error(&with_details), None);

        let leaked_in_context = super::super::proposal::OperatorQuestion {
            text: "Copy sandbox.sh onto the four Linux build hosts?".into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: "Context:\nBlocked in exec_123.\nYes:\nWork resumes.\nNo:\nWork stops.".into(),
        };
        assert_eq!(
            question_internal_id_error(&leaked_in_context).map(|(f, _)| f),
            Some("question.explanation")
        );
    }
}
