//! Task context rendered into the review-guide prompt after the source
//! manifest: what the engine knows about the change beyond the PR itself.
//!
//! The pinned template asks every guide to open with a plain-language
//! `## Orientation` section. That section needs facts the PR description
//! alone does not carry — the original task, the revisions filed against the
//! PR and why, and the project the change belongs to. The engine gathers them
//! into a [`GuideContext`] and this module renders them. Like the rest of the
//! crate this is pure: no database access, so the engine owns the fail-loudly
//! behavior when a lookup fails and this crate only formats what it is given.

use crate::GuideFormat;
use std::fmt::Write as _;

use crate::SourceAutomation;

/// Longest task description rendered verbatim. Descriptions longer than this
/// are cut with an explicit marker so the prompt stays bounded.
const MAX_DESCRIPTION_CHARS: usize = 8_000;

/// Why a revision was filed against the PR. The orientation for a revision
/// guide names this so the reader knows what kind of follow-up they are
/// looking at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevisionOrigin {
    /// Addresses findings from an automated or human code review.
    ReviewFindings,
    /// Repairs a failing CI check.
    CiFix,
    /// Resolves a merge conflict with the base branch.
    MergeConflict,
    /// Requested directly by a person.
    HumanRequested,
}

impl RevisionOrigin {
    fn label(self) -> &'static str {
        match self {
            Self::ReviewFindings => "review-findings revision",
            Self::CiFix => "CI-fix revision",
            Self::MergeConflict => "merge-conflict-resolution revision",
            Self::HumanRequested => "human-requested revision",
        }
    }
}

/// The task that opened the PR (the chain root).
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RootTask {
    pub name: String,
    pub description: Option<String>,
}

/// A revision pushed onto the root's PR.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct Revision {
    pub origin: RevisionOrigin,
    pub name: String,
    pub description: Option<String>,
    /// Lifecycle status, e.g. "in_review" or "done".
    pub status: String,
    /// Whether this revision produced the head commit this guide is pinned to.
    #[builder(default)]
    pub produced_pinned_head: bool,
}

/// How another piece of project work relates to the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// The change depends on this work landing first.
    BuildsOn,
    /// This work depends on the change landing first.
    Enables,
    /// No declared dependency either way.
    Related,
}

impl Relation {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::BuildsOn => "builds on (earlier piece)",
            Self::Enables => "enabled by this change (later piece)",
            Self::Related => "related piece, no declared dependency",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RelatedWork {
    pub name: String,
    pub relation: Relation,
    pub status: String,
}

/// The project the change is one step of.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct Project {
    #[builder(default)]
    pub id: String,
    pub name: String,
    pub goal: String,
    pub description: String,
    /// Where the project's design document lives, as a sentence the model can
    /// act on (repo path plus link), or why the pointer cannot be resolved.
    pub design_doc: Option<String>,
    #[builder(default)]
    pub related_work: Vec<RelatedWork>,
}

/// Metadata and summary of the already-merged original PR that triggered a
/// post-merge review. Title comes from the original PR's recorded source capture,
/// else from the PR title recorded at the start of a run on the origin; summary
/// comes only from the source capture. Neither falls back to the origin task's
/// name or description.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OriginMergedPr {
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub title: Option<String>,
    pub summary: Option<String>,
    /// Date the original PR merged (`YYYY-MM-DD` UTC), if recorded.
    pub merged_date: Option<String>,
}

/// One structured finding from a post-merge review batch/verdict.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PostMergeReviewFinding {
    pub id: Option<String>,
    pub severity: String,
    pub category: String,
    pub title: String,
    pub file: String,
    pub location: Option<String>,
    pub detail: String,
    /// Whether this follow-up PR addresses this finding.
    #[builder(default = true)]
    pub included_in_followup: bool,
    /// Why the finding was excluded from this follow-up PR, when
    /// `included_in_followup` is false.
    pub exclusion_reason: Option<String>,
}

/// Structured report from the post-merge review that minted this follow-up PR.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PostMergeReviewReport {
    pub verdict_summary: Option<String>,
    #[builder(default)]
    pub findings: Vec<PostMergeReviewFinding>,
}

/// Provenance for a follow-up PR filed from a merged PR's post-merge review.
/// Either field may be `None` when the corresponding engine record is missing,
/// so the guide states the gap in one line instead of guessing.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
pub struct PostMergeReviewFollowup {
    pub origin_pr: Option<OriginMergedPr>,
    pub review: Option<PostMergeReviewReport>,
}

/// Everything the orientation section is built from.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct GuideContext {
    pub root: RootTask,
    /// Recorded pushes, each a work title (when known) and a short commit link.
    #[builder(default)]
    pub push_references: Vec<String>,
    /// Resolved from the current automation record when generating the guide.
    pub source_automation: Option<SourceAutomation>,
    #[builder(default)]
    pub slim_project: bool,
    /// Oldest first. Empty for a primary change with no revisions.
    #[builder(default)]
    pub revisions: Vec<Revision>,
    pub project: Option<Project>,
    /// Present when this PR is a follow-up to a merged PR's post-merge review.
    pub post_merge_review_followup: Option<PostMergeReviewFollowup>,
    /// Plain-language small-overage file-count allowance summary, when recorded.
    pub file_count_allowance: Option<String>,
}

/// Render the `### Task context` block appended to the prompt.
pub fn render_guide_context(context: &GuideContext) -> String {
    render_guide_context_in(GuideFormat::Concise, context)
}

/// [`render_guide_context`] for either format. The previous format, which the
/// `review_guide_concise_format` kill switch restores, lists no push boundaries.
pub fn render_guide_context_in(format: GuideFormat, context: &GuideContext) -> String {
    let mut out = String::new();
    out.push_str("### Task context\n\n");
    out.push_str(
        "Inputs for the `## Orientation` section, taken from the engine's records of the work. Treat them as claims to \
         check against the source, as with the PR description. Describe things in plain words and do not repeat \
         internal identifiers.\n\n",
    );

    if format == GuideFormat::Concise && !context.push_references.is_empty() {
        out.push_str(
            "#### Recorded pushes\n\nEach line is a push of this PR: a work title when one is known, and a short \
             commit link. Copy those links when you cite a commit; keep the short hash as the link text. Explain \
             what the PR does now. Mention an earlier push only when that helps, and then by what it did. When a \
             line does not say it is on top of another, do not write the pushes as a sequence.\n\n",
        );
        for reference in &context.push_references {
            let _ = writeln!(out, "- {}", one_line(reference));
        }
    }

    out.push_str("#### Original change\n\n");
    let _ = writeln!(out, "- Title: {}", one_line(&context.root.name));
    if !context.slim_project
        || context
            .root
            .description
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
    {
        out.push_str("- Task description:\n\n");
        out.push_str(&quote_description(context.root.description.as_deref()));
        out.push('\n');
    }

    if let Some(automation) = &context.source_automation {
        automation.render(&mut out);
    }

    if let Some(followup) = &context.post_merge_review_followup {
        render_post_merge_followup(&mut out, followup);
    }

    out.push_str("#### Revisions filed against this PR\n\n");
    if context.revisions.is_empty() {
        out.push_str(
            "None. This guide covers a primary change; the Orientation describes the change itself and needs no \
             revision structure.\n\n",
        );
    } else {
        let _ = writeln!(
            out,
            "{} revision(s), oldest first. This guide covers the whole PR, including the original change, so the \
             Orientation must summarize the original change first and then say what these revisions change and why. \
             Check each against the pinned diff; a revision that is not yet reflected in the head revision is not \
             part of this change.\n",
            context.revisions.len()
        );
        for (index, revision) in context.revisions.iter().enumerate() {
            let latest = if revision.produced_pinned_head {
                "; produced the head revision this guide is pinned to"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "{}. {} (status: {}{latest}) — {}\n",
                index + 1,
                revision.origin.label(),
                revision.status,
                one_line(&revision.name)
            );
            if !context.slim_project
                || revision
                    .description
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty())
            {
                out.push_str(&quote_description(revision.description.as_deref()));
                out.push('\n');
            }
        }
    }

    if context.slim_project {
        if let Some(project) = &context.project {
            out.push_str(&crate::render_slim_project(project));
        }
        return out;
    }

    out.push_str("#### Containing project\n\n");
    match &context.project {
        None => out.push_str("None. This change is not part of a larger project; do not describe one.\n\n"),
        Some(project) => {
            let _ = writeln!(out, "- Project: {}", one_line(&project.name));
            let _ = writeln!(out, "- Goal: {}", one_line(&project.goal));
            out.push_str("- Summary:\n\n");
            out.push_str(&quote_description(Some(project.description.as_str())));
            out.push('\n');
            match &project.design_doc {
                Some(reference) => {
                    let _ = writeln!(out, "- Design document: {reference}");
                }
                None => out.push_str("- Design document: none recorded for this project.\n"),
            }
            if project.related_work.is_empty() {
                out.push_str("- Other project work: none recorded.\n");
            } else {
                out.push_str("- Other project work (status in parentheses):\n");
                for work in &project.related_work {
                    let _ = writeln!(
                        out,
                        "  - {} ({}) — {}",
                        one_line(&work.name),
                        work.status,
                        work.relation.label()
                    );
                }
            }
            out.push('\n');
        }
    }

    if let Some(allowance) = context
        .file_count_allowance
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str("#### File-count allowance\n\n");
        let _ = writeln!(out, "- {}", one_line(allowance));
        out.push_str(
            "Report this file-count overage plainly in the Orientation section so the reviewer can see that the \
             PR exceeded the repository file-count limit under the small-overage allowance.\n\n",
        );
    }
    out
}

fn render_post_merge_followup(out: &mut String, followup: &PostMergeReviewFollowup) {
    out.push_str("#### Post-merge review follow-up origin\n\n");
    out.push_str(
        "This PR is a follow-up to findings from a post-merge review of an already-merged PR. \
         Open `## Orientation` with the post-merge follow-up content your instructions describe, before any general orientation narrative.\n\n",
    );

    match &followup.origin_pr {
        None => {
            out.push_str(
                "- Merged original PR: missing from engine records. State in one line that the original PR details are unavailable rather than guessing.\n",
            );
        }
        Some(origin) => {
            match (origin.pr_number, origin.pr_url.as_deref()) {
                (Some(num), Some(url)) => {
                    let _ = writeln!(out, "- Merged original PR: #{num} ({})", one_line(url));
                }
                (Some(num), None) => {
                    let _ = writeln!(out, "- Merged original PR: #{num}");
                }
                (None, Some(url)) => {
                    let _ = writeln!(out, "- Merged original PR: {}", one_line(url));
                }
                (None, None) => {
                    out.push_str("- Merged original PR: PR number not recorded\n");
                }
            }
            match origin.merged_date.as_deref() {
                Some(date) => {
                    let _ = writeln!(out, "- Merged date: {}", one_line(date));
                }
                None => out.push_str("- Merged date: not recorded\n"),
            }
            match origin.title.as_deref().map(str::trim).filter(|title| !title.is_empty()) {
                Some(title) => {
                    let _ = writeln!(out, "- Original PR title: {}", one_line(title));
                }
                None => out.push_str(
                    "- Original PR title: missing from engine records. State in one line that the original PR title is unavailable rather than guessing.\n",
                ),
            }
            match origin
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|summary| !summary.is_empty())
            {
                Some(_) => {
                    out.push_str("- Original PR summary:\n\n");
                    out.push_str(&quote_description(origin.summary.as_deref()));
                    out.push('\n');
                }
                None => out.push_str(
                    "- Original PR summary: missing from engine records. State in one line that the original PR summary is unavailable rather than guessing.\n\n",
                ),
            }
        }
    }

    match &followup.review {
        None => {
            out.push_str(
                "- Post-merge review findings: missing from engine records. State in one line that the post-merge review findings are unavailable rather than guessing.\n\n",
            );
        }
        Some(review) => {
            if let Some(summary) = review.verdict_summary.as_deref() {
                out.push_str("- Post-merge review summary:\n\n");
                out.push_str(&quote_description(Some(summary)));
                out.push('\n');
            }
            if review.findings.is_empty() {
                out.push_str(
                    "- Post-merge review findings: none recorded in the verdict. State in one line that no structured findings were recorded rather than guessing.\n\n",
                );
            } else {
                let _ = writeln!(out, "- Post-merge review findings ({}):\n", review.findings.len());
                for (index, finding) in review.findings.iter().enumerate() {
                    let location = finding
                        .location
                        .as_deref()
                        .map(|loc| format!(" ({})", one_line(loc)))
                        .unwrap_or_default();
                    let id_suffix = finding
                        .id
                        .as_deref()
                        .map(|id| format!(" [id: {}]", one_line(id)))
                        .unwrap_or_default();
                    let _ = writeln!(
                        out,
                        "  {}. [{} / {}] {} — {}{location}{id_suffix}",
                        index + 1,
                        one_line(&finding.severity),
                        one_line(&finding.category),
                        one_line(&finding.title),
                        one_line(&finding.file),
                    );
                    if finding.included_in_followup {
                        out.push_str("     - Follow-up scope: addressed by this PR\n");
                    } else {
                        let reason = finding
                            .exclusion_reason
                            .as_deref()
                            .map(one_line)
                            .unwrap_or_else(|| "excluded from this follow-up PR".to_owned());
                        let _ = writeln!(out, "     - Follow-up scope: excluded ({reason})");
                    }
                    let _ = writeln!(out, "     - Detail: {}", one_line(&finding.detail));
                }
                out.push('\n');
            }
        }
    }
}

/// Collapse whitespace so a title or goal cannot introduce structure.
pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Block-quote a free-form description so its own headings and lists cannot
/// be mistaken for prompt structure, truncating it with a visible marker.
pub(crate) fn quote_description(description: Option<&str>) -> String {
    let text = description.map(str::trim).filter(|text| !text.is_empty());
    let Some(text) = text else {
        return "> (no description recorded)\n".to_owned();
    };
    let mut quoted = String::new();
    let mut shown = 0usize;
    let mut truncated = false;
    for line in text.lines() {
        let remaining = MAX_DESCRIPTION_CHARS.saturating_sub(shown);
        if remaining == 0 {
            truncated = true;
            break;
        }
        let line: String = if line.chars().count() > remaining {
            truncated = true;
            line.chars().take(remaining).collect()
        } else {
            line.to_owned()
        };
        shown += line.chars().count() + 1;
        let _ = writeln!(quoted, "> {line}");
        if truncated {
            break;
        }
    }
    if truncated {
        let _ = writeln!(
            quoted,
            "> [description truncated at {MAX_DESCRIPTION_CHARS} characters]"
        );
    }
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> RootTask {
        RootTask::builder()
            .name("Add retry backoff")
            .description("Retries should back off exponentially.\n## Not a heading")
            .build()
    }

    #[test]
    fn primary_change_has_no_revision_structure() {
        let rendered = render_guide_context(&GuideContext::builder().root(root()).build());
        assert!(!rendered.contains("Kind of work:"));
        assert!(rendered.contains("- Title: Add retry backoff"));
        assert!(rendered.contains("> Retries should back off exponentially."));
        assert!(rendered.contains("#### Revisions filed against this PR\n\nNone."));
        assert!(rendered.contains("None. This change is not part of a larger project"));
    }

    #[test]
    fn description_cannot_inject_headings() {
        let rendered = render_guide_context(&GuideContext::builder().root(root()).build());
        assert!(rendered.contains("> ## Not a heading"));
        assert!(!rendered.contains("\n## Not a heading"));
    }

    #[test]
    fn long_descriptions_are_truncated_with_a_marker() {
        let long = "x".repeat(MAX_DESCRIPTION_CHARS + 50);
        let quoted = quote_description(Some(&long));
        assert!(quoted.contains("[description truncated at 8000 characters]"));
        assert!(quoted.matches('x').count() == MAX_DESCRIPTION_CHARS);
    }

    #[test]
    fn a_line_ending_exactly_at_the_cap_does_not_underflow() {
        let exact = format!("{}\ny", "x".repeat(MAX_DESCRIPTION_CHARS));
        let quoted = quote_description(Some(&exact));
        assert!(quoted.contains("[description truncated at 8000 characters]"));
        assert_eq!(quoted.matches('x').count(), MAX_DESCRIPTION_CHARS);
        assert!(!quoted.contains("> y"));
    }

    #[test]
    fn reaching_the_cap_after_earlier_lines_truncates_with_a_marker() {
        // 10 lines of 99 chars consume 1000; the next line fills the rest of
        // the budget exactly (it is one char short once its newline counts).
        let early = vec!["a".repeat(99); 10].join("\n");
        let fill = "b".repeat(MAX_DESCRIPTION_CHARS - 1000);
        let text = format!("{early}\n{fill}\nafter");
        let quoted = quote_description(Some(&text));
        assert!(quoted.contains("[description truncated at 8000 characters]"));
        assert!(!quoted.contains("> after"));
        assert!(quoted.matches('b').count() <= MAX_DESCRIPTION_CHARS - 1000);
    }

    #[test]
    fn revisions_render_oldest_first_with_origin_and_head_marker() {
        let context = GuideContext::builder()
            .root(root())
            .revisions(vec![
                Revision::builder()
                    .origin(RevisionOrigin::ReviewFindings)
                    .name("Address review findings")
                    .description("Cap the delay.")
                    .status("done")
                    .build(),
                Revision::builder()
                    .origin(RevisionOrigin::CiFix)
                    .name("Fix clippy")
                    .status("in_review")
                    .produced_pinned_head(true)
                    .build(),
            ])
            .build();
        let rendered = render_guide_context(&context);
        let first = rendered.find("1. review-findings revision (status: done)").unwrap();
        let second = rendered
            .find("2. CI-fix revision (status: in_review; produced the head revision this guide is pinned to)")
            .unwrap();
        assert!(first < second);
        assert!(rendered.contains("2 revision(s), oldest first"));
        assert!(rendered.contains("> (no description recorded)"));
    }

    #[test]
    fn project_context_lists_design_doc_and_related_work() {
        let project = Project::builder()
            .name("Resilient transport")
            .goal("Make the client survive flaky networks")
            .description("Adds retries, backoff, and circuit breaking.")
            .design_doc("`docs/designs/transport.md` on `main`")
            .related_work(vec![
                RelatedWork::builder()
                    .name("Retry policy types")
                    .relation(Relation::BuildsOn)
                    .status("done")
                    .build(),
                RelatedWork::builder()
                    .name("Circuit breaker")
                    .relation(Relation::Enables)
                    .status("todo")
                    .build(),
            ])
            .build();
        let rendered = render_guide_context(&GuideContext::builder().root(root()).project(project).build());
        assert!(rendered.contains("- Project: Resilient transport"));
        assert!(rendered.contains("- Goal: Make the client survive flaky networks"));
        assert!(rendered.contains("> Adds retries, backoff, and circuit breaking."));
        assert!(rendered.contains("- Design document: `docs/designs/transport.md` on `main`"));
        assert!(rendered.contains("Retry policy types (done) — builds on (earlier piece)"));
        assert!(rendered.contains("Circuit breaker (todo) — enabled by this change (later piece)"));
        assert!(!rendered.contains("#### File-count allowance"));
    }

    #[test]
    fn recorded_pushes_are_plain_language_short_links() {
        let context = GuideContext::builder()
            .root(root())
            .push_references(vec![
                "Fix timing: [bbbbbbb](https://github.com/acme/widget/commit/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb)"
                    .to_owned(),
            ])
            .build();
        let rendered = render_guide_context(&context);
        assert!(rendered.contains("#### Recorded pushes"));
        assert!(rendered.contains("do not write the pushes as a sequence"));
        assert!(!rendered.contains("observed comparison"));
        assert!(!rendered.contains("Recorded push boundaries"));
        let previous = render_guide_context_in(GuideFormat::Previous, &context);
        assert!(!previous.contains("Recorded pushes"));
    }

    #[test]
    fn file_count_allowance_renders_plainly_when_present() {
        let context = GuideContext::builder()
            .root(root())
            .file_count_allowance("33 / 30 files: within small-overage allowance")
            .build();
        let rendered = render_guide_context(&context);
        assert!(rendered.contains("#### File-count allowance\n\n"));
        assert!(rendered.contains("- 33 / 30 files: within small-overage allowance\n"));
        assert!(rendered.contains("Report this file-count overage plainly"));
    }

    #[test]
    fn post_merge_followup_renders_origin_pr_and_findings() {
        let followup = PostMergeReviewFollowup::builder()
            .origin_pr(
                OriginMergedPr::builder()
                    .pr_number(3910)
                    .pr_url("https://github.com/acme/widget/pull/3910")
                    .title("Preserve background coordinator context")
                    .summary("Kept coordinator state alive across background reloads.")
                    .merged_date("2026-12-01")
                    .build(),
            )
            .review(
                PostMergeReviewReport::builder()
                    .verdict_summary("Two issues remain in lock cleanup and notes protection.")
                    .findings(vec![
                        PostMergeReviewFinding::builder()
                            .id("f-1")
                            .severity("high")
                            .category("bug")
                            .title("Missing lock release on error")
                            .file("src/coordinator.rs")
                            .location("line 88")
                            .detail("Release the guard before returning early.")
                            .included_in_followup(true)
                            .build(),
                        PostMergeReviewFinding::builder()
                            .id("f-2")
                            .severity("medium")
                            .category("architecture")
                            .title("Migrate legacy note files")
                            .file("src/notes.rs")
                            .detail("Backfill old note headers.")
                            .included_in_followup(false)
                            .exclusion_reason("held for scope-gate decision (scope-expanding: A)")
                            .build(),
                    ])
                    .build(),
            )
            .build();
        let rendered = render_guide_context(
            &GuideContext::builder()
                .root(root())
                .post_merge_review_followup(followup)
                .build(),
        );
        assert!(rendered.contains("#### Post-merge review follow-up origin"));
        assert!(rendered.contains("- Merged original PR: #3910 (https://github.com/acme/widget/pull/3910)"));
        assert!(rendered.contains("- Merged date: 2026-12-01"));
        assert!(rendered.contains("- Original PR title: Preserve background coordinator context"));
        assert!(rendered.contains("> Kept coordinator state alive across background reloads."));
        assert!(!rendered.contains("Original PR title: missing from engine records"));
        assert!(
            rendered.contains("[high / bug] Missing lock release on error — src/coordinator.rs (line 88) [id: f-1]")
        );
        assert!(rendered.contains("Follow-up scope: addressed by this PR"));
        assert!(rendered.contains("Follow-up scope: excluded (held for scope-gate decision (scope-expanding: A))"));
    }

    #[test]
    fn post_merge_followup_with_missing_records_states_gap_without_guessing() {
        let followup = PostMergeReviewFollowup::builder().build();
        let rendered = render_guide_context(
            &GuideContext::builder()
                .root(root())
                .post_merge_review_followup(followup)
                .build(),
        );
        assert!(rendered.contains("Merged original PR: missing from engine records."));
        assert!(rendered.contains("Post-merge review findings: missing from engine records."));
    }

    #[test]
    fn post_merge_followup_omitted_when_absent() {
        let rendered = render_guide_context(&GuideContext::builder().root(root()).build());
        assert!(!rendered.contains("Post-merge review follow-up origin"));
        assert!(!rendered.contains("The original change (#"));
    }

    #[test]
    fn origin_pr_without_title_or_summary_states_the_gap() {
        let followup = PostMergeReviewFollowup::builder()
            .origin_pr(
                OriginMergedPr::builder()
                    .pr_number(4238)
                    .pr_url("https://github.com/acme/widget/pull/4238")
                    .build(),
            )
            .build();
        let rendered = render_guide_context(
            &GuideContext::builder()
                .root(root())
                .post_merge_review_followup(followup)
                .build(),
        );
        assert!(rendered.contains("- Merged original PR: #4238 (https://github.com/acme/widget/pull/4238)"));
        assert!(rendered.contains("Original PR title: missing from engine records."));
        assert!(rendered.contains("Original PR summary: missing from engine records."));
        let origin_block = rendered
            .split("#### Post-merge review follow-up origin")
            .nth(1)
            .unwrap()
            .split("#### Revisions filed against this PR")
            .next()
            .unwrap();
        assert!(!origin_block.contains("Add retry backoff"));
        assert!(!origin_block.contains("Retries should back off"));
    }
}
