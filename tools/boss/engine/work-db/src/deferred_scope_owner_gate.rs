//! Owner-decision gate for major deferred-scope declarations.
//!
//! Routine minor deferrals (`<= 50%` of a countable deliverable, or
//! declarations without parseable counts) keep the existing automatic
//! follow-up path. When a worker defers more than half of a countable
//! deliverable (`deferred / target > 50%`) or declares that the requirement
//! or target itself was revised or reduced, this module routes the
//! declaration to the repo owner as a multiple-choice question on the
//! originating item instead of automatically filing a follow-up.

use super::*;
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{
    CreateRevisionInput, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion, OperatorQuestionView,
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

/// Owner choices offered on a major deferred-scope question.
pub const CHOICE_DO_THE_REST: &str = "Do the rest in this PR";
pub const CHOICE_SHIP_AND_FOLLOWUP: &str = "Ship this and file the rest as a follow-up";
pub const CHOICE_ACCEPT_PERMANENTLY: &str = "Accept the reduced scope permanently";

const CREATED_VIA_MAJOR_DEFERRED_SCOPE_CONTINUE_PREFIX: &str = "major-deferred-scope-continue:";

/// One countable `N of M` match found in worker prose, with the words that
/// tagged it as a remainder or a shipped/completed count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CountCandidate {
    counts: DeferredCounts,
    is_remainder: bool,
    is_shipped: bool,
}

/// Countable scope ratio extracted from a deferred-scope declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredCounts {
    pub deferred: u64,
    pub target: u64,
}

impl DeferredCounts {
    pub const fn shipped(self) -> u64 {
        self.target.saturating_sub(self.deferred)
    }

    /// Strictly more than 50% deferred (`deferred / target > 0.5`).
    pub const fn is_major(self) -> bool {
        self.target > 0 && self.deferred <= self.target && self.deferred.saturating_mul(2) > self.target
    }
}

/// Structured result when a deferred-scope declaration qualifies for the
/// owner-decision gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MajorDeferralDetection {
    pub counts: Option<DeferredCounts>,
    pub requirement_revised: bool,
}

/// Durable tracking row for an owner decision raised by a major deferral.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct MajorDeferralDecision {
    pub question_id: String,
    pub proposal_id: String,
    pub execution_id: String,
    pub source_task_id: String,
    pub origin_task_id: String,
    pub marker_line: String,
    pub summary: String,
    pub reason: String,
    pub deferred_count: Option<u64>,
    pub target_count: Option<u64>,
    pub requirement_revised: bool,
    pub owner_choice: Option<String>,
    #[builder(default)]
    pub extra_scopes: Vec<MajorDeferralScope>,
}

/// One additional major-deferral declaration merged into an existing owner
/// question. The first declaration lives on the decision row's columns; later
/// distinct declarations append here so answering still files or resumes
/// every remaining slice.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct MajorDeferralScope {
    pub proposal_id: String,
    pub execution_id: String,
    pub marker_line: String,
    pub summary: String,
    pub reason: String,
    pub deferred_count: Option<u64>,
    pub target_count: Option<u64>,
    pub requirement_revised: bool,
}

impl MajorDeferralScope {
    fn from_declaration(
        proposal_id: &str,
        execution_id: &str,
        marker_line: &str,
        summary: &str,
        reason: &str,
        detection: &MajorDeferralDetection,
    ) -> Self {
        Self {
            proposal_id: proposal_id.to_owned(),
            execution_id: execution_id.to_owned(),
            marker_line: marker_line.to_owned(),
            summary: summary.to_owned(),
            reason: reason.to_owned(),
            deferred_count: detection.counts.map(|c| c.deferred),
            target_count: detection.counts.map(|c| c.target),
            requirement_revised: detection.requirement_revised,
        }
    }

    fn counts(&self) -> Option<DeferredCounts> {
        Some(DeferredCounts {
            deferred: self.deferred_count?,
            target: self.target_count?,
        })
    }

    fn detection(&self) -> MajorDeferralDetection {
        MajorDeferralDetection {
            counts: self.counts(),
            requirement_revised: self.requirement_revised,
        }
    }

    fn normalized_summary(&self) -> String {
        normalize_summary(&self.summary)
    }
}

fn normalize_summary(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

impl MajorDeferralDecision {
    fn primary_scope(&self) -> MajorDeferralScope {
        MajorDeferralScope {
            proposal_id: self.proposal_id.clone(),
            execution_id: self.execution_id.clone(),
            marker_line: self.marker_line.clone(),
            summary: self.summary.clone(),
            reason: self.reason.clone(),
            deferred_count: self.deferred_count,
            target_count: self.target_count,
            requirement_revised: self.requirement_revised,
        }
    }

    fn all_scopes(&self) -> Vec<MajorDeferralScope> {
        let mut scopes = vec![self.primary_scope()];
        scopes.extend(self.extra_scopes.iter().cloned());
        scopes
    }
}

/// Side effects returned when the owner answers a major deferred-scope question.
#[derive(Debug, Default)]
pub(crate) struct MajorDeferralAnswerEffect {
    pub minted_execution: bool,
    pub dispatch_work_item_id: Option<String>,
    pub touched_work_item_ids: Vec<String>,
}

/// Detect whether a deferred-scope declaration covers most of its deliverable
/// (`deferred / target > 50%`) or declares that the requirement/target itself
/// was revised or reduced.
///
/// Returns `None` for minor deferrals (`<= 50%`) and declarations without
/// parseable counts (when not revising/reducing the requirement), preserving
/// the existing automatic follow-up path.
pub fn detect_major_deferral(summary: &str, reason: &str) -> Option<MajorDeferralDetection> {
    let mut candidates = collect_count_candidates(summary);
    candidates.extend(collect_count_candidates(reason));
    let counts = select_deferred_counts(&candidates);
    let requirement_revised = detect_requirement_revised(summary) || detect_requirement_revised(reason);
    let major_by_count = counts.is_some_and(DeferredCounts::is_major);
    if major_by_count || requirement_revised {
        Some(MajorDeferralDetection {
            counts,
            requirement_revised,
        })
    } else {
        None
    }
}

/// Parse a countable deferral ratio (`N of M`, `N/M`, `N remaining of M`,
/// `N out of M`, etc.) from `text`. Returns `None` when no valid count pair
/// (`target > 0`, `deferred <= target`) is present.
pub fn parse_deferred_counts(text: &str) -> Option<DeferredCounts> {
    select_deferred_counts(&collect_count_candidates(text))
}

fn collect_count_candidates(text: &str) -> Vec<CountCandidate> {
    let mut candidates = Vec::new();
    // Remainder and shipped lookaround must not cross clause punctuation, or a
    // later clause can retag an earlier ratio (for example "5 of 102 skills
    // published; the remaining slots are unfilled"). Split only when the
    // punctuation is followed by whitespace or the end of the text, so a
    // thousands separator in `1 of 1,200` stays inside one clause.
    for clause in split_clauses(text) {
        collect_of_counts(clause, &mut candidates);
        collect_slash_counts(clause, &mut candidates);
    }
    candidates
}

fn split_clauses(text: &str) -> Vec<&str> {
    let mut clauses = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    for (idx, ch) in text.char_indices() {
        if !matches!(ch, '.' | ';' | ',' | '\n' | '!' | '?') {
            continue;
        }
        let next = idx + ch.len_utf8();
        if next == bytes.len() || bytes[next].is_ascii_whitespace() {
            clauses.push(&text[start..idx]);
            start = next;
        }
    }
    clauses.push(&text[start..]);
    clauses
}

/// Pick one ratio from matches in worker prose.
///
/// Remainder wording (`97 remaining of 102`) wins over an untagged or
/// shipped ratio, even when the remainder lives in the other field.
/// An explicit shipped/completed ratio becomes `deferred = target - shipped`
/// rather than treating the shipped count as the leftover.
fn select_deferred_counts(candidates: &[CountCandidate]) -> Option<DeferredCounts> {
    if let Some(candidate) = candidates.iter().find(|candidate| candidate.is_remainder) {
        return Some(candidate.counts);
    }
    if let Some(candidate) = candidates.iter().find(|candidate| !candidate.is_shipped) {
        return Some(candidate.counts);
    }
    // After remainder and untagged ratios are taken, any leftover candidate is
    // an explicit shipped/completed ratio: invert it to the remaining count.
    candidates.first().map(|candidate| DeferredCounts {
        deferred: candidate.counts.shipped(),
        target: candidate.counts.target,
    })
}

fn parse_count_token(raw: &str) -> Option<u64> {
    let digits = if raw.contains(',') {
        let mut parts = raw.split(',');
        let first = parts.next()?;
        if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if first.len() > 1 && first.starts_with('0') {
            return None;
        }
        let mut rebuilt = first.to_owned();
        for part in parts {
            if part.len() != 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            rebuilt.push_str(part);
        }
        rebuilt
    } else {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if raw.len() > 1 && raw.starts_with('0') {
            return None;
        }
        raw.to_owned()
    };
    digits.parse().ok()
}

fn trim_word(raw: &str) -> &str {
    raw.trim_matches(|c: char| !c.is_ascii_alphanumeric())
}

fn is_shipped_prefix(word: &str) -> bool {
    matches!(
        word,
        "shipped"
            | "completed"
            | "finished"
            | "delivered"
            | "done"
            | "published"
            | "verified"
            | "implemented"
            | "covered"
            | "added"
            | "fixed"
            | "wrote"
            | "built"
    )
}

fn is_remainder_word(word: &str) -> bool {
    matches!(
        word,
        "remaining" | "left" | "unfilled" | "missing" | "deferred" | "pending" | "incomplete" | "unverified" | "open"
    )
}

fn is_of_qualifier(word: &str) -> bool {
    is_remainder_word(word)
        || matches!(
            word,
            "more"
                | "additional"
                | "extra"
                | "items"
                | "slots"
                | "entries"
                | "cases"
                | "tasks"
                | "files"
                | "pages"
                | "records"
                | "checks"
                | "tests"
                | "examples"
                | "comparisons"
                | "skills"
                | "rows"
                | "steps"
                | "sections"
                | "modules"
                | "endpoints"
                | "targets"
                | "docs"
                | "documents"
        )
}

fn is_shipped_filler(word: &str) -> bool {
    matches!(word, "only" | "the" | "first")
}

fn is_copula(word: &str) -> bool {
    matches!(
        word,
        "were" | "are" | "was" | "is" | "have" | "has" | "been" | "already"
    )
}

fn is_coordinator(word: &str) -> bool {
    matches!(word, "and" | "but" | "or")
}

fn is_negation(word: &str) -> bool {
    matches!(word, "not" | "never" | "neither")
}

fn is_remainder_prefix(word: &str) -> bool {
    matches!(word, "deferred" | "deferring")
}

/// Skip `only` / `the` / `first` immediately before a count so `shipped the first 5`
/// and `shipped only 5` still bind the verb to the ratio.
fn skip_bound_fillers_before(words: &[String], number_index: usize) -> usize {
    let mut i = number_index;
    while i > 0 && is_shipped_filler(&words[i - 1]) {
        i -= 1;
    }
    i
}

fn shipped_verb_bound_before(words: &[String], number_index: usize) -> bool {
    let i = skip_bound_fillers_before(words, number_index);
    i > 0 && is_shipped_prefix(&words[i - 1])
}

fn remainder_bound_before(words: &[String], number_index: usize) -> bool {
    let i = skip_bound_fillers_before(words, number_index);
    i > 0 && is_remainder_prefix(&words[i - 1])
}

/// Words after a ratio, stopping before a coordinator or another number so
/// `shipped 5 of 102 and deferred 97` does not retag the first ratio.
fn after_ratio_span(after: &[String]) -> &[String] {
    let coordinator_at = after.iter().position(|word| is_coordinator(word));
    let number_at = after.iter().position(|word| parse_count_token(word).is_some());
    let end = match (coordinator_at, number_at) {
        (Some(c), Some(n)) => c.min(n),
        (Some(c), None) => c,
        (None, Some(n)) => n,
        (None, None) => after.len(),
    };
    &after[..end]
}

fn shipped_verb_bound_after(after: &[String]) -> bool {
    let span = after_ratio_span(after);
    let mut i = 0;
    while i < span.len() {
        if is_negation(&span[i]) {
            return false;
        }
        if is_copula(&span[i]) {
            i += 1;
            continue;
        }
        if is_shipped_prefix(&span[i]) {
            // `verified comparison slots` is attributive; `skills shipped` is a
            // predicate because the verb is the last bound word.
            let attributive = span
                .get(i + 1)
                .is_some_and(|next| !is_remainder_word(next) && !is_copula(next) && !is_negation(next));
            return !attributive;
        }
        i += 1;
    }
    false
}

fn remainder_bound_after(after: &[String]) -> bool {
    after_ratio_span(after).iter().any(|word| is_remainder_word(word))
}

fn collect_of_counts(text: &str, out: &mut Vec<CountCandidate>) {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|raw| trim_word(raw).to_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect();

    for i in 0..words.len() {
        let Some(deferred) = parse_count_token(&words[i]) else {
            continue;
        };
        let mut cursor = i + 1;
        let mut has_remainder_qualifier = false;
        let mut qualifiers_seen = 0usize;
        while cursor < words.len() && qualifiers_seen < 2 && is_of_qualifier(&words[cursor]) {
            if is_remainder_word(&words[cursor]) {
                has_remainder_qualifier = true;
            }
            cursor += 1;
            qualifiers_seen += 1;
        }
        if cursor < words.len() && words[cursor] == "out" {
            cursor += 1;
        }
        if cursor >= words.len() || words[cursor] != "of" {
            continue;
        }
        cursor += 1;
        if cursor < words.len() && words[cursor] == "the" {
            cursor += 1;
        }
        if cursor >= words.len() {
            continue;
        }
        let Some(target) = parse_count_token(&words[cursor]) else {
            continue;
        };
        if target == 0 || deferred > target {
            continue;
        }
        let after = &words[cursor + 1..];
        let shipped_before = shipped_verb_bound_before(&words, i);
        let shipped_after = shipped_verb_bound_after(after);
        let remainder_after = remainder_bound_after(after);
        let is_remainder = has_remainder_qualifier || remainder_after || remainder_bound_before(&words, i);
        let is_shipped = shipped_before || shipped_after;
        if is_remainder && is_shipped {
            // Both directions in the same clause: do not guess.
            continue;
        }
        out.push(CountCandidate {
            counts: DeferredCounts { deferred, target },
            is_remainder,
            is_shipped,
        });
    }
}

fn is_disallowed_slash_neighbor(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'/' | b'.' | b':')
}

fn collect_slash_counts(text: &str, out: &mut Vec<CountCandidate>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'/' {
            i += 1;
            continue;
        }
        // Walk left over optional horizontal spaces to find N.
        let mut left_end = i;
        while left_end > 0 && bytes[left_end - 1] == b' ' {
            left_end -= 1;
        }
        let mut left_start = left_end;
        while left_start > 0 && (bytes[left_start - 1].is_ascii_digit() || bytes[left_start - 1] == b',') {
            left_start -= 1;
        }
        // Walk right over optional horizontal spaces to find M.
        let mut right_start = i + 1;
        while right_start < bytes.len() && bytes[right_start] == b' ' {
            right_start += 1;
        }
        let mut right_end = right_start;
        while right_end < bytes.len() && (bytes[right_end].is_ascii_digit() || bytes[right_end] == b',') {
            right_end += 1;
        }

        let left_boundary_ok = left_start == 0 || !is_disallowed_slash_neighbor(bytes[left_start - 1]);
        let right_boundary_ok = right_end == bytes.len() || !is_disallowed_slash_neighbor(bytes[right_end]);
        if left_start < left_end && right_start < right_end && left_boundary_ok && right_boundary_ok {
            let left_str = &text[left_start..left_end];
            let right_str = &text[right_start..right_end];
            if let (Some(deferred), Some(target)) = (parse_count_token(left_str), parse_count_token(right_str))
                && target > 0
                && deferred <= target
            {
                let before_words: Vec<String> = text[..left_start]
                    .split_whitespace()
                    .map(|w| trim_word(w).to_ascii_lowercase())
                    .filter(|w| !w.is_empty())
                    .collect();
                let after_words: Vec<String> = text[right_end..]
                    .split_whitespace()
                    .map(|w| trim_word(w).to_ascii_lowercase())
                    .filter(|w| !w.is_empty())
                    .collect();
                let shipped_before = shipped_verb_bound_before(&before_words, before_words.len());
                let shipped_after = shipped_verb_bound_after(&after_words);
                let remainder_context =
                    remainder_bound_before(&before_words, before_words.len()) || remainder_bound_after(&after_words);
                let is_shipped = shipped_before || shipped_after;
                if !(remainder_context && is_shipped) {
                    out.push(CountCandidate {
                        counts: DeferredCounts { deferred, target },
                        is_remainder: remainder_context,
                        is_shipped,
                    });
                }
            }
        }
        i += 1;
    }
}

/// Detect whether `text` states that the requirement or target itself was
/// revised or reduced (for example, `"requirement revised"` or
/// `"revises the two-per-skill coverage requirement"`).
pub fn detect_requirement_revised(text: &str) -> bool {
    const MAX_WORD_DISTANCE: usize = 6;
    for clause in text.split(['.', ';', '\n', '!', '?']) {
        let words: Vec<String> = clause
            .split_whitespace()
            .map(|raw| trim_word(raw).to_ascii_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        let noun_positions: Vec<usize> = words
            .iter()
            .enumerate()
            .filter_map(|(idx, word)| is_requirement_noun(word).then_some(idx))
            .collect();
        if noun_positions.is_empty() {
            continue;
        }
        for (idx, word) in words.iter().enumerate() {
            let is_action = is_revision_or_reduction_word(word)
                || (matches!(word.as_str(), "scale" | "scaled" | "scales" | "scaling")
                    && words.get(idx + 1).is_some_and(|next| next == "back"));
            if !is_action {
                continue;
            }
            if noun_positions
                .iter()
                .any(|&noun_idx| idx.abs_diff(noun_idx) <= MAX_WORD_DISTANCE)
            {
                return true;
            }
        }
    }
    false
}

fn is_requirement_noun(word: &str) -> bool {
    matches!(
        word,
        "requirement"
            | "requirements"
            | "target"
            | "targets"
            | "deliverable"
            | "deliverables"
            | "quota"
            | "quotas"
            | "spec"
            | "specs"
            | "specification"
            | "specifications"
    )
}

fn is_revision_or_reduction_word(word: &str) -> bool {
    matches!(
        word,
        "revise"
            | "revised"
            | "revises"
            | "revising"
            | "revision"
            | "reduce"
            | "reduced"
            | "reduces"
            | "reducing"
            | "reduction"
            | "lower"
            | "lowered"
            | "lowers"
            | "lowering"
            | "relax"
            | "relaxed"
            | "relaxes"
            | "relaxing"
            | "cut"
            | "cutting"
            | "shrink"
            | "shrunk"
            | "shrinking"
            | "downscale"
            | "downscaled"
            | "downscaling"
            | "downgrade"
            | "downgraded"
            | "downgrading"
            | "narrow"
            | "narrowed"
            | "narrowing"
            | "trim"
            | "trimmed"
            | "trimming"
            | "halve"
            | "halved"
            | "halving"
    )
}

/// Scrub internal Boss identifiers (`exec_…`, `task_…`, `prp_…`, and short
/// numeric item ids) from worker-supplied text before embedding it in an
/// owner-facing question.
fn sanitize_owner_prose(raw: &str) -> String {
    let mut cleaned_words = Vec::new();
    for token in raw.split_whitespace() {
        if looks_like_internal_id(token) {
            continue;
        }
        cleaned_words.push(token);
    }
    let joined = cleaned_words.join(" ");
    if joined.is_empty() {
        "No additional detail provided.".to_owned()
    } else {
        joined
    }
}

pub(crate) fn looks_like_internal_id(token: &str) -> bool {
    let core = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
    if core.is_empty() {
        return false;
    }
    for prefix in [
        "cand_", "exec_", "task_", "chore_", "rev_", "prp_", "oq_", "gk_", "chg_", "prod_", "proj_", "attn_", "run_",
    ] {
        if core.starts_with(prefix) && core.len() > prefix.len() {
            return true;
        }
    }
    // Internal short work-item ids (capital T or P followed by two or more digits).
    let bytes = core.as_bytes();
    if bytes.len() >= 3 && matches!(bytes[0], b'T' | b'P') && bytes[1..].iter().all(|b| b.is_ascii_digit()) {
        return true;
    }
    false
}

/// Build the plain-language multiple-choice owner question for a major deferral.
pub fn build_owner_question(summary: &str, reason: &str, detection: &MajorDeferralDetection) -> OperatorQuestion {
    let clean_summary = sanitize_owner_prose(summary);
    let clean_reason = sanitize_owner_prose(reason);

    let question = build_owner_question_inner(&clean_summary, &clean_reason, detection, false);
    if question.validate_no_cli_instructions().is_ok() {
        return question;
    }
    build_owner_question_inner(&clean_summary, &clean_reason, detection, true)
}

fn build_owner_question_for_scopes(scopes: &[MajorDeferralScope]) -> OperatorQuestion {
    match scopes {
        [] => build_owner_question(
            "deferred scope",
            "No additional detail provided.",
            &MajorDeferralDetection {
                counts: None,
                requirement_revised: true,
            },
        ),
        [single] => build_owner_question(&single.summary, &single.reason, &single.detection()),
        many => {
            let mut summary_parts = Vec::new();
            let mut reason_parts = Vec::new();
            let mut requirement_revised = false;
            for (idx, scope) in many.iter().enumerate() {
                summary_parts.push(format!("{}. {}", idx + 1, scope.summary.trim()));
                reason_parts.push(format!("{}. {}", idx + 1, scope.reason.trim()));
                requirement_revised |= scope.requirement_revised;
            }
            let summary = summary_parts.join(" ");
            let reason = reason_parts.join(" ");
            let counts = many
                .iter()
                .find_map(|scope| scope.counts().filter(|counts| counts.is_major()));
            build_owner_question(
                &summary,
                &reason,
                &MajorDeferralDetection {
                    counts,
                    requirement_revised,
                },
            )
        }
    }
}

fn build_owner_question_inner(
    clean_summary: &str,
    clean_reason: &str,
    detection: &MajorDeferralDetection,
    move_worker_prose_to_details: bool,
) -> OperatorQuestion {
    let (text, context) = if let Some(counts) = detection.counts {
        let asked = counts.target;
        let deferred = counts.deferred;
        let shipped = counts.shipped();
        let text =
            format!("This work asked for {asked}, shipped {shipped}, and deferred {deferred}. How should we proceed?");
        let mut context = if move_worker_prose_to_details {
            format!(
                "What was asked: {asked}. What shipped: {shipped}. What is deferred: {deferred}.\n\n\
                 Worker's reason: see Details below."
            )
        } else {
            format!(
                "What was asked: {asked}. What shipped: {shipped}. What is deferred: {deferred} ({clean_summary}).\n\n\
                 Worker's reason: {clean_reason}"
            )
        };
        if detection.requirement_revised {
            context
                .push_str("\n\nThe worker also noted that the original requirement or target was revised or reduced.");
        }
        (text, context)
    } else {
        let text = "The worker revised or reduced the deliverable requirement instead of completing it as asked. How should we proceed?".to_owned();
        let context = if move_worker_prose_to_details {
            "The worker stated that the requirement or target itself was revised or reduced, which is a scope change for you to decide rather than an automatic follow-up. See Details below for the worker's note.".to_owned()
        } else {
            format!(
                "What is deferred: {clean_summary}\n\n\
                 Worker's reason: {clean_reason}\n\n\
                 The worker stated that the requirement or target itself was revised or reduced, which is a scope change for you to decide rather than an automatic follow-up."
            )
        };
        (text, context)
    };

    let mut explanation = format!(
        "Context:\n{context}\n\
         {CHOICE_DO_THE_REST}:\n\
         Resumes work on this pull request to finish the remaining scope under the same checks and limits.\n\
         {CHOICE_SHIP_AND_FOLLOWUP}:\n\
         Keeps what shipped and files the deferred remainder as a follow-up item.\n\
         {CHOICE_ACCEPT_PERMANENTLY}:\n\
         Keeps what shipped and accepts the reduced scope with no follow-up.\n\
         Recommendation:\n\
         Decide whether to finish the remaining scope in this pull request, split it into a follow-up, or accept the reduced scope permanently."
    );

    if move_worker_prose_to_details {
        explanation.push_str(&format!(
            "\nDetails:\nDeferred summary: {clean_summary}\nWorker's reason: {clean_reason}"
        ));
    }

    let choices = vec![
        CHOICE_DO_THE_REST.to_owned(),
        CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
        CHOICE_ACCEPT_PERMANENTLY.to_owned(),
    ];
    let options = choices
        .iter()
        .map(|label| OperatorChoiceOption::resume(label.clone()))
        .collect();

    OperatorQuestion {
        text,
        answer_type: OperatorAnswerType::MultipleChoice {
            choices,
            options,
            scope_deferral: None,
        },
        explanation,
    }
}

/// Inputs for routing a major deferred-scope declaration onto the origin.
#[derive(bon::Builder)]
pub(crate) struct RouteMajorDeferral<'a> {
    pub execution_id: &'a str,
    pub proposal_id: &'a str,
    pub marker_line: &'a str,
    pub summary: &'a str,
    pub reason: &'a str,
    pub detection: &'a MajorDeferralDetection,
}

/// Result of attempting to park a major deferral on the originating item.
pub(crate) enum MajorDeferralRoute {
    /// Owner question is open (newly created or merged into an existing one).
    Gated { question_id: String },
    /// Originating item is deleted or terminal; caller may auto-file a follow-up.
    OriginUnavailable,
    /// An unrelated open worker question holds the origin's slot. The
    /// declaration is recorded and raised when that question closes.
    Queued { origin_task_id: String },
}

/// `applied_ref` prefix for a major deferral waiting on another owner question.
pub(crate) const PENDING_MAJOR_DEFERRAL_REF_PREFIX: &str = "pending-major-deferral:";

pub(crate) fn pending_major_deferral_ref(origin_task_id: &str) -> String {
    format!("{PENDING_MAJOR_DEFERRAL_REF_PREFIX}{origin_task_id}")
}

/// Route a major deferred-scope declaration to the repo owner as a question on
/// the originating item instead of automatically creating a follow-up.
pub(crate) fn route_major_deferral_to_owner_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    preserved_attentions: &mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
    input: &RouteMajorDeferral<'_>,
) -> Result<MajorDeferralRoute> {
    let execution = crate::query_execution(tx, input.execution_id)?
        .with_context(|| format!("unknown execution: {}", input.execution_id))?;
    let source_task = crate::query_task(tx, &execution.work_item_id)?
        .with_context(|| format!("unknown source work item: {}", execution.work_item_id))?;
    let origin_id = crate::chain_helpers::chain_root(tx, &source_task.id)?;
    let origin_task =
        crate::query_task(tx, &origin_id)?.with_context(|| format!("unknown originating work item: {origin_id}"))?;
    if origin_task.deleted_at.is_some() || origin_task.status.is_terminal() {
        return Ok(MajorDeferralRoute::OriginUnavailable);
    }

    crate::left_out_proposals::prepare_major(tx, input.execution_id, input.proposal_id)?;
    let incoming = MajorDeferralScope::from_declaration(
        input.proposal_id,
        input.execution_id,
        input.marker_line,
        input.summary,
        input.reason,
        input.detection,
    );

    if let Some(mut existing) = open_decision_for_origin(tx, &origin_task.id)? {
        merge_or_restate_scope(&mut existing, incoming);
        persist_merged_decision(tx, pending, &origin_task.id, &existing)?;
        return Ok(MajorDeferralRoute::Gated {
            question_id: existing.question_id,
        });
    }

    let other_open_worker_question: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open' AND COALESCE(question_kind, 'worker') = 'worker'
         )",
        [&origin_task.id],
        |row| row.get(0),
    )?;
    if other_open_worker_question {
        return Ok(MajorDeferralRoute::Queued {
            origin_task_id: origin_task.id,
        });
    }

    let mut question = build_owner_question(input.summary, input.reason, input.detection);
    crate::left_out_proposals::decorate_major(tx, &mut question, &[incoming])?;
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    question.validate_no_cli_instructions().map_err(anyhow::Error::msg)?;

    let now = crate::now_string();
    preserved_attentions.extend(crate::gatekeeper::clear_pending_gatekeeper_for_item_in_tx(
        tx,
        &origin_task.id,
        Some(input.execution_id),
        &now,
    )?);

    crate::task_status_audit::execute(
        tx,
        "major_deferred_scope_owner_gate",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
         SET status = 'blocked',
             blocked_reason = 'awaiting_operator_answer',
             blocked_detail = ?2,
             autostart = 0,
             last_status_actor = ?3,
             updated_at = ?4
         WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
        params![
            origin_task.id,
            question.text,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            now
        ],
    )?;
    crate::dispatch_admission::resolve_deliberate_park_attention(tx, &origin_task.id)?;

    let question_id = crate::next_id("oq");
    let question_json = serde_json::to_string(&question)?;
    tx.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification, question_kind)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open', NULL, ?6, 'S8_operator_question', 'worker')",
        params![
            question_id,
            origin_task.id,
            input.execution_id,
            input.proposal_id,
            question_json,
            now,
        ],
    )?;

    tx.execute(
        "INSERT INTO deferred_scope_owner_decisions
         (question_id, proposal_id, execution_id, source_task_id, origin_task_id, marker_line,
          summary, reason, deferred_count, target_count, requirement_revised, extra_scopes_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '[]', ?12)",
        params![
            question_id,
            input.proposal_id,
            input.execution_id,
            source_task.id,
            origin_task.id,
            input.marker_line,
            input.summary,
            input.reason,
            input.detection.counts.map(|c| c.deferred as i64),
            input.detection.counts.map(|c| c.target as i64),
            i64::from(input.detection.requirement_revised),
            now,
        ],
    )?;

    crate::stage_task_board_change(pending, tx, &origin_task.id)?;
    Ok(MajorDeferralRoute::Gated { question_id })
}

fn merge_or_restate_scope(existing: &mut MajorDeferralDecision, incoming: MajorDeferralScope) {
    let incoming_key = incoming.normalized_summary();
    if existing.primary_scope().normalized_summary() == incoming_key {
        existing.proposal_id = incoming.proposal_id;
        existing.execution_id = incoming.execution_id;
        existing.marker_line = incoming.marker_line;
        existing.summary = incoming.summary;
        existing.reason = incoming.reason;
        existing.deferred_count = incoming.deferred_count;
        existing.target_count = incoming.target_count;
        existing.requirement_revised =
            incoming.requirement_revised || existing.extra_scopes.iter().any(|scope| scope.requirement_revised);
        return;
    }
    if existing
        .extra_scopes
        .iter()
        .any(|scope| scope.normalized_summary() == incoming_key)
    {
        if let Some(extra) = existing
            .extra_scopes
            .iter_mut()
            .find(|scope| scope.normalized_summary() == incoming_key)
        {
            *extra = incoming;
        }
        existing.requirement_revised = existing.all_scopes().iter().any(|scope| scope.requirement_revised);
        return;
    }
    existing.extra_scopes.push(incoming);
    existing.requirement_revised = existing.all_scopes().iter().any(|scope| scope.requirement_revised);
}

pub(crate) fn refresh_candidate_question(
    conn: &Connection,
    pending: &mut PendingEvents,
    candidate_id: &str,
) -> Result<()> {
    for origin in crate::candidate_tasks::candidate_origins_in_tx(conn, candidate_id)? {
        if let Some(decision) = open_decision_for_origin(conn, &origin.chain_root_id)? {
            persist_merged_decision(conn, pending, &origin.chain_root_id, &decision)?;
        }
    }
    Ok(())
}

fn persist_merged_decision(
    tx: &Connection,
    pending: &mut PendingEvents,
    origin_task_id: &str,
    decision: &MajorDeferralDecision,
) -> Result<()> {
    let mut question = build_owner_question_for_scopes(&decision.all_scopes());
    crate::left_out_proposals::decorate_major(tx, &mut question, &decision.all_scopes())?;
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    question.validate_no_cli_instructions().map_err(anyhow::Error::msg)?;
    let question_json = serde_json::to_string(&question)?;
    let extra_json = serde_json::to_string(&decision.extra_scopes)?;
    let now = crate::now_string();
    tx.execute(
        "UPDATE operator_questions
         SET question_json = ?2
         WHERE id = ?1 AND status = 'open'",
        params![decision.question_id, question_json],
    )?;
    tx.execute(
        "UPDATE deferred_scope_owner_decisions
         SET proposal_id = ?2, execution_id = ?3, marker_line = ?4, summary = ?5, reason = ?6,
             deferred_count = ?7, target_count = ?8, requirement_revised = ?9, extra_scopes_json = ?10
         WHERE question_id = ?1",
        params![
            decision.question_id,
            decision.proposal_id,
            decision.execution_id,
            decision.marker_line,
            decision.summary,
            decision.reason,
            decision.deferred_count.map(|n| n as i64),
            decision.target_count.map(|n| n as i64),
            i64::from(decision.requirement_revised),
            extra_json,
        ],
    )?;
    crate::task_status_audit::execute(
        tx,
        "major_deferred_scope_owner_gate",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
         SET blocked_detail = ?2, last_status_actor = ?3, updated_at = ?4
         WHERE id = ?1 AND deleted_at IS NULL AND status = 'blocked'",
        params![
            origin_task_id,
            question.text,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            now
        ],
    )?;
    crate::stage_task_board_change(pending, tx, origin_task_id)?;
    Ok(())
}

fn open_decision_for_origin(conn: &Connection, origin_task_id: &str) -> Result<Option<MajorDeferralDecision>> {
    let question_id: Option<String> = conn
        .query_row(
            "SELECT d.question_id
             FROM deferred_scope_owner_decisions d
             JOIN operator_questions q ON q.id = d.question_id
             WHERE d.origin_task_id = ?1 AND q.status = 'open'
             LIMIT 1",
            [origin_task_id],
            |row| row.get(0),
        )
        .optional()?;
    match question_id {
        Some(id) => decision_for_question(conn, &id),
        None => Ok(None),
    }
}

fn parse_extra_scopes(raw: String) -> Vec<MajorDeferralScope> {
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Look up the durable decision record for `question_id`, if this question was
/// raised by the major deferred-scope owner gate.
pub(crate) fn decision_for_question(conn: &Connection, question_id: &str) -> Result<Option<MajorDeferralDecision>> {
    conn.query_row(
        "SELECT question_id, proposal_id, execution_id, source_task_id, origin_task_id, marker_line,
                summary, reason, deferred_count, target_count, requirement_revised, owner_choice,
                extra_scopes_json
         FROM deferred_scope_owner_decisions
         WHERE question_id = ?1",
        [question_id],
        |row| {
            Ok(MajorDeferralDecision {
                question_id: row.get(0)?,
                proposal_id: row.get(1)?,
                execution_id: row.get(2)?,
                source_task_id: row.get(3)?,
                origin_task_id: row.get(4)?,
                marker_line: row.get(5)?,
                summary: row.get(6)?,
                reason: row.get(7)?,
                deferred_count: row.get::<_, Option<i64>>(8)?.and_then(|v| u64::try_from(v).ok()),
                target_count: row.get::<_, Option<i64>>(9)?.and_then(|v| u64::try_from(v).ok()),
                requirement_revised: row.get::<_, i64>(10)? != 0,
                owner_choice: row.get(11)?,
                extra_scopes: parse_extra_scopes(row.get::<_, String>(12).unwrap_or_else(|_| "[]".to_owned())),
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// True when `work_item_id` currently has an open major deferred-scope owner
/// question awaiting a decision.
pub(crate) fn has_open_question_for_item(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM deferred_scope_owner_decisions d
             JOIN operator_questions q ON q.id = d.question_id
             WHERE d.origin_task_id = ?1 AND q.status = 'open'
         )",
        [work_item_id],
        |row| row.get(0),
    )?)
}

/// True when `work_item_id` or its chain root currently has an open major
/// deferred-scope owner question.
pub(crate) fn has_open_question_for_item_or_root(conn: &Connection, work_item_id: &str) -> Result<bool> {
    if has_open_question_for_item(conn, work_item_id)? {
        return Ok(true);
    }
    let root_id = crate::chain_helpers::chain_root(conn, work_item_id)?;
    if root_id != work_item_id {
        return has_open_question_for_item(conn, &root_id);
    }
    Ok(false)
}

/// Raise major deferrals that were recorded while another owner question was
/// open on `origin_task_id`. Call this from every path that closes a worker
/// question on the origin (answer, dismiss, withdrawal, dependency-edge
/// close), not only the answer path.
pub(crate) fn raise_pending_major_deferrals_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    origin_task_id: &str,
) -> Result<()> {
    let applied_ref = pending_major_deferral_ref(origin_task_id);
    let rows: Vec<(String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, execution_id, payload_json
             FROM worker_proposals
             WHERE kind = 'deferred_scope' AND state = 'applied' AND applied_ref = ?1
             ORDER BY created_at ASC, id ASC",
        )?;
        let mapped = stmt.query_map([&applied_ref], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut preserved_attentions = Vec::new();
    for (proposal_id, execution_id, payload_json) in rows {
        let payload: boss_protocol::DeferredScopeProposalPayload = match serde_json::from_str(&payload_json) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(
                    proposal_id,
                    origin_task_id,
                    ?err,
                    "pending major deferred-scope payload did not deserialize; leaving recorded"
                );
                continue;
            }
        };
        let Some(detection) = detect_major_deferral(&payload.summary, &payload.reason) else {
            continue;
        };
        let marker_line = payload.marker_line();
        match route_major_deferral_to_owner_in_tx(
            tx,
            pending,
            &mut preserved_attentions,
            &RouteMajorDeferral {
                execution_id: &execution_id,
                proposal_id: &proposal_id,
                marker_line: &marker_line,
                summary: &payload.summary,
                reason: &payload.reason,
                detection: &detection,
            },
        )? {
            MajorDeferralRoute::Gated { question_id } => {
                tx.execute(
                    "UPDATE worker_proposals SET applied_ref = ?2 WHERE id = ?1",
                    params![proposal_id, question_id],
                )?;
            }
            MajorDeferralRoute::Queued { .. } => {}
            MajorDeferralRoute::OriginUnavailable => {
                let followup = crate::left_out_proposals::file_major(
                    tx,
                    pending,
                    &execution_id,
                    &proposal_id,
                    &marker_line,
                    boss_protocol::LAST_STATUS_ACTOR_ENGINE,
                )?;
                tx.execute(
                    "UPDATE worker_proposals SET applied_ref = COALESCE(?2, applied_ref) WHERE id = ?1",
                    params![proposal_id, followup],
                )?;
            }
        }
    }
    Ok(())
}

/// Raise queued major deferrals for `work_item_id`'s chain root after a
/// worker question on that item has closed.
pub(crate) fn raise_pending_major_deferrals_after_question_close(
    conn: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
) -> Result<()> {
    let origin_id = crate::chain_helpers::chain_root(conn, work_item_id)?;
    raise_pending_major_deferrals_in_tx(conn, pending, &origin_id)?;
    crate::left_out_work::raise_leftover_in_tx(pending, conn, &origin_id, &now_string())
}

/// File a follow-up for every recorded remaining slice when a merge is about
/// to finish a card that still has an open major deferred-scope owner
/// question. Call this **before** the status write that withdraws the
/// question (`operator_questions_task_override`). After the origin is
/// terminal, [`raise_pending_major_deferrals_in_tx`] files follow-ups for
/// queued `pending-major-deferral:` rows via [`MajorDeferralRoute::OriginUnavailable`].
pub(crate) fn preserve_major_deferred_scope_on_merge_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
) -> Result<()> {
    let origin_id = crate::chain_helpers::chain_root(tx, work_item_id)?;
    let Some(decision) = open_decision_for_origin(tx, &origin_id)? else {
        return Ok(());
    };
    let mut first_followup_id = None;
    for scope in decision.all_scopes() {
        let followup = crate::left_out_proposals::file_major(
            tx,
            pending,
            &scope.execution_id,
            &scope.proposal_id,
            &scope.marker_line,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        )?;
        if first_followup_id.is_none() {
            first_followup_id = followup;
        }
    }
    tx.execute(
        "UPDATE deferred_scope_owner_decisions
         SET followup_task_id = COALESCE(followup_task_id, ?2)
         WHERE question_id = ?1",
        params![decision.question_id, first_followup_id],
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// True when `work_item_id` (or its chain root) currently has an open
    /// major deferred-scope owner question awaiting a decision.
    pub fn has_open_major_deferred_scope_question(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        has_open_question_for_item_or_root(&conn, work_item_id)
    }
}

/// Inputs for applying the owner's choice on a major deferred-scope question.
#[derive(bon::Builder)]
pub(crate) struct AnswerMajorDeferral<'a> {
    pub task: &'a Task,
    pub question: &'a OperatorQuestionView,
    pub decision: &'a MajorDeferralDecision,
    pub choice: &'a str,
    pub pr_checker: &'a dyn PrStateChecker,
    pub answered_at: DateTime<Utc>,
    pub restart_options: RestartOptions<'a>,
    pub attribution: crate::task_status_audit::WriteAttribution<'a>,
}

/// Apply the repo owner's choice on a major deferred-scope question.
pub(crate) fn answer_in_tx(
    pending: &mut PendingEvents,
    tx: &Transaction<'_>,
    input: AnswerMajorDeferral<'_>,
) -> Result<MajorDeferralAnswerEffect> {
    anyhow::ensure!(
        input.attribution.actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        "only the owner can answer a major deferred-scope decision"
    );

    let now = input.restart_options.now;
    let timestamp = boss_engine_utils::iso8601::format_epoch_iso8601(input.answered_at.timestamp());
    let mut effect = MajorDeferralAnswerEffect::default();
    let has_pr = input
        .task
        .pr_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|u| !u.is_empty());
    let scopes = input.decision.all_scopes();

    match input.choice {
        CHOICE_DO_THE_REST => {
            if crate::left_out_work::enabled(tx)? {
                for scope in &scopes {
                    if let Some(id) = crate::left_out_proposals::candidate_for_proposal(tx, &scope.proposal_id)? {
                        crate::candidate_review::retire_candidate_review_in_transaction(
                            pending,
                            tx,
                            &id,
                            &input.task.id,
                            "The owner chose to finish this work in this PR.",
                        )?;
                    }
                }
            }
            tx.execute(
                "UPDATE deferred_scope_owner_decisions
                 SET owner_choice = ?2, decided_at = ?3
                 WHERE question_id = ?1",
                params![input.decision.question_id, input.choice, now],
            )?;
            let mut block =
                crate::proposals::choice_block(input.question, input.choice, &timestamp, input.attribution.actor);
            block.push_str(
                "\nOwner instructed the worker to complete the remaining deferred scope in this PR under the same checks and limits.\n",
            );
            if has_pr {
                let description = format!("{}{block}", input.task.description);
                crate::description_guard::validate_description_update(&input.task.description, &description, false)?;
                let basis = input.attribution.basis("major_deferred_scope_do_the_rest");
                crate::task_status_audit::execute(
                    tx,
                    &basis,
                    input.attribution.actor,
                    "UPDATE tasks
                     SET description = ?2, status = 'in_review', blocked_reason = NULL,
                         blocked_detail = NULL, autostart = 0, last_status_actor = ?4, updated_at = ?3
                     WHERE id = ?1 AND deleted_at IS NULL",
                    params![input.task.id, description, now, input.attribution.actor],
                )?;
                crate::resolve_attention_kind_in_tx(
                    tx,
                    &input.task.id,
                    crate::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
                )?;
                let remaining = scopes
                    .iter()
                    .map(|scope| {
                        format!(
                            "- **Remaining scope:** {summary}\n  **Previous reason for deferring:** {reason}",
                            summary = scope.summary,
                            reason = scope.reason,
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let revision_brief = format!(
                    "The repo owner chose **{CHOICE_DO_THE_REST}** instead of deferring most of this deliverable.\n\n\
                     Complete the remaining deferred work in this pull request under the same checks and limits:\n\
                     {remaining}"
                );
                let revision_name = format!(
                    "Finish remaining scope: {}",
                    crate::workitems::truncate_chars(input.task.name.trim(), 80)
                );
                let revision = crate::revision_helpers::assert_parent_revisable_and_insert_as_actor_with_provenance(
                    pending,
                    tx,
                    CreateRevisionInput::builder()
                        .parent_task_id(input.task.id.clone())
                        .name(revision_name)
                        .description(revision_brief)
                        .autostart(!input.restart_options.suppress_start)
                        .created_via(format!(
                            "{CREATED_VIA_MAJOR_DEFERRED_SCOPE_CONTINUE_PREFIX}{}",
                            input.decision.question_id
                        ))
                        .maybe_effort_level(input.task.effort_level)
                        .build(),
                    input.pr_checker,
                    input.attribution.actor,
                    input.attribution.provenance,
                    boss_protocol::CreationTrigger::DeferredScope {
                        origin_work_item_id: input.task.id.clone(),
                        proposal_id: Some(input.decision.proposal_id.clone()),
                    },
                )?;
                crate::stage_task_board_change(pending, tx, &input.task.id)?;
                crate::stage_task_board_change(pending, tx, &revision.id)?;
                effect.minted_execution = !input.restart_options.suppress_start;
                effect.touched_work_item_ids.push(input.task.id.clone());
                effect.touched_work_item_ids.push(revision.id);
            } else {
                let restart = crate::pr_flow::question_restart::restart_after_answer_from(
                    pending,
                    tx,
                    input.task,
                    input.question,
                    &block,
                    input.restart_options,
                    input.attribution,
                )?;
                effect.minted_execution = restart.minted;
                effect.dispatch_work_item_id = restart.dispatch_work_item_id;
                effect.touched_work_item_ids.push(input.task.id.clone());
            }
        }
        CHOICE_SHIP_AND_FOLLOWUP => {
            let mut first_followup_id = None;
            for scope in &scopes {
                if let Some(id) = crate::left_out_proposals::file_major(
                    tx,
                    pending,
                    &scope.execution_id,
                    &scope.proposal_id,
                    &scope.marker_line,
                    input.attribution.actor,
                )? {
                    effect.touched_work_item_ids.push(id.clone());
                    if first_followup_id.is_none() {
                        first_followup_id = Some(id);
                    }
                }
            }
            tx.execute(
                "UPDATE deferred_scope_owner_decisions
                 SET owner_choice = ?2, followup_task_id = ?3, decided_at = ?4
                 WHERE question_id = ?1",
                params![input.decision.question_id, input.choice, first_followup_id, now],
            )?;
            let block =
                crate::proposals::choice_block(input.question, input.choice, &timestamp, input.attribution.actor);
            unblock_origin_after_shipping_choice(
                pending,
                tx,
                UnblockAfterShipping {
                    task: input.task,
                    block: &block,
                    has_pr,
                    persist_review_obligation: true,
                    basis_tag: "major_deferred_scope_ship_and_followup",
                    now,
                    attribution: input.attribution,
                },
            )?;
            effect.touched_work_item_ids.push(input.task.id.clone());
        }
        CHOICE_ACCEPT_PERMANENTLY => {
            for scope in &scopes {
                crate::left_out_proposals::drop_major(tx, pending, &scope.proposal_id, input.attribution.actor)?;
            }
            tx.execute(
                "UPDATE deferred_scope_owner_decisions
                 SET owner_choice = ?2, decided_at = ?3
                 WHERE question_id = ?1",
                params![input.decision.question_id, input.choice, now],
            )?;
            let mut block =
                crate::proposals::choice_block(input.question, input.choice, &timestamp, input.attribution.actor);
            block.push_str("\nReduced scope permanently accepted by the repo owner; no follow-up filed.\n");
            unblock_origin_after_shipping_choice(
                pending,
                tx,
                UnblockAfterShipping {
                    task: input.task,
                    block: &block,
                    has_pr,
                    persist_review_obligation: true,
                    basis_tag: "major_deferred_scope_accept_permanently",
                    now,
                    attribution: input.attribution,
                },
            )?;
            effect.touched_work_item_ids.push(input.task.id.clone());
        }
        other => anyhow::bail!("unexpected choice `{other}` for major deferred-scope decision"),
    }

    Ok(effect)
}

#[derive(bon::Builder)]
struct UnblockAfterShipping<'a> {
    task: &'a Task,
    block: &'a str,
    has_pr: bool,
    persist_review_obligation: bool,
    basis_tag: &'a str,
    now: &'a str,
    attribution: crate::task_status_audit::WriteAttribution<'a>,
}

fn unblock_origin_after_shipping_choice(
    pending: &mut PendingEvents,
    tx: &Transaction<'_>,
    input: UnblockAfterShipping<'_>,
) -> Result<()> {
    let description = format!("{}{}", input.task.description, input.block);
    crate::description_guard::validate_description_update(&input.task.description, &description, false)?;
    let has_live_execution =
        crate::query_latest_execution_for_work_item(tx, &input.task.id)?.is_some_and(|exec| exec.status.is_live());
    let next_status = if input.has_pr {
        "in_review"
    } else if has_live_execution {
        "active"
    } else {
        "todo"
    };
    let basis = input.attribution.basis(input.basis_tag);
    crate::task_status_audit::execute(
        tx,
        &basis,
        input.attribution.actor,
        "UPDATE tasks
         SET description = ?2, status = ?5, blocked_reason = NULL,
             blocked_detail = NULL, last_status_actor = ?4, updated_at = ?3
         WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
        params![
            input.task.id,
            description,
            input.now,
            input.attribution.actor,
            next_status
        ],
    )?;
    if next_status == "in_review" {
        crate::cascade_dependents_after_prereq_status_change(pending, tx, &input.task.id, next_status, input.now)?;
        if input.persist_review_obligation
            && let Some(pr_url) = input
                .task
                .pr_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
        {
            crate::review::review_batches::file_admission_deferred_attention_in_tx(tx, &input.task.id, pr_url)?;
        }
    }
    crate::stage_task_board_change(pending, tx, &input.task.id)?;
    Ok(())
}

#[cfg(test)]
#[path = "deferred_scope_owner_gate_tests.rs"]
mod tests;
