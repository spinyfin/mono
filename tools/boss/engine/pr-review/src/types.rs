//! Data model for the reviewer worker: PR context, review scope, findings,
//! and the `ReviewResult` structured output. See [`super`] for the module
//! role and output contract.

use boss_protocol::ReviewBatchPhase;
use serde::{Deserialize, Serialize};

use crate::supervisor_types::SupervisorSourceRole;

/// Authoritative PR metadata fetched from GitHub at reviewer-spawn time.
///
/// Pre-fetched before the reviewer worker starts so the reviewer prompt
/// contains the correct base/head SHAs and changed-file list upfront —
/// orientation context the reviewer receives before touching any files.
/// The reviewer workspace is already checked out to the PR head, so file
/// reads go directly against the working tree.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct PrReviewContext {
    /// GitHub PR number (the integer, e.g. `42` for `.../pull/42`).
    pub pr_number: u64,
    /// Full SHA of the base commit the PR is diffed against.
    pub base_sha: String,
    /// Full SHA of the PR's current HEAD commit. The reviewer workspace is
    /// checked out to this SHA, so `Read`/`cat`/`grep` on workspace files
    /// reflect the PR head directly.
    pub head_sha: String,
    /// Paths of every file changed by the PR, relative to the repo root.
    pub changed_files: Vec<String>,
    /// Full output of `gh pr diff` when the diff fits within the configured
    /// line threshold. `None` when the diff was too large to embed or could
    /// not be fetched. When `Some`, the reviewer prompt embeds it directly
    /// so the reviewer skips the `gh pr diff` tool call.
    pub diff_content: Option<String>,
    /// HEAD SHA this PR was at the end of the most recent completed
    /// reviewer pass, or `None` on a PR's first review (2026-07-01
    /// revision-review experiment). Lets the reviewer prioritise the delta
    /// since that pass — content it already accepted doesn't need
    /// re-litigating — while still reviewing the PR as a whole; see the
    /// prompt's "Reviewing a revision" section, which explicitly overrides
    /// diff-only scoping for whole-PR-state defects (e.g. a duplicated
    /// module tree spread across a diff's unchanged and changed hunks).
    pub last_reviewed_sha: Option<String>,
    /// Deterministic supersession-language hits found in the PR body, commit
    /// messages, or comments. Each entry is a rendered
    /// `term — snippet` line. When non-empty the reviewer prompt carries an
    /// authoritative block requiring a verified design-doc citation for each
    /// flagged claim. Populated by the caller (the spawn path scans the PR
    /// narrative); empty here by default.
    #[builder(default)]
    pub supersession_flags: Vec<String>,
    /// Deterministic both-parents deletion-tripwire result:
    /// files a merged parent added and this forward-port/merge resolution
    /// removed, rename/move-aware. Each entry is a rendered description line.
    /// When non-empty the reviewer prompt carries an authoritative,
    /// rationale-independent block: each removed surface must be raised as a
    /// gating `regression` finding unless a design-doc citation authorises it.
    /// Populated by the caller for conflict-resolution reviews; empty here by
    /// default.
    #[builder(default)]
    pub merged_parent_deletions: Vec<String>,
    /// Deterministic bare Boss work-item id (`T<n>`/`P<n>`) sweep hits from
    /// the PR's title, description, and added diff lines — a mechanical
    /// assist for the agent-isms "Boss-construct references" sub-rule. Each
    /// entry is a rendered `` `id` at location — "snippet" `` line. When
    /// non-empty the reviewer prompt carries a forced-disposition block
    /// requiring each hit be flagged or explicitly dismissed. Populated by
    /// the caller; empty here by default.
    #[builder(default)]
    pub boss_construct_refs: Vec<String>,
}

/// Which review rubric to apply to a PR.
///
/// The reviewer renders a scope-specific initial prompt so the rubric is
/// always appropriate to the PR's content — the code rubric (correctness,
/// regressions, architecture, tests) does not apply to a pure docs delivery.
///
/// Callers should use [`classify_changed_files`] to derive this from the
/// list of files in the PR diff, falling back to [`ReviewScope::Code`] when
/// the file list is unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewScope {
    /// Standard code PR — apply the full code rubric.
    Code,
    /// Docs-only PR (every changed file is a documentation file) — apply
    /// the light rubric (structure, completeness, required-sections) and
    /// skip the code rubric entirely.
    DocsOnly,
}

/// Severity of a review finding — drives the engine's revision-warrant
/// decision (design §3: any `critical`/`high`, or any `regression`,
/// creates a revision regardless of `revision_warranted`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingSeverity {
    Critical,
    High,
    Medium,
    Low,
}

impl ReviewFindingSeverity {
    /// Return the string label used in the prompt schema description.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

/// What kind of issue a finding represents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingCategory {
    /// Logic error, broken invariant, race condition, mishandled error.
    Correctness,
    /// Inadvertent deletion/regression — code dropped that was not the
    /// purpose of the PR (a live feature silently removed during a forward-port).
    Regression,
    /// Wrong layer, missed reuse, abstraction fights codebase conventions.
    Architecture,
    /// Style, naming, dead/confusing code, fails to match surroundings.
    Readability,
    /// Untested new behaviour, missing edge-case test.
    Tests,
    /// Boundary condition, nullability, concurrency, failure mode.
    #[serde(rename = "edgecase")]
    EdgeCase,
    /// New hand-rolled infrastructure (HTTP/API client, external-service
    /// wiring — endpoints, auth headers, version constants —, serialization
    /// helper, retry/backoff logic, utility module) that reimplements an
    /// equivalent already present elsewhere in the repo, instead of reusing
    /// or extracting a shared module. Forces a revision regardless of
    /// assigned severity (see [`passes_severity_gate`]) — the same
    /// treatment as [`Self::Regression`].
    Duplication,
    /// Undeclared deferral (brief asked for scope the diff doesn't deliver
    /// and no `[deferred-scope]` marker covers it), misdeclared deferral
    /// (prose "## Deferred" / "out of scope" language with no matching
    /// marker), or a malformed `[deferred-scope]` marker. Forces a revision
    /// regardless of assigned severity (see [`passes_severity_gate`]) — the
    /// same treatment as [`Self::Regression`] and [`Self::Duplication`].
    ///
    /// Does NOT apply to a deferred item that is manual, interactive, or
    /// display-requiring verification a headless worker cannot perform
    /// (live GUI runs, "spawn real workers and watch the app",
    /// screenshot-based checks, physical-device tests) — see the "Exception"
    /// paragraph in the code rubric ([`render_rubric_section`]). That carve-out
    /// is narrow: it covers infeasibility-for-a-headless-agent, not deferrals
    /// of work an agent could actually do.
    #[serde(rename = "deferred_scope")]
    DeferredScope,
    /// A code comment, PR title, or PR description that only makes sense to
    /// the agent that wrote it. In a code comment: narrates the historical
    /// lineage of a change ("we used to do X, but removed it because Y")
    /// instead of describing the current state of the code, references a
    /// Boss construct (a work item id, phase, chore, brief, or effort level
    /// — e.g. "implements phase 7 of the rollout"), or refers to the human directing
    /// Boss as "the operator" or to actors in general instead of stating the
    /// underlying reason directly. In a PR title/description: references a
    /// Boss construct or "the operator"/actor framing, same as above —
    /// **except** historical/narrative context ("previously X, this PR makes
    /// it Y") is expected and exempt in PR descriptions, since that is a
    /// description's normal job; the lineage restriction applies to code
    /// comments only. Forces a revision regardless of assigned severity (see
    /// [`passes_severity_gate`]) — the same treatment as [`Self::Regression`],
    /// [`Self::Duplication`], and [`Self::DeferredScope`].
    #[serde(rename = "agent_isms")]
    AgentIsms,
}

impl ReviewFindingCategory {
    /// The serialized (snake_case) name, matching the serde representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Correctness => "correctness",
            Self::Regression => "regression",
            Self::Architecture => "architecture",
            Self::Readability => "readability",
            Self::Tests => "tests",
            Self::EdgeCase => "edgecase",
            Self::Duplication => "duplication",
            Self::DeferredScope => "deferred_scope",
            Self::AgentIsms => "agent_isms",
        }
    }
}

/// Reviewer's confidence in a finding.
///
/// `Low` means "suggestion — apply at the revising worker's discretion;
/// this alone does not warrant a revision cycle".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingConfidence {
    High,
    Medium,
    Low,
}

/// A resolution other than a code change that a finding itself accepts as
/// satisfying it. Emitted by the review supervisor as a structured field, never
/// parsed out of the finding's prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingResolution {
    /// The finding is satisfied by the worker recording an explicit scope
    /// disposition with checkable evidence (`boss propose finding-disposition
    /// --disposition scope_disposition`), e.g. a deferral of work that an
    /// earlier PR already landed. The finding states the expected rationale in
    /// [`ReviewFinding::resolution_rationale`].
    ScopeDisposition,
}

impl ReviewFindingResolution {
    /// The serialized (snake_case) name, matching the serde representation and
    /// [`boss_protocol::FindingDisposition::ScopeDisposition`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ScopeDisposition => boss_protocol::SCOPE_DISPOSITION,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        (raw == boss_protocol::SCOPE_DISPOSITION).then_some(Self::ScopeDisposition)
    }
}

/// Error text when `required_resolution` and `resolution_rationale` disagree.
/// The field path is the caller's to prefix (e.g. `findings[0].resolution_rationale`).
pub fn resolution_fields_error(
    required_resolution: Option<ReviewFindingResolution>,
    resolution_rationale: Option<&str>,
) -> Option<&'static str> {
    match (required_resolution, resolution_rationale) {
        (Some(_), None) => Some(
            "is required when `required_resolution` is set: state the rationale the recorded disposition must give",
        ),
        (Some(_), Some(rationale)) if rationale.trim().is_empty() => {
            Some("must not be empty when `required_resolution` is set")
        }
        (None, Some(_)) => Some("must be omitted unless `required_resolution` is set"),
        (Some(_), Some(_)) | (None, None) => None,
    }
}

/// Whether recorded `evidence` cites the PR, commit, or `file:line` the
/// finding's `resolution_rationale` named. A `scope_disposition` is accepted
/// only when this is true, so checkable but unrelated evidence cannot resolve
/// the finding.
pub fn evidence_matches_resolution_rationale(evidence: &str, rationale: &str) -> bool {
    let rationale = rationale.trim();
    if rationale.is_empty() {
        return false;
    }
    let required = unique_longest_citations(rationale);
    if required.is_empty() {
        return evidence_reuses_rationale_span(evidence, rationale);
    }
    let haystack = evidence.to_ascii_lowercase();
    required
        .iter()
        .all(|cite| cite.iter().any(|form| haystack.contains(&form.to_ascii_lowercase())))
}

/// One required citation: evidence matches if it contains any listed form.
type Citation = Vec<String>;

fn unique_longest_citations(text: &str) -> Vec<Citation> {
    let mut found: Vec<Citation> = Vec::new();
    found.extend(github_ref_citations(text));
    found.extend(hash_ref_citations(text));
    found.extend(file_line_citations(text));
    found.extend(sha_citations(text));
    found.sort_by_key(|cite| std::cmp::Reverse(cite.iter().map(String::len).max().unwrap_or(0)));
    let mut kept = Vec::new();
    for cite in found {
        let forms_lower: Vec<String> = cite.iter().map(|form| form.to_ascii_lowercase()).collect();
        if kept.iter().any(|existing: &Citation| {
            existing.iter().any(|form| {
                forms_lower
                    .iter()
                    .any(|other| form.to_ascii_lowercase().contains(other))
            })
        }) {
            continue;
        }
        kept.push(cite);
    }
    kept
}

fn github_ref_citations(text: &str) -> Vec<Citation> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("github.com/") {
        let host_at = search_from + rel;
        let after_host = host_at + "github.com/".len();
        let Some((owner, rest)) = split_path_seg(&lower[after_host..]) else {
            search_from = after_host;
            continue;
        };
        let Some((repo, rest)) = split_path_seg(rest) else {
            search_from = after_host;
            continue;
        };
        let Some((kind, rest)) = split_path_seg(rest) else {
            search_from = after_host;
            continue;
        };
        if kind != "pull" && kind != "issues" && kind != "issue" {
            search_from = after_host;
            continue;
        }
        let number: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if number.len() < 2 {
            search_from = after_host;
            continue;
        }
        let url_form = format!("github.com/{owner}/{repo}/{kind}/{number}");
        out.push(vec![
            url_form,
            format!("{owner}/{repo}#{number}"),
            format!("{repo}#{number}"),
        ]);
        search_from = after_host;
    }
    out
}

fn split_path_seg(rest: &str) -> Option<(&str, &str)> {
    let end = rest.find(|c: char| c == '/' || c == '#' || c.is_whitespace() || c == ')' || c == ']' || c == '"')?;
    if end == 0 {
        return None;
    }
    let seg = &rest[..end];
    if !seg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    Some((seg, rest[end..].trim_start_matches('/')))
}

fn hash_ref_citations(text: &str) -> Vec<Citation> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'#' && i > 0 {
            let digits_from = i + 1;
            let mut digits_end = digits_from;
            while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
                digits_end += 1;
            }
            if digits_end - digits_from >= 2 {
                let mut start = i;
                while start > 0 {
                    let prev = bytes[start - 1];
                    if prev.is_ascii_alphanumeric() || matches!(prev, b'.' | b'_' | b'-' | b'/') {
                        start -= 1;
                    } else {
                        break;
                    }
                }
                if start < i {
                    let ident = &text[start..i];
                    if ident.chars().any(|c| c.is_ascii_alphabetic()) {
                        out.push(vec![format!("{ident}#{}", &text[digits_from..digits_end])]);
                    }
                }
            }
            i = digits_end.max(i + 1);
            continue;
        }
        i += 1;
    }
    out
}

fn file_line_citations(text: &str) -> Vec<Citation> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b':' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut line_end = i + 1;
            while line_end < bytes.len() && bytes[line_end].is_ascii_digit() {
                line_end += 1;
            }
            let mut start = i;
            while start > 0 {
                let prev = bytes[start - 1];
                if prev.is_ascii_alphanumeric() || matches!(prev, b'.' | b'_' | b'-' | b'/') {
                    start -= 1;
                } else {
                    break;
                }
            }
            let path = &text[start..i];
            if path.contains('.') && path.chars().any(|c| c.is_ascii_alphabetic()) {
                out.push(vec![format!("{path}:{}", &text[i + 1..line_end])]);
            }
            i = line_end;
            continue;
        }
        i += 1;
    }
    out
}

fn sha_citations(text: &str) -> Vec<Citation> {
    let mut out = Vec::new();
    for token in text.split(|c: char| !c.is_ascii_hexdigit()) {
        if (7..=40).contains(&token.len())
            && token.bytes().any(|b| b.is_ascii_alphabetic())
            && token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            out.push(vec![token.to_ascii_lowercase()]);
        }
    }
    out
}

fn evidence_reuses_rationale_span(evidence: &str, rationale: &str) -> bool {
    let haystack = collapse_ws(&evidence.to_ascii_lowercase());
    let needle = collapse_ws(&rationale.to_ascii_lowercase());
    if needle.is_empty() {
        return false;
    }
    if haystack.contains(&needle) {
        return true;
    }
    const MIN_SPAN: usize = 12;
    let chars: Vec<char> = needle.chars().collect();
    if chars.len() < MIN_SPAN {
        return false;
    }
    chars.windows(MIN_SPAN).any(|window| {
        let span: String = window.iter().collect();
        haystack.contains(&span)
    })
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A single actionable review finding.
///
/// Every finding must name a file and state concretely what to change.
/// Vague findings ("consider improving error handling") are not acceptable.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewFinding {
    pub severity: ReviewFindingSeverity,
    pub category: ReviewFindingCategory,
    /// File path relative to the repo root.
    pub file: String,
    /// Best-effort location within the file (function name, ~line, hunk).
    /// `None` when the finding applies to the file as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Short, scannable title (≤ 80 chars).
    pub title: String,
    /// Concrete description of the problem **and** what to change. Must be
    /// specific enough that the revising worker can act without guessing.
    pub detail: String,
    pub confidence: ReviewFindingConfidence,
    /// Stable id of the consolidated finding this was projected from, when it
    /// came from a supervisor verdict. `None` for legacy single-reviewer
    /// results and for verdicts stored before finding ids existed. Rendered
    /// into revision / follow-up descriptions so downstream work can key on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Leaf finding ids (or, for a post-merge verdict, the producing role) the
    /// supervisor merged into this finding. Empty when unknown (legacy).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub sources: Vec<String>,
    /// A non-code resolution this finding accepts as satisfying it. Set by the
    /// review supervisor only when the finding itself asks for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_resolution: Option<ReviewFindingResolution>,
    /// What a [`Self::required_resolution`] must say. Present exactly when
    /// `required_resolution` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_rationale: Option<String>,
}

/// The submitted report's coverage declaration. A reviewer must make both
/// what it inspected and the limits of its static analysis visible to the
/// supervising agent.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[serde(deny_unknown_fields)]
#[builder(on(String, into))]
pub struct ReviewCoverage {
    pub files_inspected: Vec<String>,
    pub files_omitted: Vec<String>,
    pub limitations: Vec<String>,
}

/// One static observation submitted by a review-batch leaf.
///
/// Unlike the legacy [`ReviewFinding`], this retains the evidence needed by a
/// supervisor to decide whether an observation should become a remediation.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[serde(deny_unknown_fields)]
#[builder(on(String, into))]
pub struct ReviewerReportFinding {
    /// Engine-assigned id, unique within its report (`<role>-<n>`, see
    /// [`leaf_finding_id`]). Never trusted from the model: it is overwritten
    /// by [`ReviewerReport::assign_finding_ids`] when a new report is accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub severity: ReviewFindingSeverity,
    pub category: ReviewFindingCategory,
    pub confidence: ReviewFindingConfidence,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    pub title: String,
    pub problem: String,
    pub impact: String,
    pub suggested_fix: String,
    pub static_evidence: String,
    /// Static reviewers must set this when a claim would require executing
    /// code, tests, generators, or formatters to establish conclusively.
    pub needs_runtime_verification: bool,
}

/// Structured report submitted by a member of a persisted review batch.
///
/// This is deliberately distinct from the legacy [`ReviewResult`]: a leaf
/// reports evidence only and never decides whether a revision is warranted.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[serde(deny_unknown_fields)]
#[builder(on(String, into))]
pub struct ReviewerReport {
    pub batch_id: String,
    pub pr_url: String,
    pub target_sha: String,
    pub phase: ReviewBatchPhase,
    pub summary: String,
    pub coverage: ReviewCoverage,
    pub findings: Vec<ReviewerReportFinding>,
}

impl ReviewerReport {
    /// Parse a report from the JSON body handed to `boss propose`.
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    /// Assign every finding its engine-owned id (`<role>-<n>`, 1-based, in
    /// report order), overwriting anything the model supplied. Ids derive
    /// only from `role` and position, so they are stable across reads of the
    /// same immutable stored report and unique within it by construction.
    pub fn assign_finding_ids(&mut self, role: SupervisorSourceRole) {
        for (index, finding) in self.findings.iter_mut().enumerate() {
            finding.id = Some(leaf_finding_id(role, index + 1));
        }
    }
}

/// The stable id of the `ordinal`-th (1-based) finding of `role`'s report.
/// The role is recoverable from the id via [`leaf_finding_role`].
pub fn leaf_finding_id(role: SupervisorSourceRole, ordinal: usize) -> String {
    format!("{}-{ordinal}", role.as_str())
}

/// The reviewer role encoded in a leaf finding id minted by
/// [`leaf_finding_id`], or `None` for any other string.
pub fn leaf_finding_role(id: &str) -> Option<SupervisorSourceRole> {
    let (role, ordinal) = id.rsplit_once('-')?;
    if ordinal.is_empty() || !ordinal.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    SupervisorSourceRole::parse(role)
}

/// First-class regression/deletion check — always present in `ReviewResult`.
///
/// `performed` must be `true`; the reviewer cannot skip the deletion check.
/// If it finds no regressions, it returns `suspected_deletions: []` with
/// `performed: true`.
///
/// `Default` (performed=false, suspected_deletions=[]) exists solely for
/// `#[serde(default)]` on `ReviewResult::regression_check`; it is not a
/// meaningful state for normal use.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RegressionCheck {
    /// Always `true`. The reviewer must always perform the deletion check.
    pub performed: bool,
    /// All `category = "regression"` findings extracted from `findings`.
    ///
    /// This field is **derived** by [`ReviewResult::from_json`] from
    /// `findings` entries where `category == Regression` and is never read
    /// from the JSON supplied by the reviewer (the reviewer always writes
    /// `suspected_deletions: []`). Skipping deserialization prevents a
    /// type-mismatch serde error when the reviewer fills the field with
    /// descriptive strings instead of `ReviewFinding` objects.
    #[serde(skip_deserializing, default)]
    pub suspected_deletions: Vec<ReviewFinding>,
}

/// Structured output emitted by the reviewer worker in a ```json fenced block
/// in its final message (design §3).
///
/// The engine completion handler extracts this JSON from the final message,
/// parses it, and applies the severity gate to decide whether to create a
/// revision on the producing task. `revision_warranted = false` with no
/// qualifying findings → PR proceeds to human Review unimpeded.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewResult {
    /// URL of the PR that was reviewed.
    pub pr_url: String,
    /// HEAD SHA of the PR at review time — used for no-op detection (design
    /// §8) and to guard against racing updates. Best-effort; the engine
    /// tolerates an empty string if `gh pr view` did not supply one.
    pub head_sha: String,
    /// One-paragraph overall assessment of the PR.
    pub summary: String,
    /// Whether the reviewer believes a revision is warranted. The engine
    /// additionally gates on its own severity threshold (any critical/high
    /// or any regression finding forces a revision regardless of this flag).
    pub revision_warranted: bool,
    /// All findings, ordered by severity (critical first, low last).
    pub findings: Vec<ReviewFinding>,
    /// First-class regression/deletion check — always present in well-formed
    /// reviewer output. Defaults to `{performed:false, suspected_deletions:[]}`
    /// if the field is absent or uses a different key (e.g. an older model
    /// using `deletion_check`) so the overall `ReviewResult` can still be
    /// extracted and the `findings`/`revision_warranted` fields honoured.
    #[serde(default)]
    pub regression_check: RegressionCheck,
}

impl ReviewResult {
    /// Parse a `ReviewResult` from a JSON string.
    ///
    /// After deserialization, `regression_check.suspected_deletions` is
    /// populated from `findings` entries where `category == Regression` so
    /// the field is always consistent with `findings` regardless of what the
    /// reviewer wrote in the JSON (the reviewer always emits `suspected_deletions: []`).
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let mut result: Self = serde_json::from_str(json)?;
        for (index, finding) in result.findings.iter().enumerate() {
            if let Some(msg) =
                resolution_fields_error(finding.required_resolution, finding.resolution_rationale.as_deref())
            {
                return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                    "findings[{index}].resolution_rationale {msg}"
                )));
            }
        }
        result.regression_check.suspected_deletions = result
            .findings
            .iter()
            .filter(|f| matches!(f.category, ReviewFindingCategory::Regression))
            .cloned()
            .collect();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn review_result_roundtrips_through_json() {
        let result = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".to_owned(),
            head_sha: "abc123def456".to_owned(),
            summary: "Overall the PR looks good with one regression.".to_owned(),
            revision_warranted: true,
            findings: vec![ReviewFinding {
                severity: ReviewFindingSeverity::High,
                category: ReviewFindingCategory::Regression,
                file: "tools/boss/engine/src/lib.rs".to_owned(),
                location: Some("fn init, ~L10".to_owned()),
                title: "Forward-port dropped the autostart feature".to_owned(),
                detail: "The autostart flag was removed in the conflict resolution; \
                         restore it."
                    .to_owned(),
                confidence: ReviewFindingConfidence::High,
                id: None,
                sources: vec![],
                required_resolution: None,
                resolution_rationale: None,
            }],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let json = serde_json::to_string(&result).expect("serializes");
        let parsed = ReviewResult::from_json(&json).expect("deserializes");
        assert_eq!(parsed.pr_url, result.pr_url);
        assert_eq!(parsed.head_sha, result.head_sha);
        assert!(parsed.revision_warranted);
        assert_eq!(parsed.findings.len(), 1);
        assert_eq!(parsed.findings[0].severity, ReviewFindingSeverity::High);
        assert_eq!(parsed.findings[0].category, ReviewFindingCategory::Regression);
        assert!(parsed.regression_check.performed);
    }

    #[test]
    fn review_result_empty_findings_deserializes() {
        let json = serde_json::json!({
            "pr_url": "https://github.com/org/repo/pull/7",
            "head_sha": "",
            "summary": "LGTM, no issues found.",
            "revision_warranted": false,
            "findings": [],
            "regression_check": {
                "performed": true,
                "suspected_deletions": []
            }
        });
        let result = ReviewResult::from_json(&json.to_string()).expect("deserializes");
        assert!(!result.revision_warranted);
        assert!(result.findings.is_empty());
        assert!(result.regression_check.performed);
    }

    #[test]
    fn reviewer_report_requires_runtime_verification_on_each_finding() {
        let report = serde_json::json!({
            "batch_id": "rvb_1",
            "pr_url": "https://github.com/org/repo/pull/7",
            "target_sha": "head_7",
            "phase": "pre_merge",
            "summary": "Static review found one possible defect.",
            "coverage": {
                "files_inspected": ["src/lib.rs"],
                "files_omitted": [],
                "limitations": []
            },
            "findings": [{
                "severity": "medium",
                "category": "correctness",
                "confidence": "medium",
                "file": "src/lib.rs",
                "title": "Runtime-dependent branch",
                "problem": "The branch depends on external state.",
                "impact": "It may select the wrong result.",
                "suggested_fix": "Add a deterministic state check.",
                "static_evidence": "The branch reads the state without validation.",
                "needs_runtime_verification": true
            }]
        });
        let parsed = ReviewerReport::from_json(&report.to_string()).expect("valid report");
        assert!(parsed.findings[0].needs_runtime_verification);

        let mut missing = report;
        missing["findings"][0]
            .as_object_mut()
            .expect("finding is an object")
            .remove("needs_runtime_verification");
        assert!(ReviewerReport::from_json(&missing.to_string()).is_err());
    }

    #[test]
    fn review_finding_severity_roundtrips_as_snake_case() {
        for (sev, expected) in [
            (ReviewFindingSeverity::Critical, "\"critical\""),
            (ReviewFindingSeverity::High, "\"high\""),
            (ReviewFindingSeverity::Medium, "\"medium\""),
            (ReviewFindingSeverity::Low, "\"low\""),
        ] {
            let json = serde_json::to_string(&sev).unwrap();
            assert_eq!(json, expected);
            let back: ReviewFindingSeverity = serde_json::from_str(&json).unwrap();
            assert_eq!(back, sev);
        }
    }

    #[test]
    fn review_finding_category_roundtrips_as_snake_case() {
        for (cat, expected) in [
            (ReviewFindingCategory::Correctness, "\"correctness\""),
            (ReviewFindingCategory::Regression, "\"regression\""),
            (ReviewFindingCategory::Architecture, "\"architecture\""),
            (ReviewFindingCategory::Readability, "\"readability\""),
            (ReviewFindingCategory::Tests, "\"tests\""),
            (ReviewFindingCategory::EdgeCase, "\"edgecase\""),
            (ReviewFindingCategory::Duplication, "\"duplication\""),
            (ReviewFindingCategory::DeferredScope, "\"deferred_scope\""),
            (ReviewFindingCategory::AgentIsms, "\"agent_isms\""),
        ] {
            let json = serde_json::to_string(&cat).unwrap();
            assert_eq!(json, expected);
            let back: ReviewFindingCategory = serde_json::from_str(&json).unwrap();
            assert_eq!(back, cat);
        }
    }

    /// A `ReviewResult` that omits `regression_check` entirely (e.g., a model
    /// that used the old `deletion_check` key) must still parse successfully.
    /// The `findings`/`revision_warranted` fields carry all the information the
    /// engine needs; silently discarding the whole review for a missing optional
    /// field is the failure mode where the field is omitted.
    #[test]
    fn review_result_parses_without_regression_check_field() {
        let json = serde_json::json!({
            "pr_url": "https://github.com/org/repo/pull/1",
            "head_sha": "abc",
            "summary": "Found a bug.",
            "revision_warranted": true,
            "findings": [
                {
                    "severity": "high",
                    "category": "correctness",
                    "file": "src/lib.rs",
                    "title": "Orphan tag leak",
                    "detail": "The tag is created before the push check.",
                    "confidence": "high"
                }
            ]
            // regression_check intentionally omitted — the omitted-field failure mode
        });
        let result =
            ReviewResult::from_json(&json.to_string()).expect("ReviewResult must parse even without regression_check");
        assert!(result.revision_warranted, "revision_warranted must be preserved");
        assert_eq!(result.findings.len(), 1, "findings must be preserved");
        assert!(
            !result.regression_check.performed,
            "missing regression_check defaults to performed=false"
        );
    }

    #[test]
    fn regression_check_performed_must_be_true_in_valid_result() {
        let json = serde_json::json!({
            "pr_url": "https://github.com/org/repo/pull/1",
            "head_sha": "abc",
            "summary": "ok",
            "revision_warranted": false,
            "findings": [],
            "regression_check": {
                "performed": true,
                "suspected_deletions": []
            }
        });
        let result = ReviewResult::from_json(&json.to_string()).unwrap();
        assert!(result.regression_check.performed);
    }

    /// Regression fixture for PR#1497: reviewer correctly identifies a
    /// regression but fills `suspected_deletions` with descriptive strings
    /// instead of `ReviewFinding` objects (because the prompt schema never
    /// showed the element shape). Previously `serde_json::from_str` rejected
    /// the ENTIRE `ReviewResult` with "invalid type: string, expected struct
    /// ReviewFinding", silently dropping the finding.
    ///
    /// After the fix (`#[serde(skip_deserializing)]` on `suspected_deletions`
    /// plus derivation from `findings` in `from_json`) the JSON must parse and
    /// `passes_severity_gate` must fire.
    #[test]
    fn suspected_deletions_string_array_accepted_and_derived_from_findings() {
        let json = serde_json::json!({
            "pr_url": "https://github.com/org/repo/pull/42",
            "head_sha": "abc123",
            "summary": "Found a regression — config exclude rule removed.",
            "revision_warranted": true,
            "findings": [
                {
                    "severity": "high",
                    "category": "regression",
                    "file": "CHECKS.yaml",
                    "title": "Config exclude rule dropped without replacement",
                    "detail": "The config_dir-scoped exclude_files rule was removed.",
                    "confidence": "high"
                }
            ],
            "regression_check": {
                "performed": true,
                // Reviewer emitted a string array — the string-array shape that
                // previously caused a serde type-mismatch rejection.
                "suspected_deletions": [
                    "config_dir-scoped exclude_files matching removed without replacement"
                ]
            }
        })
        .to_string();

        let result =
            ReviewResult::from_json(&json).expect("ReviewResult with string-array suspected_deletions must parse");
        assert!(result.revision_warranted, "revision_warranted must be preserved");
        assert_eq!(result.findings.len(), 1, "finding must be preserved");
        assert!(
            passes_severity_gate(&result),
            "high-severity regression must pass the severity gate",
        );
        // Engine derives suspected_deletions from the regression finding.
        assert_eq!(
            result.regression_check.suspected_deletions.len(),
            1,
            "engine must derive one suspected_deletion from the regression finding",
        );
        assert_eq!(
            result.regression_check.suspected_deletions[0].title,
            "Config exclude rule dropped without replacement",
        );
    }

    /// Deriving `suspected_deletions` from `findings` must work when there are
    /// no regression-category findings — the field stays empty.
    #[test]
    fn suspected_deletions_empty_when_no_regression_findings() {
        let json = serde_json::json!({
            "pr_url": "https://github.com/org/repo/pull/1",
            "head_sha": "abc",
            "summary": "ok",
            "revision_warranted": false,
            "findings": [
                {
                    "severity": "medium",
                    "category": "readability",
                    "file": "a.rs",
                    "title": "style nit",
                    "detail": "consider renaming",
                    "confidence": "low"
                }
            ],
            "regression_check": {"performed": true, "suspected_deletions": []}
        })
        .to_string();

        let result = ReviewResult::from_json(&json).expect("parses");
        assert!(
            result.regression_check.suspected_deletions.is_empty(),
            "no regression findings → suspected_deletions must be empty",
        );
    }

    fn report_with_findings(count: usize, model_supplied_id: Option<&str>) -> ReviewerReport {
        let finding = |ordinal: usize| {
            ReviewerReportFinding::builder()
                .maybe_id(model_supplied_id.map(str::to_owned))
                .severity(ReviewFindingSeverity::Low)
                .category(ReviewFindingCategory::Readability)
                .confidence(ReviewFindingConfidence::Low)
                .file("src/lib.rs")
                .title(format!("finding {ordinal}"))
                .problem("p")
                .impact("i")
                .suggested_fix("f")
                .static_evidence("e")
                .needs_runtime_verification(false)
                .build()
        };
        ReviewerReport::builder()
            .batch_id("rvb_1")
            .pr_url("https://github.com/org/repo/pull/7")
            .target_sha("head_7")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .summary("s")
            .coverage(
                ReviewCoverage::builder()
                    .files_inspected(Vec::<String>::new())
                    .files_omitted(Vec::<String>::new())
                    .limitations(Vec::<String>::new())
                    .build(),
            )
            .findings((1..=count).map(finding).collect())
            .build()
    }

    #[test]
    fn every_leaf_finding_gets_a_unique_engine_assigned_id() {
        // The model tried to claim the same id on every finding; it is ignored.
        let mut report = report_with_findings(3, Some("model-picked"));
        report.assign_finding_ids(SupervisorSourceRole::Codex);
        let ids: Vec<_> = report.findings.iter().map(|f| f.id.clone().unwrap()).collect();
        assert_eq!(ids, ["codex-1", "codex-2", "codex-3"]);
        report.assign_finding_ids(SupervisorSourceRole::Codex);
        assert_eq!(report.findings[0].id.as_deref(), Some("codex-1"));
        assert_eq!(leaf_finding_role("codex-3"), Some(SupervisorSourceRole::Codex));
        assert_eq!(leaf_finding_role("C1"), None);
        assert_eq!(leaf_finding_role("claude"), None);
        assert_eq!(leaf_finding_role("claude-"), None);
    }

    #[test]
    fn a_report_without_ids_still_deserializes() {
        let json = serde_json::to_string(&report_with_findings(1, None)).unwrap();
        assert!(!json.contains("\"id\""), "unassigned ids are not serialized: {json}");
        assert!(ReviewerReport::from_json(&json).is_ok());
    }

    #[test]
    fn review_result_requires_rationale_with_required_resolution() {
        let mut value = serde_json::json!({
            "pr_url": "https://github.com/org/repo/pull/1",
            "head_sha": "abc",
            "summary": "ok",
            "revision_warranted": true,
            "findings": [{
                "severity": "high",
                "category": "deferred_scope",
                "file": "src/lib.rs",
                "title": "Case left without a hunk",
                "detail": "Record that an earlier PR landed this.",
                "confidence": "high",
                "required_resolution": "scope_disposition"
            }],
            "regression_check": {"performed": true, "suspected_deletions": []}
        });
        let err = ReviewResult::from_json(&value.to_string()).expect_err("rationale is required");
        assert!(err.to_string().contains("resolution_rationale"), "{err}");

        value["findings"][0]["resolution_rationale"] = serde_json::json!("   ");
        let err = ReviewResult::from_json(&value.to_string()).expect_err("blank rationale");
        assert!(err.to_string().contains("must not be empty"), "{err}");

        value["findings"][0]["resolution_rationale"] = serde_json::json!("The hunk landed in mono#3780");
        let parsed = ReviewResult::from_json(&value.to_string()).expect("paired fields parse");
        assert_eq!(
            parsed.findings[0].required_resolution,
            Some(ReviewFindingResolution::ScopeDisposition)
        );
        assert_eq!(
            parsed.findings[0].resolution_rationale.as_deref(),
            Some("The hunk landed in mono#3780")
        );

        value["findings"][0]
            .as_object_mut()
            .unwrap()
            .remove("required_resolution");
        let err = ReviewResult::from_json(&value.to_string()).expect_err("rationale without resolution");
        assert!(err.to_string().contains("must be omitted"), "{err}");
    }

    #[test]
    fn evidence_must_cite_the_ref_named_in_the_resolution_rationale() {
        let rationale = "The hunk already landed in mono#3780";
        assert!(evidence_matches_resolution_rationale(
            "`git log` shows mono#3780 landed the hunk at src/lib.rs:42",
            rationale
        ));
        assert!(
            !evidence_matches_resolution_rationale("src/lib.rs:42 already guards null", rationale),
            "a checkable but unrelated cite must not satisfy the rationale"
        );
        assert!(!evidence_matches_resolution_rationale(
            "not done, leaving for later; see src/lib.rs:1",
            rationale
        ));
        assert!(evidence_matches_resolution_rationale(
            "https://github.com/spinyfin/mono/pull/3780 landed it",
            "already handled in https://github.com/spinyfin/mono/pull/3780"
        ));
        assert!(evidence_matches_resolution_rationale(
            "spinyfin/mono#3780 landed the hunk",
            "already handled in https://github.com/spinyfin/mono/pull/3780"
        ));
        assert!(evidence_matches_resolution_rationale(
            "the PR description already records the gap as intentionally deferred",
            "intentionally deferred; the PR description already records the gap"
        ));
        assert!(!evidence_matches_resolution_rationale(
            "not done, leaving for later",
            "intentionally deferred; the PR description already records the gap"
        ));
    }
}
