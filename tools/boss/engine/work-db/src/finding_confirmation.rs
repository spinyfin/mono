//! The decision raised for the repo owner when a revision worker rejects too
//! many review findings, or a severe one.
//!
//! Every scope disposition needs the owner's approval before the finding is
//! resolved. Rejections need approval when they cross the severity or majority
//! threshold. Both use the same durable question and answer path.
//!
//! A rejection is recorded without asking (see [`super::finding_dispositions`]).
//! Two things make it need the owner: more than half of the revision's findings
//! are rejected, or any critical or high finding is. Either marks the work
//! item's rejections `triggered_confirmation`. The owner is asked for the
//! uncovered rejections together; a later rejection after a Confirm or Overturn
//! raises a fresh decision covering only the new uncovered rows.
//!
//! The question is an ordinary multiple-choice operator question, so it shows
//! on the board's decision surface and parks and resumes the item like any
//! other. It is raised by the worker's own `blocked` declaration, or by the
//! engine when that worker ends without declaring (crash, reap, nudge breaker).
//! The engine refuses the worker's `delivered` / `no-changes-needed`
//! declaration while a decision is owed ([`refuse_unconfirmed_finish`]) and
//! spells out the exact command, so the decision cannot be skipped. The answer
//! is written back onto the rejections ([`record_answer`]), where
//! `boss report findings` reads it.

use std::collections::{BTreeMap, HashMap};

use super::*;
use boss_pr_review::{ParsedRevisionFinding, ReviewFindingSeverity, parse_revision_findings};
use boss_protocol::{
    CREATED_VIA_DEFERRED_SCOPE_PREFIX, ExecutionKind, FindingDisposition, OperatorAnswer, OperatorAnswerType,
    OperatorChoiceItem, OperatorChoiceOption, OperatorQuestion, OperatorQuestionSubject, OperatorQuestionView,
    RunDoneOutcome, ScopeDeferralRecord, ScopeDeferralStatus,
};

pub(crate) const MIGRATION_ID: &str = "20261130_1900_finding_disposition_confirmation_question";

/// The rejection choices, in the order the card shows them. Running revisions
/// resume with the recorded answer; confirming a recovered delivered revision
/// restores it to review.
pub const CONFIRM_REJECTIONS: &str = "Leave the code as it is";
pub const OVERTURN_REJECTIONS: &str = "Make the requested changes in this PR";
/// Per-finding choices for a `scope_disposition` decision card.
pub const SCOPE_ACCEPT: &str = "Accept: leave out of this PR";
/// Per-finding accept choice when a card mixes scope dispositions and rejections.
pub const MIXED_ACCEPT: &str = "Accept: defer or confirm rejection";
pub const SCOPE_FIX: &str = "Fix in this PR";
pub const SCOPE_BULK_ACCEPT_ALL: &str = "Accept all";
pub const SCOPE_BULK_FIX_ALL: &str = "Fix all";
/// Legacy multiple-choice labels retained so already-open cards stored before
/// per-finding scope decisions still record answers cleanly.
const LEGACY_CONFIRM_SCOPE: &str = "Confirm: accept the scope disposition";
const LEGACY_REJECT_SCOPE: &str = "Reject: fix the finding in this PR";
const CONFIRM_SCOPE: &str = "Leave it out of this PR";
const REJECT_SCOPE: &str = "Do it in this PR now";
const CONFIRM_MIXED: &str = "Proceed without these changes";
const REJECT_MIXED: &str = "Make all these changes in this PR";
// Questions already stored in the database must remain answerable.
const LEGACY_CHOICES: [(&str, &str); 3] = [
    ("Confirm: the rejections stand", "Overturn: fix the rejected findings"),
    (
        "Confirm: accept the scope disposition",
        "Reject: fix the finding in this PR",
    ),
    (
        "Confirm: accept the scope dispositions and rejections",
        "Reject: fix the scoped and rejected findings",
    ),
];
const CURRENT_CHOICES: [(&str, &str); 3] = [
    (CONFIRM_REJECTIONS, OVERTURN_REJECTIONS),
    (CONFIRM_SCOPE, REJECT_SCOPE),
    (CONFIRM_MIXED, REJECT_MIXED),
];
pub(crate) const RECOVERED_REVIEW_PROPOSAL: &str = "engine:finding_confirmation:in_review";

/// What the owner's answer is stored as on the rejections.
pub const ANSWER_CONFIRMED: &str = "confirmed";
pub const ANSWER_OVERTURNED: &str = "overturned";

/// Add the link from a rejection to the decision that covers it.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !super::schema_init::table_has_column(conn, "pr_review_finding_dispositions", "confirmation_question_id")? {
        conn.execute_batch("ALTER TABLE pr_review_finding_dispositions ADD COLUMN confirmation_question_id TEXT;")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS pr_review_finding_dispositions_question_idx
             ON pr_review_finding_dispositions(confirmation_question_id);",
    )?;
    Ok(())
}

/// Whether a disposition on a finding of this severity is, by itself, enough
/// to need the owner.
fn is_high_severity(severity: &ReviewFindingSeverity) -> bool {
    matches!(severity, ReviewFindingSeverity::Critical | ReviewFindingSeverity::High)
}

/// Whether `rejected` of `total` findings is more than half.
pub(crate) fn is_majority(rejected: usize, total: usize) -> bool {
    total > 0 && rejected * 2 > total
}

/// After a rejection of a finding of `severity` is stored: mark uncovered
/// rejections as needing the owner when this rejection crosses the threshold
/// (high/critical severity, or non-overturned rejections exceed half of the
/// revision's findings) or when an unraised decision is already owed.
///
/// Rejections already linked to a pending or answered decision are untouched,
/// so a later rejection after a prior Confirm or Overturn raises a fresh
/// decision covering only the new uncovered rejections.
pub(crate) fn evaluate_trigger(
    tx: &Connection,
    work_item_id: &str,
    findings_total: usize,
    severity: &ReviewFindingSeverity,
) -> Result<()> {
    let rejected: i64 = tx.query_row(
        "SELECT COUNT(DISTINCT finding_id) FROM pr_review_finding_dispositions
         WHERE work_item_id = ?1 AND (owner_answer IS NULL OR owner_answer != ?2)
           AND disposition != ?3",
        params![
            work_item_id,
            ANSWER_OVERTURNED,
            FindingDisposition::ScopeDisposition.as_str()
        ],
        |row| row.get(0),
    )?;
    let has_owed: bool = tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM pr_review_finding_dispositions WHERE work_item_id = ?1 AND {OWED} AND disposition != 'scope_disposition')"),
        [work_item_id],
        |row| row.get(0),
    )?;
    let crossed = is_high_severity(severity) || is_majority(usize::try_from(rejected)?, findings_total);
    if crossed || has_owed {
        tx.execute(
            "UPDATE pr_review_finding_dispositions SET triggered_confirmation = 1, updated_at = ?2
             WHERE work_item_id = ?1
               AND triggered_confirmation = 0
               AND confirmation_question_id IS NULL
               AND owner_answer IS NULL
               AND disposition != ?3",
            params![
                work_item_id,
                now_string(),
                FindingDisposition::ScopeDisposition.as_str()
            ],
        )?;
    }
    Ok(())
}

const OWED: &str = "triggered_confirmation = 1 AND owner_answer IS NULL";

/// Wording for the decision card and the refusal template: does not presume
/// Confirm, and is correct for every rejection disposition.
const DECISION_RECOMMENDATION: &str = "Leave the code as it is only if the evidence shows the requested changes are unnecessary; otherwise make them here.";

/// A rejection the owner still has to rule on. Title is looked up from the
/// revision description at format time so this stays a five-field row.
#[derive(Clone)]
struct OwedRejection {
    finding_id: String,
    severity: String,
    disposition: String,
    evidence: String,
    review_round: i64,
}

fn owed_rejections(
    conn: &Connection,
    work_item_id: &str,
) -> Result<(
    Vec<OwedRejection>,
    HashMap<String, boss_pr_review::ParsedRevisionFinding>,
)> {
    let mut stmt = conn.prepare(&format!(
        "SELECT finding_id, severity, disposition, evidence, review_round
         FROM pr_review_finding_dispositions
         WHERE work_item_id = ?1 AND {OWED} ORDER BY created_at, id"
    ))?;
    let rows: Vec<OwedRejection> = stmt
        .query_map([work_item_id], |row| {
            Ok(OwedRejection {
                finding_id: row.get(0)?,
                severity: row.get(1)?,
                disposition: row.get(2)?,
                evidence: row.get(3)?,
                review_round: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let titles = query_task(conn, work_item_id)?
        .map(|task| {
            parse_revision_findings(&task.description)
                .into_iter()
                .map(|finding| (finding.id.clone(), finding))
                .collect()
        })
        .unwrap_or_default();
    Ok((coalesce_owed_by_finding_id(rows), titles))
}

/// One card item per finding id. Duplicate disposition rows (unique only on
/// `proposal_id`) keep the latest evidence; `record_per_item_answer` still
/// updates every linked row for that finding.
fn coalesce_owed_by_finding_id(rows: Vec<OwedRejection>) -> Vec<OwedRejection> {
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for row in rows {
        if let Some(&i) = index.get(&row.finding_id) {
            out[i] = row;
        } else {
            index.insert(row.finding_id.clone(), out.len());
            out.push(row);
        }
    }
    out
}

/// Whether `answer_type` is an engine-owned per-finding scope-disposition
/// decision whose answers map onto `pr_review_finding_dispositions` per finding.
pub(crate) fn is_per_item_scope_decision(answer_type: &OperatorAnswerType) -> bool {
    let OperatorAnswerType::PerItemChoice { choices, .. } = answer_type else {
        return false;
    };
    choices.len() == 2
        && choices.iter().any(|c| c == SCOPE_ACCEPT || c == MIXED_ACCEPT)
        && choices.iter().any(|c| c == SCOPE_FIX)
}

/// Whether `question` is the recognised confirm/overturn decision (either
/// per-finding `PerItemChoice` for scope dispositions or `MultipleChoice`)
/// whose answers [`record_answer`] / [`record_per_item_answer`] map back onto
/// `pr_review_finding_dispositions`.
pub(crate) fn is_confirmation_decision(question: &OperatorQuestion) -> bool {
    is_per_item_scope_decision(&question.answer_type)
        || [
            (CONFIRM_REJECTIONS, OVERTURN_REJECTIONS),
            (SCOPE_ACCEPT, SCOPE_FIX),
            (CONFIRM_SCOPE, REJECT_SCOPE),
            (MIXED_ACCEPT, SCOPE_FIX),
            (LEGACY_CONFIRM_SCOPE, LEGACY_REJECT_SCOPE),
            (CONFIRM_MIXED, REJECT_MIXED),
        ]
        .into_iter()
        .chain(LEGACY_CHOICES)
        .any(|pair| matches_choices(question, pair))
}

/// Whether every finding on the decision is a scope disposition, so the
/// background coordinator may take it before the owner does.
pub(crate) fn is_pure_scope_confirmation_decision(question: &OperatorQuestion) -> bool {
    match &question.answer_type {
        answer_type @ OperatorAnswerType::PerItemChoice { choices, .. } => {
            is_per_item_scope_decision(answer_type) && choices.iter().any(|c| c == SCOPE_ACCEPT)
        }
        answer_type => matches_answer_choices(answer_type, (LEGACY_CONFIRM_SCOPE, LEGACY_REJECT_SCOPE))
            || matches_answer_choices(answer_type, (CONFIRM_SCOPE, REJECT_SCOPE)),
    }
}

pub(crate) fn is_scope_confirmation_decision(question: &OperatorQuestion) -> bool {
    is_scope_answer_type(&question.answer_type)
}

pub(crate) fn is_scope_confirmation_view(view: &OperatorQuestionView) -> bool {
    is_scope_answer_type(&view.answer_type)
}

fn is_scope_answer_type(answer_type: &OperatorAnswerType) -> bool {
    is_per_item_scope_decision(answer_type)
        || [
            (CONFIRM_SCOPE, REJECT_SCOPE),
            (LEGACY_CONFIRM_SCOPE, LEGACY_REJECT_SCOPE),
            (CONFIRM_MIXED, REJECT_MIXED),
        ]
        .into_iter()
        .chain(LEGACY_CHOICES.into_iter().skip(1))
        .any(|pair| matches_answer_choices(answer_type, pair))
}

fn decision_choices(owed: &[OwedRejection]) -> (&'static str, &'static str) {
    if has_scope(owed) {
        if owed.iter().all(|row| is_scope_disposition(&row.disposition)) {
            (SCOPE_ACCEPT, SCOPE_FIX)
        } else {
            (MIXED_ACCEPT, SCOPE_FIX)
        }
    } else {
        (CONFIRM_REJECTIONS, OVERTURN_REJECTIONS)
    }
}

fn matches_choices(question: &OperatorQuestion, pair: (&str, &str)) -> bool {
    matches_answer_choices(&question.answer_type, pair)
}

fn matches_answer_choices(answer_type: &OperatorAnswerType, pair: (&str, &str)) -> bool {
    let OperatorAnswerType::MultipleChoice { choices, .. } = answer_type else {
        return false;
    };
    choices.len() == 2 && choices.iter().any(|c| c == pair.0) && choices.iter().any(|c| c == pair.1)
}

/// Owner-facing label for a stored confirmation choice. Legacy rows keep their
/// original strings; the board and Navigator show the current action phrases.
pub(crate) fn present_choice_label(label: &str) -> &str {
    for i in 0..LEGACY_CHOICES.len() {
        if label == LEGACY_CHOICES[i].0 {
            return CURRENT_CHOICES[i].0;
        }
        if label == LEGACY_CHOICES[i].1 {
            return CURRENT_CHOICES[i].1;
        }
    }
    label
}

fn present_choice_labels(answer_type: &mut OperatorAnswerType, text: &mut String, explanation: &mut String) {
    let OperatorAnswerType::MultipleChoice { choices, options } = answer_type else {
        return;
    };
    // Mixed labels are prefixes of the shorter scope labels. Replace the
    // longest stored phrase first so "scope dispositions and rejections"
    // maps as a whole instead of becoming "Leave it out of this PRs and
    // rejections".
    let mut replacements: Vec<(&str, &str)> = LEGACY_CHOICES
        .iter()
        .enumerate()
        .flat_map(|(i, (legacy_confirm, legacy_reject))| {
            [
                (*legacy_confirm, CURRENT_CHOICES[i].0),
                (*legacy_reject, CURRENT_CHOICES[i].1),
            ]
        })
        .collect();
    replacements.sort_by_key(|(legacy, _)| std::cmp::Reverse(legacy.len()));
    for (legacy, current) in replacements {
        *text = text.replace(legacy, current);
        *explanation = explanation.replace(legacy, current);
    }
    for choice in choices.iter_mut() {
        *choice = present_choice_label(choice).to_owned();
    }
    for option in options.iter_mut() {
        option.label = present_choice_label(&option.label).to_owned();
    }
}

/// Map a stored confirmation onto the current button labels and recommendation
/// wording without rewriting the durable row.
pub(crate) fn present_operator_question(question: &mut OperatorQuestion) {
    if !is_confirmation_decision(question) {
        return;
    }
    present_choice_labels(&mut question.answer_type, &mut question.text, &mut question.explanation);
}

/// Same mapping for the board/Navigator projection.
pub(crate) fn present_operator_question_view(view: &mut OperatorQuestionView) {
    let probe = OperatorQuestion {
        text: view.text.clone(),
        answer_type: view.answer_type.clone(),
        explanation: view.explanation.clone(),
    };
    if !is_confirmation_decision(&probe) {
        return;
    }
    present_choice_labels(&mut view.answer_type, &mut view.text, &mut view.explanation);
}

/// Accept either a stored legacy label or the current presented label as the
/// same confirmation answer.
pub(crate) fn canonicalize_confirmation_answer(view: &OperatorQuestionView, answer: OperatorAnswer) -> OperatorAnswer {
    let OperatorAnswer::MultipleChoice { value } = &answer else {
        return answer;
    };
    let probe = OperatorQuestion {
        text: view.text.clone(),
        answer_type: view.answer_type.clone(),
        explanation: view.explanation.clone(),
    };
    if !is_confirmation_decision(&probe) {
        return answer;
    }
    OperatorAnswer::MultipleChoice {
        value: present_choice_label(value).to_owned(),
    }
}

fn has_scope(owed: &[OwedRejection]) -> bool {
    owed.iter().any(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION)
}

fn is_scope_disposition(disposition: &str) -> bool {
    disposition == boss_protocol::SCOPE_DISPOSITION
}

fn matches_scope_confirmation(question: &OperatorQuestion, owed: &[OwedRejection]) -> bool {
    if let OperatorAnswerType::PerItemChoice { items, choices, .. } = &question.answer_type {
        return choices.len() == 2
            && choices.iter().any(|c| c == SCOPE_ACCEPT || c == MIXED_ACCEPT)
            && choices.iter().any(|c| c == SCOPE_FIX)
            && owed.iter().all(|r| items.iter().any(|item| item.id == r.finding_id));
    }
    matches_choices(question, (SCOPE_ACCEPT, SCOPE_FIX))
        || matches_choices(question, (MIXED_ACCEPT, SCOPE_FIX))
        || matches_choices(question, (CONFIRM_SCOPE, REJECT_SCOPE))
        || LEGACY_CHOICES
            .iter()
            .skip(1)
            .any(|pair| matches_choices(question, *pair))
        || matches_choices(question, (CONFIRM_MIXED, REJECT_MIXED))
}

fn non_empty_trimmed(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Condense a finding's body into a single concise summary line.
fn one_line_finding_summary(detail: &str) -> Option<String> {
    let collapsed = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let first_sentence = first_sentence_cut(trimmed);
    const MAX_CHARS: usize = 180;
    if first_sentence.chars().count() <= MAX_CHARS {
        return Some(first_sentence.to_owned());
    }
    let mut cut = String::new();
    for word in first_sentence.split_whitespace() {
        if !cut.is_empty() && cut.chars().count() + 1 + word.chars().count() + 1 > MAX_CHARS {
            break;
        }
        if !cut.is_empty() {
            cut.push(' ');
        }
        cut.push_str(word);
    }
    if cut.is_empty() {
        let prefix: String = first_sentence.chars().take(MAX_CHARS - 1).collect();
        Some(format!("{prefix}…"))
    } else {
        Some(format!("{cut}…"))
    }
}

/// Cut at `. ` only when it ends a sentence: skip `e.g.` / `i.e.` / `etc.`
/// at a word boundary and cuts whose following character is lowercase.
fn first_sentence_cut(text: &str) -> &str {
    const ABBREVIATIONS: &[&str] = &[
        "e.g.", "i.e.", "etc.", "vs.", "cf.", "mr.", "mrs.", "ms.", "dr.", "approx.",
    ];
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(". ") {
        let period = search_from + rel;
        let prefix = &text[..=period];
        let lower_prefix = prefix.to_ascii_lowercase();
        let is_abbrev = ABBREVIATIONS.iter().any(|abbrev| {
            lower_prefix
                .strip_suffix(abbrev)
                .is_some_and(|before| before.chars().next_back().is_none_or(|ch| !ch.is_alphanumeric()))
        });
        let next = text[period + 2..].chars().next();
        let follows_lowercase = next.is_some_and(|ch| ch.is_lowercase());
        if !is_abbrev && !follows_lowercase {
            return prefix;
        }
        search_from = period + 2;
    }
    text
}

/// Extract the first GitHub PR review-comment or issue-comment URL from
/// reviewer-authored `texts` that belongs to `subject_pr`.
fn extract_review_comment_url(texts: &[&str], subject_pr: Option<&str>) -> Option<String> {
    let subject_pr = subject_pr.filter(|url| !url.trim().is_empty())?;
    for text in texts {
        let mut cursor = *text;
        while let Some(pos) = cursor.find("https://github.com/") {
            let candidate = &cursor[pos..];
            let end = candidate
                .find(|ch: char| ch.is_whitespace() || matches!(ch, ')' | ']' | '>' | '"' | '\'' | ',' | ';'))
                .unwrap_or(candidate.len());
            let url = candidate[..end].trim_end_matches('.');
            if let Some((_, fragment)) = url.split_once('#')
                && url.contains("/pull/")
                && (fragment.starts_with("discussion_r")
                    || fragment.starts_with("pullrequestreview-")
                    || fragment.starts_with("issuecomment-"))
                && boss_github::pr_url::same_pr(url, subject_pr)
            {
                return Some(url.to_owned());
            }
            cursor = &candidate[end..];
        }
    }
    None
}

fn source_link_for_finding(
    reviewer_texts: &[&str],
    pr_url: Option<&str>,
    pr_number: Option<i64>,
) -> (Option<String>, Option<String>) {
    if let Some(url) = extract_review_comment_url(reviewer_texts, pr_url) {
        return (Some(url), Some("Review comment".to_owned()));
    }
    if let Some(url) = pr_url {
        let label = pr_number.map_or_else(|| "PR".to_owned(), |n| format!("PR #{n}"));
        return (Some(url.to_owned()), Some(label));
    }
    (None, None)
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn cites_separate_pr(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let has_pr_ref = text.contains("/pull/")
        || lower.contains("mono#")
        || text
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'#' && w[1].is_ascii_digit());
    let has_separate_wording = contains_any(
        &lower,
        &[
            "handled separately",
            "tracked in",
            "separate pr",
            "follow-up pr",
            "followup pr",
            "landed in",
            "already handled in",
        ],
    );
    has_pr_ref && has_separate_wording
}

fn requires_production_data(text: &str) -> bool {
    contains_any(
        text,
        &[
            "requires production data",
            "require production data",
            "needs production data",
            "need production data",
            "requires production database",
            "require production database",
            "needs production database",
            "need production database",
            "requires production db",
            "needs production db",
            "requires production snapshot",
            "needs production snapshot",
            "requires production calibration",
            "needs production calibration",
            "requires live production",
            "require live production",
            "needs live production",
            "need live production",
            "against the live production",
            "against live production",
            "against the production database",
            "against production database",
            "live production data",
            "live production database",
            "live production db",
            "live production metrics",
            "live production snapshot",
            "production data unavailable",
            "production database unavailable",
            "cannot reach production",
        ],
    )
}

fn requires_external_access(text: &str) -> bool {
    contains_any(
        text,
        &[
            "requires credentials",
            "require credentials",
            "needs credentials",
            "live credentials",
            "external credentials",
            "production credentials",
            "requires human",
            "requires operator",
            "manual operator",
            "cannot be run in this environment",
            "cannot run in sandbox",
            "sandbox prevents",
        ],
    )
}

fn contradicts_production_need(text: &str) -> bool {
    contains_any(
        text,
        &[
            "production data is not needed",
            "production data not needed",
            "production data is not required",
            "production data not required",
            "does not require production",
            "doesn't require production",
            "does not require live production",
            "doesn't require live production",
            "does not need production",
            "doesn't need production",
            "does not need live production",
            "doesn't need live production",
            "no production data",
            "no live production",
            "without production data",
            "without live production",
        ],
    )
}

fn contradicts_external_access_need(text: &str) -> bool {
    contains_any(
        text,
        &[
            "does not require credentials",
            "doesn't require credentials",
            "does not need credentials",
            "doesn't need credentials",
            "no credentials needed",
            "no credentials required",
            "without credentials",
            "without live credentials",
            "without external credentials",
            "does not require human",
            "doesn't require human",
            "does not require operator",
            "doesn't require operator",
            "can run in sandbox",
            "can be run in sandbox",
        ],
    )
}

fn looks_automatable(reviewer_text: &str) -> bool {
    contains_any(
        reviewer_text,
        &[
            "add a test",
            "missing test",
            "unit test",
            "integration test",
            "empty-input",
            "end-to-end test",
            "test coverage",
            "missing coverage",
        ],
    )
}

/// Per-finding recommendation grounded in reviewer- or engine-owned signals.
/// Worker evidence never sets `recommended_choice` by itself; at most it is
/// quoted as an attributed note. Negated or conflicting signals suppress a
/// directional recommendation rather than being resolved by branch order.
fn scope_finding_recommendation(
    finding: Option<&ParsedRevisionFinding>,
    evidence: &str,
) -> (String, Option<&'static str>) {
    let title = finding.map_or("", |f| f.title.as_str());
    let detail = finding.map_or("", |f| f.detail.as_str());
    let rationale = finding.and_then(|f| f.resolution_rationale.as_deref()).unwrap_or("");
    let reviewer = format!("{title}\n{detail}\n{rationale}").to_ascii_lowercase();
    let worker = evidence.to_ascii_lowercase();

    let reviewer_negates_production = contradicts_production_need(&reviewer);
    let worker_negates_production = contradicts_production_need(&worker);
    let reviewer_negates_external = contradicts_external_access_need(&reviewer);
    let worker_negates_external = contradicts_external_access_need(&worker);

    let reviewer_automatable = looks_automatable(&reviewer);
    let reviewer_production =
        requires_production_data(&reviewer) && !reviewer_negates_production && !worker_negates_production;
    let reviewer_external =
        requires_external_access(&reviewer) && !reviewer_negates_external && !worker_negates_external;
    let reviewer_blob = format!("{title}\n{detail}\n{rationale}");
    let reviewer_separate_pr = cites_separate_pr(&reviewer_blob);

    let wants_fix = reviewer_automatable;
    let wants_accept = reviewer_production || reviewer_external || reviewer_separate_pr;

    if wants_fix && wants_accept {
        return ("No recommendation.".into(), None);
    }
    if wants_fix {
        return ("Automatable in this PR.".into(), Some(SCOPE_FIX));
    }
    if reviewer_production {
        return (
            "Worker cannot do this: requires production data.".into(),
            Some(SCOPE_ACCEPT),
        );
    }
    if reviewer_external {
        return (
            "Worker cannot do this: requires external credentials or manual access.".into(),
            Some(SCOPE_ACCEPT),
        );
    }
    if reviewer_separate_pr {
        return (
            "Tracked in a separate PR cited by the finding.".into(),
            Some(SCOPE_ACCEPT),
        );
    }

    if requires_production_data(&worker) && !worker_negates_production {
        return ("Worker states this needs production data.".into(), None);
    }
    if requires_external_access(&worker) && !worker_negates_external {
        return (
            "Worker states this needs external credentials or manual access.".into(),
            None,
        );
    }
    if cites_separate_pr(evidence) {
        return ("Worker states this is tracked in a separate PR.".into(), None);
    }

    ("No recommendation.".into(), None)
}

fn resolve_question_subject(conn: &Connection, work_item_id: &str) -> Result<Option<OperatorQuestionSubject>> {
    let task = query_task(conn, work_item_id)?;
    let root_id = chain_helpers::chain_root(conn, work_item_id)?;
    let root_task = if root_id == work_item_id {
        None
    } else {
        query_task(conn, &root_id)?
    };
    let disposition_pr_url: Option<String> = conn
        .query_row(
            "SELECT pr_url FROM pr_review_finding_dispositions
             WHERE work_item_id = ?1 AND pr_url IS NOT NULL AND TRIM(pr_url) <> ''
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?;
    let verdict_pr_url: Option<String> = conn
        .query_row(
            "SELECT b.pr_url
             FROM pr_review_verdicts v
             JOIN pr_review_batches b ON b.id = v.batch_id
             WHERE v.revision_task_id = ?1 AND b.pr_url IS NOT NULL AND TRIM(b.pr_url) <> ''
             ORDER BY v.created_at DESC LIMIT 1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?;
    let pr_url = disposition_pr_url
        .or_else(|| root_task.as_ref().and_then(|t| t.pr_url.clone()))
        .or_else(|| task.as_ref().and_then(|t| t.pr_url.clone()))
        .or(verdict_pr_url)
        .and_then(|url| non_empty_trimmed(&url));
    let pr_number = pr_url
        .as_deref()
        .and_then(boss_github::pr_url::pr_number_from_url)
        .map(|n| n as i64);
    let work_item_name = task
        .as_ref()
        .and_then(|t| non_empty_trimmed(&t.name))
        .or_else(|| root_task.as_ref().and_then(|t| non_empty_trimmed(&t.name)));
    let subject = OperatorQuestionSubject {
        pr_number,
        pr_url,
        work_item_id: task.as_ref().map(|t| t.id.clone()),
        work_item_name,
    };
    Ok((subject != OperatorQuestionSubject::default()).then_some(subject))
}

fn build_scope_decision_question(
    owed: &[OwedRejection],
    titles: &HashMap<String, ParsedRevisionFinding>,
    subject: Option<OperatorQuestionSubject>,
) -> OperatorQuestion {
    let pr_url = subject.as_ref().and_then(|s| s.pr_url.as_deref());
    let pr_number = subject.as_ref().and_then(|s| s.pr_number);
    let rejection_count = owed.iter().filter(|r| !is_scope_disposition(&r.disposition)).count();
    let accept_choice = if rejection_count == 0 {
        SCOPE_ACCEPT
    } else {
        MIXED_ACCEPT
    };
    let items: Vec<OperatorChoiceItem> = owed
        .iter()
        .map(|r| {
            let finding = titles.get(&r.finding_id);
            let title = finding
                .and_then(|f| non_empty_trimmed(&f.title))
                .unwrap_or_else(|| r.finding_id.clone());
            let detail = finding.map_or("", |f| f.detail.as_str());
            let rationale = finding.and_then(|f| f.resolution_rationale.as_deref()).unwrap_or("");
            let is_scope = is_scope_disposition(&r.disposition);
            let raw_summary = one_line_finding_summary(detail);
            let summary = if rejection_count > 0 {
                let kind_prefix = if is_scope {
                    "Proposed deferral".to_owned()
                } else {
                    format!("Rejected ({})", r.disposition)
                };
                Some(match raw_summary {
                    Some(s) => format!("{kind_prefix}: {s}"),
                    None => format!("{kind_prefix}."),
                })
            } else {
                raw_summary
            };
            let file = finding.and_then(|f| non_empty_trimmed(&f.file));
            let evidence = non_empty_trimmed(&r.evidence);
            let (recommendation, recommended_choice) = if is_scope {
                let (rec, choice) = scope_finding_recommendation(finding, &r.evidence);
                let mapped = choice.map(|c| if c == SCOPE_ACCEPT { accept_choice } else { c });
                (rec, mapped)
            } else {
                ("No recommendation.".into(), None)
            };
            let (source_url, source_label) = source_link_for_finding(&[detail, rationale], pr_url, pr_number);
            let kind_detail = if is_scope {
                "Proposed as deferred scope.".to_owned()
            } else {
                format!("Rejected as {}.", r.disposition)
            };
            OperatorChoiceItem::builder()
                .id(r.finding_id.clone())
                .label(title)
                .severity(r.severity.clone())
                .maybe_summary(summary)
                .maybe_file(file)
                .detail(kind_detail)
                .maybe_evidence(evidence)
                .recommendation(recommendation)
                .maybe_recommended_choice(recommended_choice.map(str::to_owned))
                .maybe_source_url(source_url)
                .maybe_source_label(source_label)
                .build()
        })
        .collect();
    let work = decision_work(owed, titles);
    let pr = pr_label(
        subject
            .as_ref()
            .and_then(|s| s.pr_number)
            .and_then(|n| n.try_into().ok()),
    );
    let text = if rejection_count == 0 {
        format!("Ship {pr} without this work: {work}?")
    } else {
        format!("Proceed on {pr} without these changes: {work}?")
    };
    let explanation = if rejection_count == 0 {
        "The revision proposes leaving the listed review findings out of this PR. \
         Accepting a finding leaves it to a follow-up that starts once this PR merges; \
         requiring a fix archives that follow-up and resumes this revision with only those findings in scope."
            .to_owned()
    } else {
        "The revision proposes leaving some findings out of this PR and rejects others as wrongly raised. \
         Accepting a scope finding leaves it to a follow-up that starts once this PR merges. \
         Accepting a rejection confirms it. Requiring a fix resumes this revision with only those findings in scope."
            .to_owned()
    };
    OperatorQuestion {
        text,
        answer_type: OperatorAnswerType::PerItemChoice {
            items,
            choices: vec![accept_choice.to_owned(), SCOPE_FIX.to_owned()],
            bulk_labels: vec![SCOPE_BULK_ACCEPT_ALL.to_owned(), SCOPE_BULK_FIX_ALL.to_owned()],
            subject,
        },
        explanation,
    }
}

fn format_owed_list(owed: &[OwedRejection], titles: &HashMap<String, ParsedRevisionFinding>) -> String {
    owed.iter()
        .map(|r| {
            let finding = titles.get(&r.finding_id);
            let title = finding.map_or("", |f| f.title.as_str());
            let detail = finding.map_or("", |f| f.detail.as_str());
            format!(
                "- {} [{}] {title} ({}, round {})\n  Finding: {detail}\n  Evidence: {}",
                r.finding_id,
                r.severity,
                r.disposition,
                r.review_round,
                r.evidence.trim().replace('\n', " ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn decision_explanation(owed: &[OwedRejection], titles: &HashMap<String, ParsedRevisionFinding>) -> String {
    let list = format_owed_list(owed, titles);
    format!(
        "Context:\nThis revision rejected review findings as wrong, with evidence, and the repo owner \
         has to confirm that. The rejections are listed under Details.\n\
         {CONFIRM_REJECTIONS}: the rejections stand and the revision is finished without changing code for them.\n\
         {OVERTURN_REJECTIONS}: the revision is restarted and fixes those findings.\n\
         Recommendation:\n{DECISION_RECOMMENDATION}\n\
         Details:\n{list}"
    )
}

fn pr_label(pr_number: Option<u64>) -> String {
    pr_number.map(|n| format!("#{n}")).unwrap_or_else(|| "this PR".into())
}

/// Name the requested work within the decision headline limit.
fn decision_work(owed: &[OwedRejection], titles: &HashMap<String, ParsedRevisionFinding>) -> String {
    let work = owed
        .iter()
        .map(|row| {
            titles
                .get(&row.finding_id)
                .map_or("the requested change", |finding| finding.title.as_str())
        })
        .collect::<Vec<_>>()
        .join("; ");
    // Keep the headline within the question limit even for large batches.
    // The complete list remains available in the explanation.
    if work.chars().count() > 400 {
        format!(
            "{}… (full list under Details)",
            work.chars().take(400).collect::<String>()
        )
    } else {
        work
    }
}

fn build_decision_question(
    owed: &[OwedRejection],
    titles: &HashMap<String, ParsedRevisionFinding>,
    subject: Option<OperatorQuestionSubject>,
) -> OperatorQuestion {
    if has_scope(owed) {
        return build_scope_decision_question(owed, titles, subject);
    }
    let work = decision_work(owed, titles);
    let pr = pr_label(
        subject
            .as_ref()
            .and_then(|s| s.pr_number)
            .and_then(|n| n.try_into().ok()),
    );
    let text = format!("Leave {pr} as it is instead of making these changes: {work}?");
    OperatorQuestion {
        text,
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(CONFIRM_REJECTIONS),
            OperatorChoiceOption::resume(OVERTURN_REJECTIONS),
        ]),
        explanation: decision_explanation(owed, titles),
    }
}

/// Replace a worker-submitted scope-disposition confirmation question with the
/// canonical engine-owned structured `PerItemChoice` question so the card
/// always carries every finding's id, severity, title, summary, evidence,
/// source link, and per-finding recommendation.
pub(crate) fn resolve_stored_question(
    conn: &Connection,
    execution_id: &str,
    question: &OperatorQuestion,
) -> Result<OperatorQuestion> {
    let Some(execution) = query_execution(conn, execution_id)? else {
        return Ok(question.clone());
    };
    if execution.kind != ExecutionKind::RevisionImplementation {
        return Ok(question.clone());
    }
    let (owed, titles) = owed_rejections(conn, &execution.work_item_id)?;
    if has_scope(&owed) && matches_scope_confirmation(question, &owed) {
        let subject = resolve_question_subject(conn, &execution.work_item_id)?;
        return Ok(build_scope_decision_question(&owed, &titles, subject));
    }
    Ok(question.clone())
}

/// The refusal for a revision run that declares itself done or blocked without
/// the recognised confirm/overturn decision while the owner has a decision to
/// make, or `None` when nothing is owed (or when `outcome` is `Blocked` with
/// the recognised decision).
pub(crate) fn refuse_unconfirmed_finish(
    conn: &Connection,
    execution_id: &str,
    outcome: RunDoneOutcome,
    question: Option<&OperatorQuestion>,
) -> Result<Option<String>> {
    let Some(execution) = query_execution(conn, execution_id)? else {
        return Ok(None);
    };
    if execution.kind != ExecutionKind::RevisionImplementation {
        return Ok(None);
    }
    let (owed, titles) = owed_rejections(conn, &execution.work_item_id)?;
    if owed.is_empty() {
        if question.is_some_and(is_confirmation_decision) {
            return Ok(Some("No finding confirmation is owed. Recorded owner answers remain binding for this PR and finding; do not ask again. Complete the revision, or report the specific delivery gate failure instead.".into()));
        }
        return Ok(None);
    }
    let subject = resolve_question_subject(conn, &execution.work_item_id)?;
    let decision = resolve_scope_decision_question(
        conn,
        &execution.work_item_id,
        execution_id,
        &build_decision_question(&owed, &titles, subject),
    )?;
    let (confirm, reject) = if has_scope(&owed) {
        if owed.iter().all(|r| is_scope_disposition(&r.disposition)) {
            (SCOPE_ACCEPT, SCOPE_FIX)
        } else {
            (MIXED_ACCEPT, SCOPE_FIX)
        }
    } else {
        (CONFIRM_REJECTIONS, OVERTURN_REJECTIONS)
    };
    let matches_required = if has_scope(&owed) {
        question.is_some_and(|q| matches_scope_confirmation(q, &owed))
    } else {
        question.is_some_and(|q| matches_choices(&q.answer_type, (confirm, reject)))
    };
    if outcome == RunDoneOutcome::Blocked && matches_required {
        return Ok(None);
    }
    let explanation = decision.explanation.clone();
    let question_text = decision.text;
    let lead = match (outcome, question) {
        (RunDoneOutcome::Blocked, Some(_)) => {
            "the blocked question's choices do not match the required confirm/overturn decision \
             for rejected review findings (the exact choice labels are required so the owner's \
             answer is recorded). Submit the exact decision instead"
        }
        (RunDoneOutcome::Blocked, None) => {
            "you recorded finding dispositions that need the repo owner to confirm or reject them \
             (a scope disposition, a critical or high rejection, or a majority of findings rejected), so this run \
             cannot declare `blocked` without raising that decision"
        }
        _ => {
            "you recorded finding dispositions that need the repo owner to confirm or reject them \
             (a scope disposition, a critical or high rejection, or a majority of findings rejected), so this run \
             cannot finish yet. Declare it blocked with the decision instead"
        }
    };
    let followup_note = if has_scope(&owed) {
        "The engine has already filed the follow-up for each scope disposition; do not file another. \
         If one was filed before the disposition, cite its task id in --evidence, or add finding=\"<finding id>\" \
         to its [deferred-scope] marker.\n\n"
    } else {
        ""
    };
    Ok(Some(format!(
        "{lead} — write the explanation to a file first:\n\n\
         {explanation}\n\n\
         \"$BOSS_BIN\" propose done --outcome blocked --summary \"<what you finished>\" \
         --question {} \
         --answer-type multiple-choice --choices {} {} \
         --dispositions resume resume --explanation-file <that file>\n\n{followup_note}",
        boss_shell_quote::shell_quote(&question_text),
        boss_shell_quote::shell_quote(confirm),
        boss_shell_quote::shell_quote(reject)
    )))
}

/// After the worker's `blocked` declaration stored its question: when it is the
/// decision, link it to the rejections it covers.
pub(crate) fn link_question(
    tx: &Connection,
    execution_id: &str,
    question_id: &str,
    question: &OperatorQuestion,
) -> Result<()> {
    if !is_confirmation_decision(question) {
        return Ok(());
    }
    let Some(execution) = query_execution(tx, execution_id)? else {
        return Ok(());
    };
    tx.execute(
        &format!(
            "UPDATE pr_review_finding_dispositions SET confirmation_question_id = ?1, updated_at = ?3
             WHERE work_item_id = ?2 AND {OWED}"
        ),
        params![question_id, execution.work_item_id, now_string()],
    )?;
    super::finding_decision::enqueue(tx, question_id, question)?;
    Ok(())
}

/// True when this execution never started a run: no `started_at`, not currently
/// live, and no `work_runs` row. A `ready` duplicate abandoned by the
/// double-spawn guard is this shape; a live worker whose `started_at` was
/// never stamped is not, because its status is still live.
fn execution_never_started_a_run(conn: &Connection, execution: &WorkExecution) -> Result<bool> {
    if execution.started_at.is_some() || execution.status.is_live() {
        return Ok(false);
    }
    let has_run: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_runs WHERE execution_id = ?1)",
        [&execution.id],
        |row| row.get(0),
    )?;
    Ok(!has_run)
}

/// Build and insert the engine-owned confirm/overturn `OperatorQuestion` when
/// `execution_id` ends without having raised it (e.g. crash, reap, nudge
/// breaker) while rejections are still owed, and link it to every owed row.
///
/// Returns `Some(question)` when a parkable question was opened. Parks the
/// work item as `blocked: awaiting_operator_answer` through the status-audit
/// ledger. Returns `None` when another execution for the same work item is
/// still live, or when this execution never started a run, so a redundant
/// duplicate cannot park the revision under a worker that is still going.
pub(crate) fn raise_engine_decision_in_tx(
    tx: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question_worker: Option<&super::stuck_report::QuestionWorkerObservation>,
) -> Result<Option<OperatorQuestion>> {
    let Some(execution) = query_execution(tx, execution_id)? else {
        return Ok(None);
    };
    if execution.kind != ExecutionKind::RevisionImplementation {
        return Ok(None);
    }
    if query_live_execution_for_work_item(tx, &execution.work_item_id)?.is_some_and(|live| live.id != execution.id) {
        return Ok(None);
    }
    if execution_never_started_a_run(tx, &execution)? {
        return Ok(None);
    }
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pr_review_finding_dispositions d
         JOIN operator_questions q ON q.id = d.confirmation_question_id
         WHERE d.work_item_id = ?1 AND d.owner_answer IS NULL AND q.status IN ('open', 'pending_gatekeeper'))",
        [&execution.work_item_id],
        |row| row.get(0),
    )?;
    if pending {
        return Ok(None);
    }
    let (owed, titles) = owed_rejections(tx, &execution.work_item_id)?;
    if owed.is_empty() {
        return Ok(None);
    }
    let Some(task) = query_task(tx, &execution.work_item_id)? else {
        return Ok(None);
    };
    let recovering_scope =
        task.status == TaskStatus::InReview && owed.iter().any(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION);
    if task.deleted_at.is_some()
        || !(recovering_scope
            || matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
            || (task.status == TaskStatus::Blocked
                && matches!(
                    task.blocked_reason.as_deref(),
                    Some("awaiting_operator_answer" | boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
                )))
    {
        return Ok(None);
    }
    // Dispositions recorded without a follow-up get one before the card
    // describes what is tracked. This path hands no events to its callers.
    ensure_scope_followups_in_tx(tx, None, &execution.work_item_id)?;
    let subject = resolve_question_subject(tx, &execution.work_item_id)?;
    let question = resolve_scope_decision_question(
        tx,
        &execution.work_item_id,
        execution_id,
        &build_decision_question(&owed, &titles, subject),
    )?;
    let effective_proposal_id = if recovering_scope {
        RECOVERED_REVIEW_PROPOSAL
    } else {
        proposal_id
    };
    let bg_active: bool = !recovering_scope
        && is_pure_scope_confirmation_decision(&question)
        && tx.query_row(
            "SELECT COALESCE((SELECT value FROM metadata WHERE key = ?1), 'false') = 'true'",
            [crate::bg_coordinator::AVAILABLE],
            |row| row.get(0),
        )?;
    // A historical completed revision must park before insertion: the
    // ordinary question writer deliberately refuses in-review items.
    if recovering_scope {
        crate::task_status_audit::execute(
            tx,
            "finding_confirmation",
            "engine",
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer',
             autostart = 0, last_status_actor = 'engine', blocked_detail = ?3, updated_at = ?2 WHERE id = ?1",
            params![execution.work_item_id, now_string(), question.text],
        )?;
    }
    // Withdraw any stale open question on this item so the one-open-per-item
    // index never blocks raising the required confirmation decision.
    super::pr_flow::withdraw_questions(tx, &execution.work_item_id, "superseded_by_finding_confirmation")?;
    let mut preserved = Vec::new();
    let (question_id, blocked_reason) = if bg_active {
        let mut pending_events = PendingEvents::new();
        let payload_json = serde_json::json!({
            "outcome": "blocked",
            "summary": "Engine raised scope-disposition decision",
            "question": &question,
        })
        .to_string();
        match crate::gatekeeper::ingress_operator_question_in_tx(
            tx,
            execution_id,
            effective_proposal_id,
            &question,
            &payload_json,
            question_worker,
            &mut crate::gatekeeper::GatekeeperTxSinks {
                pending: &mut pending_events,
                preserved_attentions: &mut preserved,
            },
        )? {
            crate::gatekeeper::GatekeeperIngressOutcome::Queued {
                operator_question_id: Some(qid),
                ..
            } => (qid, boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER),
            crate::gatekeeper::GatekeeperIngressOutcome::Passthrough {
                operator_question_id: Some(qid),
                ..
            } => (qid, "awaiting_operator_answer"),
            _ => return Ok(None),
        }
    } else {
        let super::pr_flow::QuestionInsertOutcome::Opened(qid) = super::pr_flow::insert_question_with_liveness(
            tx,
            execution_id,
            effective_proposal_id,
            &question,
            question_worker,
            None,
            &mut preserved,
        )?
        else {
            return Ok(None);
        };
        (qid, "awaiting_operator_answer")
    };
    debug_assert!(
        preserved.is_empty(),
        "withdraw_questions already cleared pending_gatekeeper rows for this item"
    );
    tx.execute(
        &format!(
            "UPDATE pr_review_finding_dispositions SET confirmation_question_id = ?1, updated_at = ?3
             WHERE work_item_id = ?2 AND {OWED}"
        ),
        params![question_id, execution.work_item_id, now_string()],
    )?;
    super::finding_decision::enqueue(tx, &question_id, &question)?;
    crate::task_status_audit::execute(
        tx,
        "finding_confirmation",
        "engine",
        "UPDATE tasks
         SET status = 'blocked', blocked_reason = ?4,
             blocked_detail = ?2, autostart = 0, last_status_actor = 'engine', updated_at = ?3
         WHERE id = ?1 AND deleted_at IS NULL AND status IN ('active', 'todo', 'in_review')",
        params![
            execution.work_item_id,
            question.text.as_str(),
            now_string(),
            blocked_reason
        ],
    )?;
    Ok(Some(question))
}

/// Whether the choice accepts all dispositions covered by the decision.
pub(crate) fn is_confirm_answer(choice: &str) -> bool {
    matches!(
        choice,
        SCOPE_ACCEPT | MIXED_ACCEPT | LEGACY_CONFIRM_SCOPE | CONFIRM_SCOPE | CONFIRM_REJECTIONS | CONFIRM_MIXED
    ) || LEGACY_CHOICES.iter().any(|pair| pair.0 == choice)
}

/// Whether the choice confirms a scope-disposition decision.
pub(crate) fn is_scope_confirm_answer(choice: &str) -> bool {
    matches!(
        choice,
        SCOPE_ACCEPT | MIXED_ACCEPT | LEGACY_CONFIRM_SCOPE | CONFIRM_MIXED
    )
}

/// Whether the choice rejects/overturns a scope-disposition decision.
pub(crate) fn is_scope_reject_answer(choice: &str) -> bool {
    matches!(choice, SCOPE_FIX | LEGACY_REJECT_SCOPE | REJECT_MIXED)
}

/// Store the owner's answer on every disposition the decision covers.
pub(crate) fn record_answer(tx: &Connection, question_id: &str, choice: &str, now: &str) -> Result<()> {
    let answer = match choice {
        CONFIRM_REJECTIONS | SCOPE_ACCEPT | MIXED_ACCEPT | LEGACY_CONFIRM_SCOPE | CONFIRM_SCOPE | CONFIRM_MIXED => {
            ANSWER_CONFIRMED
        }
        OVERTURN_REJECTIONS | SCOPE_FIX | LEGACY_REJECT_SCOPE | REJECT_SCOPE | REJECT_MIXED => ANSWER_OVERTURNED,
        _ if LEGACY_CHOICES.iter().any(|pair| pair.0 == choice) => ANSWER_CONFIRMED,
        _ if LEGACY_CHOICES.iter().any(|pair| pair.1 == choice) => ANSWER_OVERTURNED,
        _ => return Ok(()),
    };
    tx.execute(
        "UPDATE pr_review_finding_dispositions
         SET owner_answer = ?2, owner_answered_at = ?3, updated_at = ?3
         WHERE confirmation_question_id = ?1 AND owner_answer IS NULL",
        params![question_id, answer, now],
    )?;
    Ok(())
}

/// Store the owner's per-finding answers on `pr_review_finding_dispositions`.
pub(crate) fn record_per_item_answer(
    tx: &Connection,
    question_id: &str,
    choices: &BTreeMap<String, String>,
    now: &str,
) -> Result<()> {
    for (finding_id, choice) in choices {
        let answer = match choice.as_str() {
            SCOPE_ACCEPT | MIXED_ACCEPT | LEGACY_CONFIRM_SCOPE => ANSWER_CONFIRMED,
            SCOPE_FIX | LEGACY_REJECT_SCOPE => ANSWER_OVERTURNED,
            _ => continue,
        };
        tx.execute(
            "UPDATE pr_review_finding_dispositions
             SET owner_answer = ?2, owner_answered_at = ?3, updated_at = ?3
             WHERE confirmation_question_id = ?1 AND finding_id = ?4 AND owner_answer IS NULL",
            params![question_id, answer, now, finding_id],
        )?;
    }
    Ok(())
}

fn dispositions_for_question(tx: &Connection, question_id: &str) -> Result<HashMap<String, String>> {
    let mut stmt = tx.prepare(
        "SELECT finding_id, disposition FROM pr_review_finding_dispositions
         WHERE confirmation_question_id = ?1
         ORDER BY created_at, id",
    )?;
    let mut map = HashMap::new();
    for row in stmt.query_map([question_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (finding_id, disposition) = row?;
        map.insert(finding_id, disposition);
    }
    Ok(map)
}

/// Outcome of applying a per-finding scope-disposition answer to a revision task.
pub(crate) struct PerItemScopeAnswerOutcome {
    pub minted_execution: bool,
    pub dispatch_work_item_id: Option<String>,
    pub touched_work_item_ids: Vec<String>,
}

/// Inputs for [`apply_per_item_answer_in_tx`].
#[derive(bon::Builder)]
pub(crate) struct PerItemScopeAnswerInput<'a> {
    pub db: &'a WorkDb,
    pub task: &'a Task,
    pub question: &'a OperatorQuestionView,
    pub proposal_id: &'a str,
    pub selected: &'a BTreeMap<String, String>,
    pub timestamp: &'a str,
    pub options: crate::prerequisite_question::RestartOptions<'a>,
    pub attribution: crate::task_status_audit::WriteAttribution<'a>,
}

/// Apply a per-finding scope-disposition answer inside the answer transaction:
/// - Accepted findings are left to their gated follow-up work item (filed here
///   if none exists yet), with a `[deferred-scope]` audit line carrying the
///   worker's evidence.
/// - If any finding was rejected (`Fix in this PR`), resumes the revision with
///   **only the rejected findings in scope** in the recorded answer block.
/// - If all findings were accepted: restores a recovered `in_review` revision to
///   `in_review`, or resumes a running revision with all deferrals recorded.
pub(crate) fn apply_per_item_answer_in_tx(
    pending: &mut crate::event_publish::PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    input: PerItemScopeAnswerInput<'_>,
) -> Result<PerItemScopeAnswerOutcome> {
    let PerItemScopeAnswerInput {
        db,
        task,
        question,
        proposal_id,
        selected,
        timestamp,
        options,
        attribution,
    } = input;
    let OperatorAnswerType::PerItemChoice { items, .. } = &question.answer_type else {
        anyhow::bail!("apply_per_item_answer_in_tx called for non-per-item question");
    };
    let dispositions = dispositions_for_question(tx, &question.id)?;
    let is_scope_item = |item: &OperatorChoiceItem| {
        dispositions
            .get(&item.id)
            .map(String::as_str)
            .is_some_and(is_scope_disposition)
    };
    let mut accepted_scope: Vec<&OperatorChoiceItem> = Vec::new();
    let mut rejected: Vec<&OperatorChoiceItem> = Vec::new();
    for item in items {
        match selected.get(&item.id).map(String::as_str) {
            Some(SCOPE_ACCEPT | MIXED_ACCEPT | LEGACY_CONFIRM_SCOPE) => {
                if is_scope_item(item) {
                    accepted_scope.push(item);
                }
            }
            Some(SCOPE_FIX | LEGACY_REJECT_SCOPE) => rejected.push(item),
            _ => {}
        }
    }

    let retained: HashSet<_> = accepted_scope
        .iter()
        .flat_map(|item| {
            item.scope_deferral
                .iter()
                .flat_map(|status| status.records.iter().map(|r| r.id.as_str()))
        })
        .collect();
    let mut archived_ids = HashSet::new();
    for item in &rejected {
        if let Some(status) = &item.scope_deferral {
            for record in &status.records {
                if retained.contains(record.id.as_str()) || !archived_ids.insert(record.id.clone()) {
                    continue;
                }
                db.update_task_in_tx(
                    tx,
                    pending,
                    &record.id,
                    boss_protocol::WorkItemPatch::builder()
                        .status("archived")
                        .archived_reason(format!(
                            "Scope decision requires fixing finding {} in the originating PR.",
                            item.id
                        ))
                        .build(),
                    attribution,
                )?;
            }
        }
    }
    let epoch = options
        .now
        .parse::<i64>()
        .unwrap_or_else(|_| boss_engine_utils::epoch_time::now_epoch_secs());
    let mut audit_lines = Vec::new();
    for item in &accepted_scope {
        let evidence_raw = match item.evidence.clone() {
            Some(evidence) => evidence,
            None => tx
                .query_row(
                    "SELECT evidence FROM pr_review_finding_dispositions
                     WHERE confirmation_question_id = ?1 AND finding_id = ?2
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    params![&question.id, &item.id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_else(|| "Accepted as deferred scope by the repo owner.".to_owned()),
        };
        let severity = item.severity.as_deref().unwrap_or("review");
        let tracked = item
            .scope_deferral
            .as_ref()
            .is_some_and(|status| !status.records.is_empty());
        if !tracked {
            ensure_scope_followup_in_tx(
                tx,
                Some(&mut *pending),
                ScopeFollowup::builder()
                    .work_item_id(&task.id)
                    .finding_id(&item.id)
                    .severity(severity)
                    .title(&item.label)
                    .context(item.summary.as_deref().unwrap_or_default())
                    .evidence(&evidence_raw)
                    .build(),
            )?;
        }
        audit_lines.push(crate::deferred_scope::render_audit_line(
            epoch,
            &crate::deferred_scope::DeferredScopeItem {
                marker_line: crate::deferred_scope::finding_marker_line(
                    &format!("{} [{severity}] {}", item.id, item.label),
                    &evidence_raw,
                    &item.id,
                ),
                parse_warning: None,
            },
        ));
    }

    let mut block = format!(
        "\n\n---\n\n## Recorded answer ({timestamp})\n\n\
         - **Question:** {}\n\
         - **Asked by run:** `{}`\n\n\
         ### Per-finding decisions\n\n",
        question.text, question.execution_id
    );
    for item in items {
        let choice = selected.get(&item.id).map(String::as_str).unwrap_or("");
        let severity = item.severity.as_deref().unwrap_or("review");
        block.push_str(&format!("- **{} [{}] {}:** {choice}\n", item.id, severity, item.label));
    }
    if !rejected.is_empty() {
        block.push_str("\n### Required to fix in this PR (in scope)\n\n");
        for item in &rejected {
            let severity = item.severity.as_deref().unwrap_or("review");
            let summary_suffix = item.summary.as_deref().map(|s| format!(" — {s}")).unwrap_or_default();
            block.push_str(&format!(
                "- **{} [{}] {}**{summary_suffix}\n",
                item.id, severity, item.label
            ));
        }
        if !accepted_scope.is_empty() {
            block.push_str("\n### Accepted as deferred scope (out of scope — do not fix)\n\n");
            for item in &accepted_scope {
                let severity = item.severity.as_deref().unwrap_or("review");
                let ev = item.evidence.as_deref().unwrap_or("");
                block.push_str(&format!(
                    "- **{} [{}] {}** (left to a follow-up that starts once this PR merges; evidence: {ev})\n",
                    item.id, severity, item.label
                ));
            }
        }
        block.push_str(
            "\nFix ONLY the findings listed under **Required to fix in this PR (in scope)** above. \
             Do not re-propose a disposition for rejected findings, and do not modify code for findings \
             accepted as deferred scope.\n",
        );
    } else if items.iter().any(|item| !is_scope_item(item)) {
        if !accepted_scope.is_empty() {
            let ids = accepted_scope
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            block.push_str(&format!(
                "\nAccepted scope findings ({ids}) were recorded as deferred scope with their evidence. \
                 Do not modify code for them or re-ask about them.\n"
            ));
        }
        block.push_str("\nAccepted rejections are confirmed as wrongly raised; do not fix them.\n");
    } else {
        block.push_str(
            "\nAll listed scope dispositions were accepted by the repo owner and recorded as deferred scope \
             with their evidence. Do not modify code for them or re-ask about them.\n",
        );
    }
    for line in &audit_lines {
        block.push_str(line);
    }
    if !audit_lines.is_empty() {
        block.push('\n');
    }

    if rejected.is_empty() && proposal_id == RECOVERED_REVIEW_PROPOSAL {
        crate::task_status_audit::execute(
            tx,
            "finding_confirmation",
            attribution.actor,
            "UPDATE tasks SET status = 'in_review', blocked_reason = NULL, blocked_detail = NULL,
             description = description || ?2, updated_at = ?3, last_status_actor = ?4 WHERE id = ?1",
            params![task.id, block, options.now, attribution.actor],
        )?;
        cascade_dependents_after_prereq_status_change(pending, tx, &task.id, "in_review", options.now)?;
        stage_task_board_change(pending, tx, &task.id)?;
        let root = chain_helpers::chain_root(tx, &task.id)?;
        stage_task_board_change(pending, tx, &root)?;
        return Ok(PerItemScopeAnswerOutcome {
            minted_execution: false,
            dispatch_work_item_id: None,
            touched_work_item_ids: vec![task.id.clone()],
        });
    }

    let restart = crate::pr_flow::restart_after_answer_from(pending, tx, task, question, &block, options, attribution)?;
    Ok(PerItemScopeAnswerOutcome {
        minted_execution: restart.minted,
        dispatch_work_item_id: restart.dispatch_work_item_id,
        touched_work_item_ids: Vec::new(),
    })
}

fn chain_task_ids(conn: &Connection, work_item_id: &str) -> Result<(String, Vec<String>)> {
    let root_id = crate::chain_helpers::chain_root(conn, work_item_id)?;
    let mut ids = vec![root_id.clone()];
    ids.extend(crate::chain_helpers::collect_chain_revision_ids_including_deleted(
        conn, &root_id,
    )?);
    if !ids.iter().any(|existing| existing == work_item_id) {
        ids.push(work_item_id.to_owned());
    }
    Ok((root_id, ids))
}

/// Whether free-form text claims that deferred/remaining scope is tracked in a
/// deferral proposal, attention item, or follow-up task. Negated clauses (for
/// example `"no follow-up is filed"` or `"nothing will be filed"`) do not count
/// as tracking claims.
pub(crate) fn claims_deferral_tracked(text: &str) -> bool {
    text.split(['\n', '.', ';', '!', '?'])
        .any(clause_claims_deferral_tracked)
}

fn clause_claims_deferral_tracked(clause: &str) -> bool {
    let lower = clause.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let negated = [
        "no follow-up",
        "no followup",
        "no deferred-scope",
        "no deferred_scope",
        "no deferred scope",
        "no deferral",
        "not filed",
        "never filed",
        "wasn't filed",
        "was not filed",
        "is not filed",
        "isn't filed",
        "not tracked",
        "untracked",
        "nothing will be filed",
        "nothing was filed",
        "nothing is filed",
        "without a follow-up",
        "without a followup",
        "without filing",
        "does not track deferred scope",
        "doesn't track deferred scope",
    ]
    .iter()
    .any(|neg| lower.contains(neg));
    if negated {
        return false;
    }
    if [
        "deferred-scope",
        "deferred_scope",
        "deferred scope",
        "followup-task",
        "followup_task",
        "follow-up task",
        "followup task",
        "follow-up proposal",
        "followup proposal",
        "follow-up attention",
        "followup attention",
        "tracked separately",
        "tracked in a separate",
        "tracked by a",
        "filed separately",
        "filed to track",
        "recorded to track",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }
    let mentions_followup = lower.contains("follow-up") || lower.contains("followup");
    let mentions_filed = [
        "filed",
        "tracked",
        "recorded",
        "created",
        "opened",
        "submitted",
        "queued",
        "proposed",
        "logged",
        "captured",
    ]
    .iter()
    .any(|verb| lower.contains(verb));
    if mentions_followup && mentions_filed {
        return true;
    }
    let mentions_deferral = lower.contains("deferral") || lower.contains("deferred") || lower.contains("remaining");
    let mentions_record = ["tracked", "filed", "proposal", "attention"]
        .iter()
        .any(|noun| lower.contains(noun));
    mentions_deferral && mentions_record
}

fn followup_status_label(task: &Task) -> String {
    if task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("dependency") {
        if task.autostart {
            "gated on PR merge, autostart on".into()
        } else {
            "gated on PR merge".into()
        }
    } else if task.status == TaskStatus::Todo && task.autostart {
        "ready, autostart on".into()
    } else {
        task.status.as_str().to_owned()
    }
}

fn push_task_record(records: &mut Vec<ScopeDeferralRecord>, seen_ids: &mut HashSet<String>, task: &Task) {
    if task.deleted_at.is_some() || task.status == TaskStatus::Archived {
        return;
    }
    if !seen_ids.insert(task.id.clone()) {
        return;
    }
    let reason = crate::deferred_scope::detect_deferred_scope_items(&task.description)
        .into_iter()
        .next()
        .and_then(|item| crate::deferred_scope::summary_and_reason(&item.marker_line).1);
    records.push(
        ScopeDeferralRecord::builder()
            .id(&task.id)
            .work_item_id(&task.id)
            .summary(&task.name)
            .maybe_display_id(task.short_id.map(|n| format!("T{n}")))
            .status(followup_status_label(task))
            .maybe_pr_url(task.pr_url.clone())
            .maybe_reason(reason)
            .build(),
    );
}

/// Every engine-created deferred-scope follow-up on the chain rooted at `root`.
fn chain_followups(conn: &Connection, root: &str) -> Result<Vec<Task>> {
    let mut stmt =
        conn.prepare("SELECT id FROM tasks WHERE created_via LIKE ?1 AND deleted_at IS NULL ORDER BY created_at, id")?;
    let ids = stmt
        .query_map([format!("{CREATED_VIA_DEFERRED_SCOPE_PREFIX}{root}:%")], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut tasks = Vec::new();
    for id in ids {
        tasks.extend(query_task(conn, &id)?);
    }
    Ok(tasks)
}

/// The follow-ups that belong to `finding_id`: those whose marker names the
/// finding and were declared by this work item, and those the disposition
/// evidence cites by task id (from any run on the chain). Wording is never
/// compared.
fn linked_followups(conn: &Connection, work_item_id: &str, finding_id: &str, evidence: &str) -> Result<Vec<Task>> {
    let (root, _) = chain_task_ids(conn, work_item_id)?;
    let own = format!("{CREATED_VIA_DEFERRED_SCOPE_PREFIX}{root}:{work_item_id}:");
    let cited: HashSet<&str> = evidence
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .collect();
    let mut tasks = chain_followups(conn, &root)?;
    tasks.retain(|task| {
        cited.contains(task.id.as_str())
            || (task.created_via.starts_with(&own)
                && crate::deferred_scope::marker_finding_id(&task.description).as_deref() == Some(finding_id))
    });
    Ok(tasks)
}

/// Whether `task` is still scheduled to do the deferred work.
fn is_scheduled_followup(task: &Task) -> bool {
    !matches!(task.status, TaskStatus::Archived | TaskStatus::Done) && task.pr_url.is_none() && task.autostart
}

#[derive(bon::Builder)]
struct ScopeFollowup<'a> {
    work_item_id: &'a str,
    finding_id: &'a str,
    severity: &'a str,
    title: &'a str,
    /// What the finding asks for, so the follow-up can be worked on its own.
    context: &'a str,
    evidence: &'a str,
}

/// File the gated, autostarting follow-up for one deferred finding unless one
/// is already linked to it.
fn ensure_scope_followup_in_tx(
    conn: &Connection,
    pending: Option<&mut PendingEvents>,
    followup: ScopeFollowup<'_>,
) -> Result<()> {
    let ScopeFollowup {
        work_item_id,
        finding_id,
        severity,
        title,
        context,
        evidence,
    } = followup;
    if !linked_followups(conn, work_item_id, finding_id, evidence)?.is_empty() {
        return Ok(());
    }
    let disposed_by: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT d.id, p.execution_id FROM pr_review_finding_dispositions d
             LEFT JOIN worker_proposals p ON p.id = d.proposal_id
             WHERE d.work_item_id = ?1 AND d.finding_id = ?2 AND d.disposition = ?3
             ORDER BY d.created_at DESC, d.id DESC LIMIT 1",
            params![work_item_id, finding_id, boss_protocol::SCOPE_DISPOSITION],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((disposition_id, execution_id)) = disposed_by else {
        return Ok(());
    };
    let execution_id = match execution_id {
        Some(id) => Some(id),
        None => conn
            .query_row(
                "SELECT id FROM work_executions WHERE work_item_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
                [work_item_id],
                |row| row.get(0),
            )
            .optional()?,
    };
    let Some(execution_id) = execution_id else {
        return Ok(());
    };
    let marker =
        crate::deferred_scope::finding_marker_line(&format!("{finding_id} [{severity}] {title}"), evidence, finding_id);
    let task = crate::deferred_scope::create_followup_in_tx(conn, pending, &execution_id, &disposition_id, &marker)?;
    if !context.trim().is_empty() {
        conn.execute(
            "UPDATE tasks SET description = description || ?2 WHERE id = ?1",
            params![task.id, format!("\n\n**Review finding:** {}", context.trim())],
        )?;
    }
    Ok(())
}

/// File follow-ups for every scope disposition on `work_item_id` still waiting
/// for a decision, so the deferred work is tracked even if nobody answers.
pub(crate) fn ensure_scope_followups_in_tx(
    conn: &Connection,
    mut pending: Option<&mut PendingEvents>,
    work_item_id: &str,
) -> Result<()> {
    let (owed, titles) = owed_rejections(conn, work_item_id)?;
    for row in coalesce_owed_by_finding_id(owed) {
        if !is_scope_disposition(&row.disposition) {
            continue;
        }
        let finding = titles.get(&row.finding_id);
        let context = finding.map_or_else(String::new, |f| format!("{} — {}", f.file, f.detail));
        ensure_scope_followup_in_tx(
            conn,
            pending.as_deref_mut(),
            ScopeFollowup::builder()
                .work_item_id(work_item_id)
                .finding_id(&row.finding_id)
                .severity(&row.severity)
                .title(finding.map_or(row.finding_id.as_str(), |f| f.title.as_str()))
                .context(&context)
                .evidence(&row.evidence)
                .build(),
        )?;
    }
    Ok(())
}

/// Scheduled follow-ups linked to each still-undecided scope finding, whether a
/// staged `followup-task` batch exists, and the findings nothing tracks.
fn resolve_scope_deferral_records(
    conn: &Connection,
    work_item_id: &str,
    finding_id: Option<&str>,
) -> Result<(Vec<ScopeDeferralRecord>, bool, Vec<String>)> {
    let (owed, _) = owed_rejections(conn, work_item_id)?;
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut untracked = Vec::new();
    for finding in owed
        .iter()
        .filter(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION && finding_id.is_none_or(|id| r.finding_id == id))
    {
        let mut covered = false;
        for task in linked_followups(conn, work_item_id, &finding.finding_id, &finding.evidence)? {
            if is_scheduled_followup(&task) {
                covered = true;
                push_task_record(&mut records, &mut seen, &task);
            }
        }
        if !covered && !untracked.contains(&finding.finding_id) {
            untracked.push(finding.finding_id.clone());
        }
    }
    let staged: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM attention_groups WHERE kind = 'followup' AND source_task_id = ?1 AND state IN ('open', 'partially_answered'))", [work_item_id], |row| row.get(0))?;
    Ok((records, staged, untracked))
}

fn clean_origin_brief(raw_description: &str) -> &str {
    let mut end = raw_description.len();
    for marker in ["\n[deferred-scope]", "\n[engine-reconcile]", "\n## Recorded answer"] {
        if let Some(pos) = raw_description.find(marker) {
            end = end.min(pos);
        }
    }
    raw_description[..end].trim()
}

fn explicit_brief_requirement_in_finding(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let negated = [
        "not in the brief",
        "not required by the brief",
        "not required by the original brief",
        "outside the brief",
        "beyond the brief",
        "brief does not",
        "brief did not",
        "brief doesn't",
        "brief didn't",
    ]
    .iter()
    .any(|neg| lower.contains(neg));
    if negated {
        return false;
    }
    [
        "missing brief deliverable",
        "brief conformance",
        "brief-conformance",
        "original brief required",
        "originating brief required",
        "chain-root brief required",
        "work-item brief required",
        "task brief required",
        "the brief required",
        "brief explicitly required",
        "brief requires",
        "brief explicitly requires",
        "the work-item brief names",
        "the brief names",
        "brief asks for",
        "brief asked for",
        "brief specifies",
        "brief specified",
        "required by the brief",
        "required by the original brief",
        "required by the task brief",
        "required by the work-item brief",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn finding_matches_origin_brief(finding: &boss_pr_review::ParsedRevisionFinding, origin_brief: &str) -> bool {
    let combined = format!(
        "{}\n{}\n{}",
        finding.title,
        finding.detail,
        finding.resolution_rationale.as_deref().unwrap_or_default()
    );
    if explicit_brief_requirement_in_finding(&combined) {
        return true;
    }
    if origin_brief.is_empty() {
        return false;
    }
    let brief_lower = origin_brief.to_ascii_lowercase();

    // Backticked identifier in the finding title (not a file path) appearing in the brief.
    let mut rest = finding.title.as_str();
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        let symbol = after[..end].trim();
        if symbol.len() >= 4
            && !symbol.contains('/')
            && !symbol.ends_with(".rs")
            && !symbol.ends_with(".swift")
            && brief_lower.contains(&symbol.to_ascii_lowercase())
        {
            return true;
        }
        rest = &after[end + 1..];
    }

    // Keep every word in order: scattered generic words in a long brief do
    // not establish that the brief requested this deliverable.
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .filter(|word| !word.is_empty())
            .map(str::to_ascii_lowercase)
            .collect()
    };
    let brief_words = words(origin_brief);
    words(&finding.title)
        .windows(3)
        .any(|phrase| brief_words.windows(3).any(|brief| brief == phrase))
}

fn detect_required_by_original_brief(
    conn: &Connection,
    work_item_id: &str,
    owed: &[OwedRejection],
    titles: &HashMap<String, boss_pr_review::ParsedRevisionFinding>,
) -> Result<bool> {
    let (root_id, _) = chain_task_ids(conn, work_item_id)?;
    let origin_brief = query_task(conn, &root_id)?
        .filter(|t| t.kind != boss_protocol::TaskKind::Revision)
        .map(|t| clean_origin_brief(&t.description).to_owned())
        .unwrap_or_default();

    for row in owed
        .iter()
        .filter(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION)
    {
        if explicit_brief_requirement_in_finding(&row.evidence) {
            return Ok(true);
        }
        if let Some(finding) = titles.get(&row.finding_id)
            && finding_matches_origin_brief(finding, &origin_brief)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_chain_prose_claim_sources(conn: &Connection, chain_ids: &[String]) -> Result<String> {
    let chain_json = serde_json::to_string(chain_ids)?;
    let mut out = String::new();
    let mut pr_stmt = conn.prepare(
        "SELECT pr_body_before FROM work_executions
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND pr_body_before IS NOT NULL AND pr_body_before != ''",
    )?;
    for body in pr_stmt.query_map([&chain_json], |row| row.get::<_, String>(0))? {
        out.push('\n');
        out.push_str(&body?);
    }
    let mut prop_stmt = conn.prepare(
        "SELECT payload_json FROM worker_proposals
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND kind = 'run_done' AND state = 'applied'",
    )?;
    for raw in prop_stmt.query_map([&chain_json], |row| row.get::<_, String>(0))? {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw?)
            && let Some(summary) = val.get("summary").and_then(|s| s.as_str())
        {
            out.push('\n');
            out.push_str(summary);
        }
    }
    Ok(out)
}

fn build_gives_up_summary(
    owed: &[OwedRejection],
    titles: &HashMap<String, boss_pr_review::ParsedRevisionFinding>,
) -> String {
    let items: Vec<String> = owed
        .iter()
        .filter(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION)
        .map(|r| {
            let title = titles
                .get(&r.finding_id)
                .map(|f| f.title.trim())
                .filter(|t| !t.is_empty());
            match title {
                Some(t) => format!("{} ({}) — {t}", r.finding_id, r.severity),
                None => format!("{} ({})", r.finding_id, r.severity),
            }
        })
        .collect();
    if items.is_empty() {
        String::new()
    } else {
        format!("Confirm leaves out of this PR: {}.", items.join("; "))
    }
}

fn format_record_list(records: &[ScopeDeferralRecord]) -> String {
    records
        .iter()
        .map(|r| {
            format!(
                "{} (\"{}\", {})",
                r.display_id.as_deref().unwrap_or(&r.id),
                crate::workitems::truncate_chars(&r.summary, 80),
                r.status.as_deref().unwrap_or("unknown")
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The part of a choice label that reads as its name in a sentence
/// (`Confirm: accept the scope disposition` → `Confirm`).
fn short_label(label: &str) -> &str {
    label.split(':').next().unwrap_or(label).trim()
}

/// The `(accept, fix)` labels actually offered on a single-choice card.
fn offered_labels(answer_type: &OperatorAnswerType) -> (String, String) {
    let OperatorAnswerType::MultipleChoice { choices, .. } = answer_type else {
        return (LEGACY_CONFIRM_SCOPE.to_owned(), LEGACY_REJECT_SCOPE.to_owned());
    };
    let accept = choices.iter().find(|c| is_scope_confirm_answer(c));
    let fix = choices.iter().find(|c| !is_scope_confirm_answer(c));
    (
        accept.map_or_else(|| LEGACY_CONFIRM_SCOPE.to_owned(), String::clone),
        fix.map_or_else(|| LEGACY_REJECT_SCOPE.to_owned(), String::clone),
    )
}

fn build_confirm_and_reject_effects(
    records: &[ScopeDeferralRecord],
    accept: &str,
    fix: &str,
) -> (String, Option<String>) {
    let (accept, fix) = (short_label(accept), short_label(fix));
    if records.is_empty() {
        return (
            format!("{accept} drops this work; nothing will be filed."),
            Some(format!("{fix} resumes the revision to fix the finding in this PR.")),
        );
    }
    let list = format_record_list(records);
    let pronoun = if records.len() == 1 { "it" } else { "them" };
    let confirm_effect = format!("Tracked in {list}. {accept} leaves {pronoun} scheduled with the status shown above.");
    let reject_effect = format!(
        "{fix} archives {list} with the reason recorded and resumes the revision to fix the finding in this PR."
    );
    (confirm_effect, Some(reject_effect))
}

fn format_owed_list_annotating_unverified_claims(
    owed: &[OwedRejection],
    titles: &HashMap<String, boss_pr_review::ParsedRevisionFinding>,
) -> String {
    owed.iter()
        .map(|r| {
            let finding = titles.get(&r.finding_id);
            let title = finding.map_or("", |f| f.title.as_str());
            let detail = finding.map_or("", |f| f.detail.as_str());
            let mut evidence = r.evidence.trim().replace('\n', " ");
            if r.disposition == boss_protocol::SCOPE_DISPOSITION && claims_deferral_tracked(&evidence) {
                evidence.push_str(" [no follow-up is filed]");
            }
            format!(
                "- {} [{}] {title} ({}, round {})\n  Finding: {detail}\n  Evidence: {evidence}",
                r.finding_id, r.severity, r.disposition, r.review_round
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn rewritten_scope_explanation(
    owed: &[OwedRejection],
    titles: &HashMap<String, boss_pr_review::ParsedRevisionFinding>,
    gives_up: &str,
    labels: (&str, &str),
    effects: (&str, &str),
    required_by_original_brief: bool,
    has_unactioned_followup_proposal: bool,
) -> String {
    let brief_notice = if required_by_original_brief {
        "The original brief required this. "
    } else {
        ""
    };
    let followup_notice = if has_unactioned_followup_proposal {
        " A staged `followup-task` batch proposal exists, which waits for batch acceptance and does not track deferred scope."
    } else {
        ""
    };
    let (confirm, reject) = labels;
    let (confirm_effect, reject_effect) = effects;
    if owed.iter().any(|r| !is_scope_disposition(&r.disposition)) {
        let (scopes, rejections): (Vec<_>, Vec<_>) =
            owed.iter().cloned().partition(|r| is_scope_disposition(&r.disposition));
        return format!(
            "Context:\n{brief_notice}{gives_up} No follow-up is filed — no engine-created follow-up work item exists for the deferred scope.{followup_notice}\n{confirm}: {confirm_effect}\n{reject}: {reject_effect}\nRecommendation:\nNo follow-up is filed. {} unless dropping the deferred work is intentional.\nDetails:\nScope dispositions:\n{}\nRejected findings:\n{}",
            short_label(reject),
            format_owed_list_annotating_unverified_claims(&scopes, titles),
            format_owed_list(&rejections, titles)
        );
    }
    format!(
        "Context:\n{brief_notice}{gives_up} No follow-up is filed — no engine-created follow-up work item exists for the deferred scope.{followup_notice}\n\
         {confirm}: {confirm_effect}\n\
         {reject}: {reject_effect}\n\
         Recommendation:\nNo follow-up is filed. {} unless dropping this work is intentional.\n\
         Details:\n{}",
        short_label(reject),
        format_owed_list_annotating_unverified_claims(owed, titles)
    )
}

/// Resolve deferral tracking against engine-created follow-up work items for a
/// scope-disposition decision card. Links any engine-created follow-up `Task`;
/// replaces unverified worker/PR prose claims or batch-waiting `followup-task`
/// proposals when no engine-created follow-up exists; states plainly what
/// Confirm gives up (`"Confirm drops this work; nothing will be filed."` when
/// untracked) and flags `"The original brief required this."` when applicable.
pub(crate) fn resolve_scope_decision_question(
    conn: &Connection,
    work_item_id: &str,
    asking_execution_id: &str,
    question: &OperatorQuestion,
) -> Result<OperatorQuestion> {
    if !is_scope_confirmation_decision(question) {
        return Ok(question.clone());
    }
    if let OperatorAnswerType::PerItemChoice { items, .. } = &question.answer_type {
        let (owed, titles) = owed_rejections(conn, work_item_id)?;
        let mut resolved = question.clone();
        let mut resolved_items = items.clone();
        for item in &mut resolved_items {
            let rows: Vec<_> = owed
                .iter()
                .filter(|r| r.finding_id == item.id && is_scope_disposition(&r.disposition))
                .cloned()
                .collect();
            if rows.is_empty() {
                continue;
            }
            let (records, staged, untracked_findings) =
                resolve_scope_deferral_records(conn, work_item_id, Some(&item.id))?;
            let (mut confirm_effect, reject_effect) =
                build_confirm_and_reject_effects(&records, SCOPE_ACCEPT, SCOPE_FIX);
            if records.is_empty() {
                let evidence = rows.iter().map(|r| r.evidence.as_str()).collect::<Vec<_>>().join(" ");
                let linked = linked_followups(conn, work_item_id, &item.id, &evidence)?;
                confirm_effect = if linked.is_empty() {
                    "Accept files a follow-up for this finding that starts once this PR merges.".to_owned()
                } else {
                    let states = linked
                        .iter()
                        .map(|task| format!("{} ({})", task.name, followup_status_label(task)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("Accept files nothing new; the follow-up already filed is not scheduled: {states}.")
                };
            }
            item.scope_deferral = Some(Box::new(ScopeDeferralStatus {
                untracked_findings,
                claimed_tracking: staged || rows.iter().any(|r| claims_deferral_tracked(&r.evidence)),
                required_by_original_brief: detect_required_by_original_brief(conn, work_item_id, &rows, &titles)?,
                gives_up: build_gives_up_summary(&rows, &titles),
                confirm_effect,
                reject_effect,
                archived_task_ids: Vec::new(),
                records,
            }));
        }
        resolved.explanation = with_brief_notice(&question.explanation, &resolved_items);
        if let OperatorAnswerType::PerItemChoice { items, .. } = &mut resolved.answer_type {
            *items = resolved_items;
        }
        return Ok(resolved);
    }
    let (_, chain_ids) = chain_task_ids(conn, work_item_id)?;
    let (owed, titles) = owed_rejections(conn, work_item_id)?;
    let (accept, fix) = offered_labels(&question.answer_type);
    if !owed.iter().any(|r| is_scope_disposition(&r.disposition)) {
        return attach_run_followups(conn, work_item_id, asking_execution_id, question, &accept, &fix);
    }
    let (records, has_unactioned_followup_proposal, untracked_findings) =
        resolve_scope_deferral_records(conn, work_item_id, None)?;
    let mut claim_sources = format!("{}\n{}", question.text, question.explanation);
    for row in owed
        .iter()
        .filter(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION)
    {
        claim_sources.push('\n');
        claim_sources.push_str(&row.evidence);
    }
    claim_sources.push_str(&collect_chain_prose_claim_sources(conn, &chain_ids)?);
    let claimed_tracking = has_unactioned_followup_proposal || claims_deferral_tracked(&claim_sources);
    let required_by_original_brief = detect_required_by_original_brief(conn, work_item_id, &owed, &titles)?;
    let gives_up = build_gives_up_summary(&owed, &titles);
    let (confirm_effect, reject_effect) = build_confirm_and_reject_effects(&records, &accept, &fix);
    let explanation = if records.is_empty() {
        rewritten_scope_explanation(
            &owed,
            &titles,
            &gives_up,
            (&accept, &fix),
            (&confirm_effect, reject_effect.as_deref().unwrap_or_default()),
            required_by_original_brief,
            has_unactioned_followup_proposal,
        )
    } else {
        format!(
            "Context:\n{gives_up}\n{confirm_effect}\n{}\nUnfiled findings: {}.\nDetails:\n{}",
            reject_effect.as_deref().unwrap_or_default(),
            if untracked_findings.is_empty() {
                "none".to_owned()
            } else {
                untracked_findings.join(", ")
            },
            format_owed_list(&owed, &titles)
        )
    };
    let status = ScopeDeferralStatus {
        untracked_findings,
        claimed_tracking,
        required_by_original_brief,
        gives_up,
        confirm_effect,
        reject_effect,
        archived_task_ids: Vec::new(),
        records,
    };
    Ok(OperatorQuestion {
        text: question.text.clone(),
        answer_type: question.answer_type.clone().with_scope_deferral(status),
        explanation,
    })
}

const BRIEF_NOTICE: &str = "The original brief required this";

/// State on a per-finding card which findings the original brief required.
/// Idempotent, because open cards are re-resolved on every read.
fn with_brief_notice(explanation: &str, items: &[OperatorChoiceItem]) -> String {
    let body = match explanation.strip_prefix(BRIEF_NOTICE) {
        Some(rest) => rest.split_once("\n\n").map_or("", |(_, body)| body),
        None => explanation,
    };
    let required: Vec<&str> = items
        .iter()
        .filter(|item| {
            item.scope_deferral
                .as_ref()
                .is_some_and(|status| status.required_by_original_brief)
        })
        .map(|item| item.id.as_str())
        .collect();
    if required.is_empty() {
        return body.to_owned();
    }
    format!("{BRIEF_NOTICE}: {}.\n\n{body}", required.join(", "))
}

/// A scope card with no recorded finding dispositions can only be checked
/// against the follow-ups its own run created. With none, nothing is known
/// about the card's claims, so it is left as written.
fn attach_run_followups(
    conn: &Connection,
    work_item_id: &str,
    asking_execution_id: &str,
    question: &OperatorQuestion,
    accept: &str,
    fix: &str,
) -> Result<OperatorQuestion> {
    let (root, _) = chain_task_ids(conn, work_item_id)?;
    let own_run = format!("{CREATED_VIA_DEFERRED_SCOPE_PREFIX}{root}:{work_item_id}:{asking_execution_id}:");
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    for task in chain_followups(conn, &root)? {
        if task.created_via.starts_with(&own_run) && is_scheduled_followup(&task) {
            push_task_record(&mut records, &mut seen, &task);
        }
    }
    if records.is_empty() {
        return Ok(question.clone());
    }
    let (confirm_effect, reject_effect) = build_confirm_and_reject_effects(&records, accept, fix);
    let status = ScopeDeferralStatus {
        untracked_findings: Vec::new(),
        claimed_tracking: false,
        required_by_original_brief: false,
        gives_up: "Leaves the scope this question describes out of the PR.".to_owned(),
        confirm_effect,
        reject_effect,
        archived_task_ids: Vec::new(),
        records,
    };
    Ok(OperatorQuestion {
        text: question.text.clone(),
        answer_type: question.answer_type.clone().with_scope_deferral(status),
        explanation: question.explanation.clone(),
    })
}

/// Refresh the question embedded in a board or single-item projection.
pub(crate) fn refresh_scope_task_question(conn: &Connection, task: &mut Task) -> Result<()> {
    if let Some(view) = &mut task.operator_question {
        let question = resolve_scope_decision_question(
            conn,
            &task.id,
            &view.execution_id,
            &OperatorQuestion {
                text: view.text.clone(),
                answer_type: view.answer_type.clone(),
                explanation: view.explanation.clone(),
            },
        )?;
        view.answer_type = question.answer_type;
        view.explanation = question.explanation;
    }
    Ok(())
}

/// Re-resolve pending cards on reads and inside answer transactions, including
/// cards written before tracking metadata existed. Answered cards retain history.
pub(crate) fn refresh_scope_question_record(
    conn: &Connection,
    mut record: boss_protocol::OperatorQuestionRecord,
) -> Result<boss_protocol::OperatorQuestionRecord> {
    if matches!(
        record.status,
        boss_protocol::OperatorQuestionStatus::Open | boss_protocol::OperatorQuestionStatus::PendingGatekeeper
    ) {
        let resolved = resolve_scope_decision_question(
            conn,
            &record.work_item_id,
            &record.question.execution_id,
            &OperatorQuestion {
                text: record.question.text.clone(),
                explanation: record.question.explanation.clone(),
                answer_type: record.question.answer_type.clone(),
            },
        )?;
        record.question.answer_type = resolved.answer_type;
        record.question.explanation = resolved.explanation;
    }
    Ok(record)
}

pub(crate) struct ScopeDecisionAnswerInput<'a> {
    pub question_id: &'a str,
    pub work_item_id: &'a str,
    pub choice: &'a str,
    pub attribution: crate::task_status_audit::WriteAttribution<'a>,
    pub decision_note: Option<&'a str>,
}

/// Apply the follow-up lifecycle side effect of answering a scope-disposition
/// question:
/// - `Confirm` leaves the gated, autostarting engine-created follow-up work
///   items as-is so they run automatically once the originating PR merges.
/// - `Reject` archives the unshipped follow-ups recorded on the card (and no
///   others) with the reason recorded, and stamps `archived_task_ids` onto the
///   stored question.
pub(crate) fn apply_scope_decision_answer_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    input: ScopeDecisionAnswerInput<'_>,
) -> Result<Vec<Task>> {
    let ScopeDecisionAnswerInput {
        question_id,
        work_item_id,
        choice,
        attribution,
        decision_note,
    } = input;
    let actor = attribution.actor;
    let provenance = attribution.provenance;
    if !is_scope_reject_answer(choice) {
        return Ok(Vec::new());
    }
    // The answer path refreshed this exact card inside this transaction before
    // recording the disposition answer. Never expand its set to other deferrals.
    let json: String = tx.query_row(
        "SELECT question_json FROM operator_questions WHERE id = ?1",
        [question_id],
        |row| row.get(0),
    )?;
    let question: OperatorQuestion = serde_json::from_str(&json)?;
    let candidate_ids: Vec<String> = question
        .answer_type
        .scope_deferral()
        .map(|status| status.records.iter().map(|r| r.id.clone()).collect())
        .unwrap_or_default();
    let origin_label = work_item_id;

    let note_suffix = decision_note
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" — {s}"))
        .unwrap_or_default();
    let reason = format!(
        "Scope disposition rejected on {origin_label} ({choice}): finding will be fixed in the originating PR{note_suffix}"
    );

    let mut archived = Vec::with_capacity(candidate_ids.len());
    for task_id in candidate_ids {
        db.update_task_in_tx(
            tx,
            pending,
            &task_id,
            boss_protocol::WorkItemPatch::builder()
                .status("archived")
                .archived_reason(reason.clone())
                .build(),
            crate::task_status_audit::WriteAttribution {
                actor,
                provenance: Some(provenance.unwrap_or("scope_disposition_rejected")),
            },
        )?;
        if let Some(updated) = query_task(tx, &task_id)? {
            archived.push(updated);
        }
    }

    if !archived.is_empty()
        && let Some(raw_json) = tx
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = ?1",
                [question_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        && let Ok(mut stored_q) = serde_json::from_str::<OperatorQuestion>(&raw_json)
        && let OperatorAnswerType::MultipleChoice {
            scope_deferral: Some(status),
            ..
        } = &mut stored_q.answer_type
    {
        status.archived_task_ids = archived.iter().map(|t| t.id.clone()).collect();
        if let Ok(updated_json) = serde_json::to_string(&stored_q) {
            tx.execute(
                "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
                params![question_id, updated_json],
            )?;
        }
    }

    Ok(archived)
}

#[cfg(test)]
mod tests {
    use super::super::finding_dispositions::tests::{fixture_for_review, fixture_with_revision};
    use super::*;
    use boss_pr_review::{
        RegressionCheck, ReviewFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingResolution,
        ReviewResult,
    };
    use boss_protocol::{
        FindingDisposition, FindingDispositionProposalPayload, OperatorAnswer, OperatorChoiceOption, ProposalKind,
        ProposalState, RunDoneOutcome, RunDoneProposalPayload,
    };

    pub(super) fn medium_findings(count: usize) -> ReviewResult {
        ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "Several issues.".into(),
            revision_warranted: true,
            findings: (1..=count)
                .map(|n| {
                    ReviewFinding::builder()
                        .id(format!("f_{n}"))
                        .sources(vec!["claude_reviewer".into()])
                        .severity(ReviewFindingSeverity::Medium)
                        .category(ReviewFindingCategory::Tests)
                        .file("src/lib.rs")
                        .title(format!("Finding {n}"))
                        .detail("Detail.")
                        .confidence(ReviewFindingConfidence::Medium)
                        .build()
                })
                .collect(),
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        }
    }

    pub(super) fn reject(db: &WorkDb, revision_id: &str, execution_id: &str, finding_id: &str) {
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: finding_id.into(),
            disposition: FindingDisposition::RejectedPremise,
            evidence: "src/lib.rs:42 already guards the empty case".into(),
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::FindingDisposition,
            payload_json: &payload,
            idempotency_key: &format!("reject-{finding_id}"),
        })
        .unwrap()
        .unwrap_or_else(|err| panic!("rejecting {finding_id} was refused: {err:?}"));
    }

    /// One high `deferred_scope` finding, `C1`, optionally carrying the
    /// structured request for a recorded scope disposition.
    pub(super) fn high_deferred_scope(structured_resolution: bool) -> ReviewResult {
        let finding = ReviewFinding::builder()
            .id("C1")
            .sources(vec!["claude_reviewer".into()])
            .severity(ReviewFindingSeverity::High)
            .category(ReviewFindingCategory::DeferredScope)
            .file("src/lib.rs")
            .title("Case left without a hunk")
            .detail("Record that the work was handled by an earlier PR.")
            .confidence(ReviewFindingConfidence::High);
        let finding = if structured_resolution {
            finding
                .required_resolution(ReviewFindingResolution::ScopeDisposition)
                .resolution_rationale("The hunk already landed in mono#3780")
                .build()
        } else {
            finding.build()
        };
        ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "One deferral.".into(),
            revision_warranted: true,
            findings: vec![finding],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        }
    }

    pub(super) fn dispose(
        db: &WorkDb,
        revision_id: &str,
        execution_id: &str,
        finding_id: &str,
        disposition: FindingDisposition,
    ) -> std::result::Result<(), String> {
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: finding_id.into(),
            disposition,
            evidence: "`git log` shows mono#3780 landed the hunk at src/lib.rs:42".into(),
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::FindingDisposition,
            payload_json: &payload,
            idempotency_key: &format!("dispose-{finding_id}-{}", disposition.as_str()),
        })
        .unwrap()
        .map(|_| ())
        .map_err(|err| err.message)
    }

    pub(super) fn run_done(
        db: &WorkDb,
        revision_id: &str,
        execution_id: &str,
        outcome: RunDoneOutcome,
        question: Option<OperatorQuestion>,
    ) -> std::result::Result<(), String> {
        let payload = serde_json::to_string(&RunDoneProposalPayload {
            outcome,
            summary: "Rejected the findings with evidence.".into(),
            question,
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: &format!("done-{}", outcome.as_str()),
        })
        .unwrap()
        .map_err(|err| err.message)
        .and_then(|outcome| match outcome.proposal.state {
            ProposalState::Rejected => Err(outcome.proposal.decision_reason.unwrap_or_default()),
            _ => Ok(()),
        })
    }

    pub(super) fn decision() -> OperatorQuestion {
        OperatorQuestion {
            text: "Confirm that these review findings were wrongly raised?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume(CONFIRM_REJECTIONS),
                OperatorChoiceOption::resume(OVERTURN_REJECTIONS),
            ]),
            explanation: "Context:\nThe revision rejected findings.\nRecommendation:\nI recommend Confirm.".into(),
        }
    }

    pub(super) fn triggered(db: &WorkDb, revision_id: &str) -> Vec<(String, bool)> {
        db.list_finding_dispositions_for_work_item(revision_id)
            .unwrap()
            .into_iter()
            .map(|row| (row.finding_id, row.triggered_confirmation))
            .collect()
    }

    #[test]
    fn the_owners_answer_is_recorded_on_every_rejection_and_an_overturned_one_cannot_be_rejected_again() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("overturn");
        reject(&db, &revision_id, &execution_id, "f_1");
        run_done(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(decision()),
        )
        .unwrap();
        db.record_worker_awaiting_operator_answer(&execution_id, "needs the owner", &decision())
            .unwrap();
        let question_id = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();

        db.answer_operator_question(
            &question_id,
            OperatorAnswer::MultipleChoice {
                value: OVERTURN_REJECTIONS.into(),
            },
        )
        .unwrap();

        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].owner_answer.as_deref(), Some(ANSWER_OVERTURNED));
        assert!(
            rows[0].owner_answered_at.is_some(),
            "the answer is stored with its timestamp"
        );

        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: "f_1".into(),
            disposition: FindingDisposition::RejectedPremise,
            evidence: "src/lib.rs:42 guards it".into(),
        })
        .unwrap();
        let err = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &revision_id,
                kind: ProposalKind::FindingDisposition,
                payload_json: &payload,
                idempotency_key: "again",
            })
            .unwrap()
            .expect_err("an overturned rejection cannot be repeated");
        assert!(err.message.contains("overturned"), "{}", err.message);
    }

    pub(super) fn run_done_with_key(
        db: &WorkDb,
        revision_id: &str,
        execution_id: &str,
        outcome: RunDoneOutcome,
        question: Option<OperatorQuestion>,
        key: &str,
    ) -> std::result::Result<(), String> {
        let payload = serde_json::to_string(&RunDoneProposalPayload {
            outcome,
            summary: "Rejected the findings with evidence.".into(),
            question,
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: key,
        })
        .unwrap()
        .map_err(|err| err.message)
        .and_then(|outcome| match outcome.proposal.state {
            ProposalState::Rejected => Err(outcome.proposal.decision_reason.unwrap_or_default()),
            _ => Ok(()),
        })
    }

    #[test]
    fn threshold_crossed_then_worker_ends_without_done_raises_engine_decision_and_records_answer() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("crash-raises");
        reject(&db, &revision_id, &execution_id, "f_1");

        // The nudge breaker ends the worker without a done declaration.
        db.record_worker_failure_with_basis(
            &execution_id,
            "worker exited unexpectedly",
            boss_protocol::WorkerFailureBasis::NudgeBreaker,
        )
        .unwrap();

        let WorkItem::Task(task) = db.get_work_item(&revision_id).unwrap() else {
            panic!("expected revision task");
        };
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert_eq!(
            task.blocked_detail.as_deref(),
            Some("Leave #42 as it is instead of making these changes: Missing null guard?"),
            "raising the decision already parks; the worker-failure path must not fold the explanation into blocked_detail"
        );

        let questions = db.list_operator_questions(&revision_id).unwrap();
        assert_eq!(questions.len(), 1, "engine must raise one open decision: {questions:?}");
        assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
        for pending in db.prepare_finding_decisions().unwrap() {
            assert!(db.finish_finding_decision(&pending, &pending.original).unwrap());
        }
        let stored_q = db
            .execution_operator_question(&execution_id)
            .unwrap()
            .expect("execution_operator_question must surface the engine-raised decision");
        assert!(is_confirmation_decision(&stored_q));
        assert!(
            stored_q.explanation.contains("Missing null guard"),
            "decision must name the finding title: {}",
            stored_q.explanation
        );
        assert!(
            stored_q
                .explanation
                .contains("src/lib.rs:42 already guards the empty case"),
            "decision must include the worker's evidence: {}",
            stored_q.explanation
        );
        assert!(
            stored_q.explanation.contains(DECISION_RECOMMENDATION),
            "decision must not presume Confirm: {}",
            stored_q.explanation
        );
        assert!(
            !stored_q
                .explanation
                .contains("I recommend Confirm because the evidence recorded with each rejection"),
            "canned Confirm recommendation must be gone: {}",
            stored_q.explanation
        );

        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(
            rows[0].confirmation_question_id.as_deref(),
            Some(questions[0].question.id.as_str())
        );

        db.answer_operator_question(
            &questions[0].question.id,
            OperatorAnswer::MultipleChoice {
                value: CONFIRM_REJECTIONS.into(),
            },
        )
        .unwrap();
        let answered = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(answered[0].owner_answer.as_deref(), Some(ANSWER_CONFIRMED));
        assert!(answered[0].owner_answered_at.is_some());
    }

    #[test]
    fn unrelated_blocked_declaration_and_mismatched_choice_labels_are_refused() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("refuse-bad-blocked");
        reject(&db, &revision_id, &execution_id, "f_1");

        // Bare `blocked` with no question is refused.
        let bare = run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            None,
            "blocked-bare",
        )
        .expect_err("unrelated blocked without question must be refused while rejections are owed");
        assert!(bare.contains(CONFIRM_REJECTIONS), "{bare}");

        // `blocked` with an unrelated Yes/No question is refused.
        let unrelated_q = OperatorQuestion {
            text: "Should I bump the timeout?".into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: "Context:\nTimeout hit.\nYes:\nBump it.\nNo:\nLeave it.\nRecommendation:\nYes.".into(),
        };
        let unrelated = run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(unrelated_q),
            "blocked-unrelated",
        )
        .expect_err("unrelated question must be refused while rejections are owed");
        assert!(unrelated.contains(CONFIRM_REJECTIONS), "{unrelated}");

        // `blocked` with paraphrased / mismatched choice labels is refused so the answer cannot be lost.
        let paraphrased_q = OperatorQuestion {
            text: "Confirm rejections?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Accept rejections"),
                OperatorChoiceOption::resume("Fix them instead"),
            ]),
            explanation: "Context:\nParaphrased.\nRecommendation:\nAccept.".into(),
        };
        let mismatched = run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(paraphrased_q),
            "blocked-paraphrased",
        )
        .expect_err("mismatched choice labels must be refused");
        assert!(mismatched.contains(CONFIRM_REJECTIONS), "{mismatched}");
        assert!(db.list_operator_questions(&revision_id).unwrap().is_empty());

        // Exact decision is accepted and linked.
        run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(decision()),
            "blocked-exact",
        )
        .expect("exact decision must be accepted");
        assert_eq!(db.list_operator_questions(&revision_id).unwrap().len(), 1);
    }

    #[test]
    fn pending_decision_cannot_be_superseded_by_other_declarations() {
        let (db, task, execution, _) = fixture_with_revision("pending-guard");
        reject(&db, &task, &execution, "f_1");
        run_done_with_key(
            &db,
            &task,
            &execution,
            RunDoneOutcome::Blocked,
            Some(decision()),
            "confirm",
        )
        .unwrap();
        for (key, outcome, question) in [
            ("delivered", RunDoneOutcome::Delivered, None),
            ("no-change", RunDoneOutcome::NoChangesNeeded, None),
            (
                "unrelated",
                RunDoneOutcome::Blocked,
                Some(OperatorQuestion {
                    text: "Change timeout?".into(),
                    answer_type: OperatorAnswerType::YesNo,
                    explanation: "Context: timeout".into(),
                }),
            ),
        ] {
            assert!(run_done_with_key(&db, &task, &execution, outcome, question, key).is_err());
            assert_eq!(
                db.list_operator_questions(&task).unwrap()[0].status,
                boss_protocol::OperatorQuestionStatus::Open
            );
        }
    }

    #[test]
    fn crash_and_driver_fatal_raise_confirmation() {
        for fatal in [false, true] {
            let (db, task, execution, _) = fixture_with_revision(if fatal { "driver-fatal" } else { "orphan" });
            reject(&db, &task, &execution, "f_1");
            if fatal {
                db.fail_pane_parked_execution(&execution, "fatal").unwrap();
            } else {
                db.mark_execution_orphaned(&execution, "dead").unwrap();
            }
            let WorkItem::Task(task_row) = db.get_work_item(&task).unwrap() else {
                panic!("task");
            };
            assert_eq!(task_row.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
            assert_eq!(
                db.list_operator_questions(&task).unwrap()[0].status,
                boss_protocol::OperatorQuestionStatus::Open
            );
        }
    }

    fn two_high_findings() -> ReviewResult {
        ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "Two high issues.".into(),
            revision_warranted: true,
            findings: ["f_1", "f_2"]
                .into_iter()
                .map(|id| {
                    ReviewFinding::builder()
                        .id(id)
                        .sources(vec!["claude_reviewer".into()])
                        .severity(ReviewFindingSeverity::High)
                        .category(ReviewFindingCategory::Correctness)
                        .file("src/lib.rs")
                        .title(format!("High {id}"))
                        .detail("Detail.")
                        .confidence(ReviewFindingConfidence::High)
                        .build()
                })
                .collect(),
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        }
    }

    #[test]
    fn new_high_rejection_after_confirm_or_overturn_triggers_a_fresh_decision() {
        for (tag, first_choice, expected_first_answer) in [
            ("after-confirm", CONFIRM_REJECTIONS, ANSWER_CONFIRMED),
            ("after-overturn", OVERTURN_REJECTIONS, ANSWER_OVERTURNED),
        ] {
            let (db, revision_id, exec1, _) = fixture_for_review(tag, &two_high_findings());
            reject(&db, &revision_id, &exec1, "f_1");
            run_done_with_key(
                &db,
                &revision_id,
                &exec1,
                RunDoneOutcome::Blocked,
                Some(decision()),
                "done-1",
            )
            .unwrap();
            db.record_worker_awaiting_operator_answer(&exec1, "needs owner", &decision())
                .unwrap();
            let q1 = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();
            db.answer_operator_question(
                &q1,
                OperatorAnswer::MultipleChoice {
                    value: first_choice.into(),
                },
            )
            .unwrap();

            // Simulate the resumed revision execution running and rejecting a second high finding.
            let exec2 = next_id("exec");
            {
                let conn = db.connect().unwrap();
                conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision_id])
                    .unwrap();
                conn.execute(
                    "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                     VALUES (?1, ?2, 'revision_implementation', 'running', 'https://github.com/org/repo', ?3)",
                    params![&exec2, &revision_id, now_string()],
                )
                .unwrap();
            }

            reject(&db, &revision_id, &exec2, "f_2");
            let refusal = run_done_with_key(
                &db,
                &revision_id,
                &exec2,
                RunDoneOutcome::Delivered,
                None,
                "done-2-delivered",
            )
            .expect_err("a new high rejection after prior decision must still require owner confirmation");
            assert!(refusal.contains("f_2"), "{refusal}");
            assert!(
                !refusal.contains("f_1"),
                "already-answered f_1 must not be re-asked: {refusal}"
            );

            run_done_with_key(
                &db,
                &revision_id,
                &exec2,
                RunDoneOutcome::Blocked,
                Some(decision()),
                "done-2-blocked",
            )
            .unwrap();
            let questions = db.list_operator_questions(&revision_id).unwrap();
            assert_eq!(questions.len(), 2, "must have two distinct decisions");
            let q2 = &questions[1].question.id;
            let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].finding_id, "f_1");
            assert_eq!(rows[0].confirmation_question_id.as_deref(), Some(q1.as_str()));
            assert_eq!(rows[0].owner_answer.as_deref(), Some(expected_first_answer));
            assert_eq!(rows[1].finding_id, "f_2");
            assert_eq!(rows[1].confirmation_question_id.as_deref(), Some(q2.as_str()));
            assert_eq!(rows[1].owner_answer, None);
        }
    }
}

#[cfg(test)]
#[path = "finding_confirmation_regression_tests.rs"]
mod regression_tests;
