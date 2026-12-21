//! Classify review findings that target a PR's title or description, verify
//! that published text actually changed, and render post-merge follow-up
//! briefs that match that classification.
//!
//! Title and description findings cannot be fixed by a new source PR. A
//! follow-up whose findings are all of that kind must tell the worker to
//! edit the merged origin PR and must not demand a code change.

use crate::render::{
    REVISION_CLOSE_SENTENCE, REVISION_HARD_RULE_HEADING, ReviewOrigin, append_rendered_findings,
    render_post_merge_followup_provenance, render_revision_instructions,
};
use crate::types::ReviewResult;

/// How a follow-up's findings split between origin-PR metadata and source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrMetadataFindingClass {
    /// Every finding names `PR description` or `PR title`.
    DescriptionOnly,
    /// At least one metadata finding and at least one source finding.
    Mixed,
    /// No metadata findings, or no parseable finding files (conservative:
    /// still require a follow-up PR).
    CodeOnly,
}

/// `true` when a finding's **File:** line is the PR title or description
/// rather than a repository path. Comparison is case-insensitive.
pub fn is_pr_metadata_file(file: &str) -> bool {
    matches!(file.trim().to_ascii_lowercase().as_str(), "pr description" | "pr title")
}

/// Classify a set of finding file labels.
pub fn classify_finding_files<I, S>(files: I) -> PrMetadataFindingClass
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut saw_meta = false;
    let mut saw_code = false;
    let mut saw_any = false;
    for file in files {
        saw_any = true;
        if is_pr_metadata_file(file.as_ref()) {
            saw_meta = true;
        } else {
            saw_code = true;
        }
    }
    match (saw_any, saw_meta, saw_code) {
        (true, true, false) => PrMetadataFindingClass::DescriptionOnly,
        (true, true, true) => PrMetadataFindingClass::Mixed,
        _ => PrMetadataFindingClass::CodeOnly,
    }
}

/// Classify structured review findings by their `file` field.
pub fn classify_review_result_findings(result: &ReviewResult) -> PrMetadataFindingClass {
    classify_finding_files(result.findings.iter().map(|finding| finding.file.as_str()))
}

/// Classify findings rendered into a revision / follow-up description.
///
/// Uses each `### [severity]` section's `**File:**` line, including
/// sections that omit `**Finding id:**` (legacy post-merge briefs).
pub fn classify_description_findings(description: &str) -> PrMetadataFindingClass {
    classify_finding_files(finding_sections(description).into_iter().map(|section| section.file))
}

/// Title plus body text of description/title findings in a rendered brief,
/// used to collect quoted spans that must disappear from the origin PR.
pub fn metadata_finding_texts_from_description(description: &str) -> Vec<String> {
    finding_sections(description)
        .into_iter()
        .filter(|section| is_pr_metadata_file(&section.file))
        .map(|section| section.text)
        .collect()
}

/// Title plus body text of description/title findings on a [`ReviewResult`].
pub fn metadata_finding_texts_from_result(result: &ReviewResult) -> Vec<String> {
    result
        .findings
        .iter()
        .filter(|finding| is_pr_metadata_file(&finding.file))
        .map(|finding| format!("{}\n{}", finding.title, finding.detail))
        .collect()
}

/// Double-quoted spans of at least 8 inner characters. Short quotes are
/// ignored so words like `"the"` do not become verification requirements.
pub fn quoted_spans(text: &str) -> Vec<String> {
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        let inner = &after[..end];
        if inner.len() >= 8 {
            spans.push(inner.to_owned());
        }
        rest = &after[end + 1..];
    }
    spans
}

/// Why origin-PR text did not count as a verified edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrMetadataEditRefusal {
    /// Title and body are byte-identical to the reviewed snapshot.
    Unchanged,
    /// A quoted span from a finding that appeared in the reviewed text is
    /// still present in the published title or body.
    QuotedTextStillPresent(String),
}

/// Confirm the origin PR's published title/body changed since review, and
/// that quoted offending wording which appeared in the reviewed text is gone.
///
/// Quotes that were not in the reviewed text are treated as replacement
/// wording and do not need to vanish.
pub fn verify_pr_metadata_edit(
    reviewed_title: &str,
    reviewed_body: &str,
    current_title: &str,
    current_body: &str,
    finding_texts: &[String],
) -> Result<(), PrMetadataEditRefusal> {
    let reviewed = format!("{reviewed_title}\n{reviewed_body}");
    let current = format!("{current_title}\n{current_body}");
    if current == reviewed {
        return Err(PrMetadataEditRefusal::Unchanged);
    }
    for text in finding_texts {
        for span in quoted_spans(text) {
            if reviewed.contains(&span) && current.contains(&span) {
                return Err(PrMetadataEditRefusal::QuotedTextStillPresent(span));
            }
        }
    }
    Ok(())
}

/// Work-item description for a post-merge-review follow-up.
///
/// Description-only findings tell the worker to edit the origin PR and how
/// to record completion. Mixed findings keep the follow-up PR requirement
/// for source work and still instruct an origin-PR edit for metadata
/// findings. Code-only findings keep the historical provenance-plus-revision
/// concatenation.
pub fn render_post_merge_followup_brief(
    result: &ReviewResult,
    origin: ReviewOrigin,
    origin_pr_url: &str,
    metadata_followup_completion: bool,
) -> String {
    if !metadata_followup_completion {
        let mut instructions = render_post_merge_followup_provenance(origin_pr_url);
        instructions.push_str(&render_revision_instructions(result, origin));
        return instructions;
    }
    match classify_review_result_findings(result) {
        PrMetadataFindingClass::DescriptionOnly => {
            render_description_only_followup_brief(result, origin, origin_pr_url)
        }
        PrMetadataFindingClass::Mixed => render_mixed_followup_brief(result, origin, origin_pr_url),
        PrMetadataFindingClass::CodeOnly => {
            let mut instructions = render_post_merge_followup_provenance(origin_pr_url);
            instructions.push_str(&render_revision_instructions(result, origin));
            instructions
        }
    }
}

fn render_description_only_followup_brief(result: &ReviewResult, origin: ReviewOrigin, origin_pr_url: &str) -> String {
    let mut out = format!(
        "**Provenance:** these findings were found in post-merge review of {origin_pr_url}.\n\
         \n\
         Automated PR review of {} found {} finding(s) requiring attention.\n\
         {REVISION_CLOSE_SENTENCE}\n\
         \n\
         ## {REVISION_HARD_RULE_HEADING}\n\
         \n\
         These findings are about the merged PR's title or description. They are \
         resolved by editing that PR. Do not change source, and do not open a follow-up PR.\n\
         \n\
         Do this:\n\
         \n\
         1. Read the merged PR: `gh pr view {origin_pr_url}`.\n\
         2. Edit its title and/or body so every finding below is addressed: \
            `gh pr edit {origin_pr_url}` (or `gh pr edit <n> --repo <owner/repo> \
            --body-file <path>` / `--title ...`).\n\
         3. Confirm the published text changed and that any quoted offending wording \
            is gone: `gh pr view {origin_pr_url} --json title,body`.\n\
         4. Do not open a new PR. An empty or cosmetic follow-up PR is forbidden.\n\
         5. Declare completion with `\"$BOSS_BIN\" propose done --outcome \
            no-changes-needed --summary \"<what you changed on the merged PR>\"`. \
            The engine verifies the published title and body against the reviewed \
            text before accepting that declaration. `\"$BOSS_BIN\" propose done \
            --outcome delivered` is also accepted when that same verification \
            succeeds and this follow-up has no new PR.\n\
         \n\
         The following are FORBIDDEN — they do NOT count as addressing a finding:\n\
         \n\
         - Filing a follow-up task or issue in lieu of editing the merged PR.\n\
         - Opening a new PR with no source change.\n\
         - Declaring completion while the published title and body are unchanged.\n\
         - Leaving quoted offending wording in the merged PR.\n\
         \n\
         **If a finding genuinely cannot be fixed**, declare the run blocked with a \
         question. Do not silently skip it.\n\
         \n",
        origin.describe(),
        result.findings.len()
    );
    append_rendered_findings(&mut out, result);
    out
}

fn render_mixed_followup_brief(result: &ReviewResult, origin: ReviewOrigin, origin_pr_url: &str) -> String {
    let mut out = render_post_merge_followup_provenance(origin_pr_url);
    out.push_str(&format!(
        "Automated PR review of {} found {} finding(s) requiring attention.\n\
         {REVISION_CLOSE_SENTENCE}\n\
         \n\
         ## {REVISION_HARD_RULE_HEADING}\n\
         \n\
         Findings whose **File:** is `PR description` or `PR title` are resolved by \
         editing the merged PR with `gh pr edit {origin_pr_url}`. They do not require \
         a source change.\n\
         \n\
         Every other finding still requires a real code change in this follow-up's PR. \
         Do not declare `no-changes-needed`: the code findings still need a PR.\n\
         \n\
         The following are FORBIDDEN — they do NOT count as addressing a source finding:\n\
         \n\
         - Filing a follow-up task or issue in lieu of fixing the finding.\n\
         - Leaving a `TODO`, `FIXME`, `Phase N`, \"wire this later\", or similar\n\
           deferral comment and calling the finding done.\n\
         - Acknowledging the finding in a comment or PR description without making\n\
           the substantive code change it requires.\n\
         - Marking the follow-up complete while a source finding's core work is unaddressed.\n\
         - Leaving the merged PR's title or description unchanged while a metadata \
           finding remains.\n\
         \n\
         The PR description you open for this follow-up MUST state explicitly that these \
         findings were identified during a post-merge review of {origin_pr_url}, with a link \
         to that PR, so a reader of the follow-up PR can tell where it came from. For example: \
         \"Found in post-merge review of {origin_pr_url}.\"\n\
         \n",
        origin.describe(),
        result.findings.len()
    ));
    append_rendered_findings(&mut out, result);
    out
}

struct FindingSection {
    file: String,
    text: String,
}

fn finding_sections(description: &str) -> Vec<FindingSection> {
    let mut sections = Vec::new();
    let mut title = String::new();
    let mut file = String::new();
    let mut detail = String::new();
    let mut in_finding = false;

    let flush = |sections: &mut Vec<FindingSection>, title: &str, file: &str, detail: &str| {
        if title.is_empty() && file.is_empty() {
            return;
        }
        sections.push(FindingSection {
            file: file.to_owned(),
            text: format!("{title}\n{detail}"),
        });
    };

    for raw_line in description.lines() {
        let line = raw_line.trim_end();
        if let Some(rest) = line.strip_prefix("### [") {
            if in_finding {
                flush(&mut sections, &title, &file, detail.trim());
            }
            title = rest
                .find(']')
                .map(|end| rest[end + 1..].trim().to_owned())
                .unwrap_or_default();
            file.clear();
            detail.clear();
            in_finding = true;
            continue;
        }
        if line.starts_with("**Review summary:**") {
            break;
        }
        if !in_finding {
            continue;
        }
        if let Some(rest) = line.strip_prefix("**File:**")
            && let Some(start) = rest.find('`')
            && let Some(end) = rest[start + 1..].find('`')
        {
            file = rest[start + 1..start + 1 + end].trim().to_owned();
            continue;
        }
        if line.starts_with("**Finding id:**")
            || line.starts_with("**Sources:**")
            || line.starts_with("**Required resolution:**")
            || line.starts_with("**Resolution rationale:**")
            || line.starts_with("**Category:**")
            || line.starts_with("**Confidence:**")
        {
            continue;
        }
        if !line.is_empty() {
            detail.push_str(line);
            detail.push('\n');
        }
    }
    if in_finding {
        flush(&mut sections, &title, &file, detail.trim());
    }
    sections
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        RegressionCheck, ReviewFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingSeverity,
    };

    fn finding(file: &str, title: &str, detail: &str) -> ReviewFinding {
        ReviewFinding::builder()
            .severity(ReviewFindingSeverity::Low)
            .category(ReviewFindingCategory::AgentIsms)
            .file(file)
            .title(title)
            .detail(detail)
            .confidence(ReviewFindingConfidence::High)
            .build()
    }

    fn result(findings: Vec<ReviewFinding>) -> ReviewResult {
        ReviewResult {
            pr_url: "https://github.com/org/repo/pull/12".to_owned(),
            head_sha: String::new(),
            summary: "Look at these.".to_owned(),
            revision_warranted: true,
            findings,
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        }
    }

    #[test]
    fn metadata_file_labels_are_case_insensitive() {
        assert!(is_pr_metadata_file("PR description"));
        assert!(is_pr_metadata_file(" pr title "));
        assert!(is_pr_metadata_file("PR TITLE"));
        assert!(!is_pr_metadata_file("src/lib.rs"));
        assert!(!is_pr_metadata_file("README.md"));
    }

    #[test]
    fn classifies_description_only_mixed_and_code() {
        assert_eq!(
            classify_finding_files(["PR description"]),
            PrMetadataFindingClass::DescriptionOnly
        );
        assert_eq!(
            classify_finding_files(["PR title", "PR description"]),
            PrMetadataFindingClass::DescriptionOnly
        );
        assert_eq!(
            classify_finding_files(["PR description", "src/main.rs"]),
            PrMetadataFindingClass::Mixed
        );
        assert_eq!(
            classify_finding_files(["src/main.rs"]),
            PrMetadataFindingClass::CodeOnly
        );
        assert_eq!(
            classify_finding_files(Vec::<&str>::new()),
            PrMetadataFindingClass::CodeOnly
        );
    }

    #[test]
    fn description_parser_does_not_require_finding_ids() {
        let description = "### [low] PR body narrates owner decisions instead of describing the change\n\
             **File:** `PR description`  \n\
             **Category:** agent_isms\n\n\
             Replace the paragraph with \"This extraction adds no compilation-budget or ownership-growth guard.\" or delete it.\n\n\
             **Review summary:** One issue.\n";
        assert_eq!(
            classify_description_findings(description),
            PrMetadataFindingClass::DescriptionOnly
        );
        let texts = metadata_finding_texts_from_description(description);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("This extraction adds no compilation-budget"));
    }

    #[test]
    fn quoted_spans_ignore_short_quotes() {
        assert_eq!(
            quoted_spans(r#"say "hi" then "long enough quote""#),
            vec!["long enough quote"]
        );
        assert!(quoted_spans(r#"no quotes here"#).is_empty());
    }

    #[test]
    fn verify_requires_a_change_and_drops_quoted_offending_text() {
        let reviewed_body = "The owner decided this extraction adds no guard.\nKeep this.";
        let texts = vec![
            "Replace \"The owner decided this extraction adds no guard.\" with \
             \"This extraction adds no compilation-budget or ownership-growth guard.\""
                .to_owned(),
        ];
        assert_eq!(
            verify_pr_metadata_edit("Title", reviewed_body, "Title", reviewed_body, &texts),
            Err(PrMetadataEditRefusal::Unchanged)
        );
        let still_present = "The owner decided this extraction adds no guard.\nAlso more text.";
        assert!(matches!(
            verify_pr_metadata_edit("Title", reviewed_body, "Title", still_present, &texts),
            Err(PrMetadataEditRefusal::QuotedTextStillPresent(_))
        ));
        let fixed = "This extraction adds no compilation-budget or ownership-growth guard.\nKeep this.";
        assert_eq!(
            verify_pr_metadata_edit("Title", reviewed_body, "Title", fixed, &texts),
            Ok(())
        );
    }

    #[test]
    fn replacement_quotes_need_not_vanish() {
        let reviewed = "The owner decided this extraction adds no guard.";
        let current = "This extraction adds no compilation-budget or ownership-growth guard.";
        let texts = vec![
            "Replace the paragraph with \"This extraction adds no compilation-budget or ownership-growth guard.\" or delete it."
                .to_owned(),
        ];
        assert_eq!(verify_pr_metadata_edit("T", reviewed, "T", current, &texts), Ok(()));
    }

    #[test]
    fn description_only_brief_does_not_demand_a_follow_up_pr() {
        let result = result(vec![finding(
            "PR description",
            "PR body narrates owner decisions",
            "Rewrite the paragraph.",
        )]);
        let brief = render_post_merge_followup_brief(
            &result,
            ReviewOrigin { pr_number: Some(12) },
            "https://github.com/org/repo/pull/12",
            true,
        );
        assert!(brief.contains("found in post-merge review of https://github.com/org/repo/pull/12"));
        assert!(brief.contains("Do not change source, and do not open a follow-up PR"));
        assert!(brief.contains("no-changes-needed"));
        assert!(brief.contains(&format!("## {REVISION_HARD_RULE_HEADING}")));
        assert!(brief.contains(REVISION_CLOSE_SENTENCE));
        assert!(!brief.contains("Each finding below requires a real code change"));
        assert!(!brief.contains("The PR description you open for this follow-up MUST"));
        assert!(brief.contains("**File:** `PR description`"));
    }

    #[test]
    fn mixed_brief_still_requires_a_follow_up_pr_for_code_findings() {
        let result = result(vec![
            finding("PR description", "Narrating body", "Edit the body."),
            finding("src/lib.rs", "Off-by-one", "Fix the bound."),
        ]);
        let brief = render_post_merge_followup_brief(
            &result,
            ReviewOrigin { pr_number: Some(12) },
            "https://github.com/org/repo/pull/12",
            true,
        );
        assert!(brief.contains("found in post-merge review of"));
        assert!(brief.contains("Every other finding still requires a real code change"));
        assert!(brief.contains("The PR description you open for this follow-up MUST"));
        assert!(brief.contains("Do not declare `no-changes-needed`"));
        assert!(brief.contains("**File:** `src/lib.rs`"));
    }

    #[test]
    fn code_only_brief_keeps_historical_provenance_and_revision_instructions() {
        let result = result(vec![finding("src/lib.rs", "Off-by-one", "Fix the bound.")]);
        let brief = render_post_merge_followup_brief(
            &result,
            ReviewOrigin { pr_number: Some(12) },
            "https://github.com/org/repo/pull/12",
            true,
        );
        let mut expected = render_post_merge_followup_provenance("https://github.com/org/repo/pull/12");
        expected.push_str(&render_revision_instructions(
            &result,
            ReviewOrigin { pr_number: Some(12) },
        ));
        assert_eq!(brief, expected);
        assert!(brief.contains("Each finding below requires a real code change"));
    }

    #[test]
    fn flag_off_renders_historical_provenance_and_revision_instructions() {
        let result = result(vec![finding(
            "PR description",
            "PR body narrates owner decisions",
            "Rewrite the paragraph.",
        )]);
        let origin = ReviewOrigin { pr_number: Some(12) };
        let url = "https://github.com/org/repo/pull/12";
        let brief = render_post_merge_followup_brief(&result, origin, url, false);
        let mut expected = render_post_merge_followup_provenance(url);
        expected.push_str(&render_revision_instructions(&result, origin));
        assert_eq!(brief, expected);
        assert!(brief.contains("Each finding below requires a real code change"));
        assert!(!brief.contains("Do not change source, and do not open a follow-up PR"));
        assert!(!brief.contains("gh pr edit"));
    }
}
