//! The review guide as one model call (the `review_guide_single_call`
//! experiment).
//!
//! The agent-session guide reads the repository: it opens callers, helpers and
//! tests, then submits through a tool. A single completion cannot do either, so
//! this module builds the whole input from the captured [`SourcePacket`] and the
//! task context, and validates the reply against that same packet. Nothing here
//! sends a request; transport stays in the caller.
//!
//! Two limits follow from "no repository access", and both are stated to the
//! model rather than left for it to discover:
//!
//! - It may link only to lines the prompt shows it. The packet already holds the
//!   head-side content of each added or modified file (and the merge-base side
//!   of each deleted one), so those are rendered with line numbers and listed
//!   as the only linkable sources. A link into anything else is invented and
//!   fails [`validate_single_call_output`], exactly as in the agent path.
//! - The prompt has a size budget ([`SINGLE_CALL_SOURCE_BUDGET_BYTES`]). Patches
//!   come first, then numbered file content in manifest order until the budget
//!   is spent; whatever did not fit is listed, so the model knows what it did
//!   not see.

use std::fmt::Write as _;

use boss_pr_review_sources::{ChangeKind, SourceFile, SourcePacket, SourceSide, validate_pinned_reference};

use crate::{
    GuideContext, GuideValidationIssue, ValidatedGuide, render_guide_context, validate_guide_output_with_resolver,
};

/// Version of the single-call prompt below. Bump it with any change to
/// [`SINGLE_CALL_INSTRUCTIONS`] or to how the source material is rendered, so
/// a stored guide says which wording produced it.
pub const SINGLE_CALL_PROMPT_VERSION: &str = "review-guide-single-call-v5";

/// The `driver` an attempt records when its guide is written by one direct
/// model call instead of an agent session. Such an attempt is `running` with no
/// execution, which is how every other path tells it apart.
pub const SINGLE_CALL_DRIVER: &str = "utility_model";

/// Upper bound on the rendered source material (patches plus numbered file
/// content), in bytes. Roughly 90k tokens: enough for a typical PR, small enough
/// that one call stays far cheaper than an agent session that re-reads its own
/// transcript every turn.
pub const SINGLE_CALL_SOURCE_BUDGET_BYTES: usize = 360_000;

/// Largest share of the budget the patches may take, so a huge diff cannot
/// crowd out the numbered file content the guide links into.
const PATCH_BUDGET_BYTES: usize = 160_000;

/// The patch of one file is cut after this many bytes.
const PATCH_FILE_CAP_BYTES: usize = 30_000;

/// The system prompt of the single call.
pub const SINGLE_CALL_INSTRUCTIONS: &str = "You write a guided summary of a pull request, as a guide for a human code reviewer. You are given everything you will see: the PR description, the task context, a changed-file manifest, the patches, and numbered source for the changed files. You cannot read the repository, run commands, or ask questions, so write only what the supplied material supports and do not invent content.

Reply with the finished Markdown guide and nothing else: no preamble, no code fence around it, no closing remarks. The guide has a descriptive top-level title (`# ...`), then these second-level sections in this order:

1. `## Orientation`, first, directly after the title. Plain language for a reader who knows nothing about this change or the system around it; a few paragraphs, no code excerpts. Lead with the goal in the reader's terms (the symptom or outcome that motivated the work, taken from the original task's description; for a revision, the original change's description) before any internal mechanism. When the change addresses a problem, symptom or finding, before explaining the cause, say in one or two sentences what happened to make the symptom appear now: an upstream/provider change, dependency bump, new input shape, regression from a named earlier PR, or load/scale change. Draw the trigger from the PR body, linked issue or task description, commits and design notes available to you. Do not invent it: if the sources do not establish the trigger, say it is unknown; call the bug always latent only when supported. Omit the trigger for a new capability or standalone refactor that does not address a problem, symptom, or finding. Replace assumed knowledge with this context, without lengthening the guide. Then say what the change does, framed by its type (new capability, bug fix, refactor or infrastructure), and where it lives. When the task context names a containing project, say how this change fits it; when it says there is none, do not describe one. When revisions are listed, summarize the whole PR first and then what the revisions change and why. Explain each internal term the guide relies on, in one line, where it is first used. When the task context includes a post-merge review follow-up origin, open Orientation with the original change, the findings, and one-line finding → fix bullets (no cause or sufficiency; those belong in section 2).
2. A linked explanation for each problem, symptom or finding the PR addresses: what went wrong, its cause, the change that removes that cause, and why that change is enough. Example: checks failed because X; the cause was Y; this PR now does Z, so Y can no longer happen. Label extractions, refactors and tests that support a fix as supporting, and name the problem they support. Explicitly flag a stated problem with no corresponding change, or a change with no stated reason; do not invent a rationale or claim resolution without source support. For a new capability or standalone refactor, connect the stated goal to the change and explain how it achieves that goal. Replace the disconnected list of what changed with these links; keep the existing sections and overall length, without adding a section or repeating the explanation in the walkthrough. For post-merge-review follow-ups, expand each Orientation one-line finding → fix here with the full mapping: finding → fix → why it resolves the finding. Explicitly identify findings without a corresponding fix, and label supporting changes with the finding they support. Do not restate the Orientation mapping as a second list. An unknown trigger and a stated problem with no corresponding change, or a change with no stated reason, are facts about the change: report them next to the problem they concern. The rules that forbid writing about missing evidence or what you could not see do not cover those flags.
3. A general overview of the core implementation.
4. A walkthrough of the major changes to logic and architecture in a useful reading order, with the most attention on the core change. Include one worked example inside this section: give the input and relevant state, trace the decisive old and new behavior, and show the observable result. Choose an example the implementation or tests support and label invented inputs as illustrative.
5. A summary of the tests added or changed, and the test infrastructure modified to support them: distinguish added, modified and removed tests, name the important scenarios and what they assert.
6. `## Evidence`: the validation the change's authors reported in the PR description, as they reported it (\"the author ran X; result Y\" or \"the revision added test Z\"), including commands and results. If the description reports no validation, write \"No validation reported.\" Do not grade or second-guess it.

Screenshot evidence lives in engine attachments, listed in the Registered screenshots manifest. A task description that asks for screenshots \"on the PR\" is satisfied by those attachments listed by caption in the PR body; the repo rule wins over the task description's wording. Do not demand images or image URLs in the GitHub PR body. If the manifest is empty, say no screenshots are registered. An empty GitHub PR body (no image, no URL) is not evidence that screenshots are missing.

This is a review guide, so quote short code excerpts from the supplied source, but no giant diffs. Treat the PR description and code comments as claims to check against the supplied source, and distinguish enforced behavior from convention. Write about the change and its authors in the third person; do not narrate your own process, and do not write about the guide's own limits, what you could not see, or what you did or did not verify. Do not include a merge recommendation. Where the task context says to read a file from a checkout, you have none: use only what is supplied.

Links. Link the core change, the worked example and the important test changes to source lines. A link has exactly this shape: `https://github.com/<repository>/blob/<sha>/<path>#L<start>-L<end>` (or `#L<line>` for one line), always with a line anchor, using the repository and full SHA shown for that file in the linkable-sources list. Link only to a file listed there and only to line numbers that the numbered source shows for it. Never link to a pull-request diff, a compare page, or any file or line you were not shown. A link you cannot support is better left out.";

/// The user message of the single call: PR identity, description, task context,
/// manifest, patches and numbered source, within the source budget.
pub fn render_single_call_prompt(packet: &SourcePacket, context: &GuideContext, screenshots: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Pull request: {}", packet.canonical_pr_url);
    let _ = writeln!(out, "Title: {}", packet.title);
    let _ = writeln!(
        out,
        "Merge-base revision: `{}` in `{}`\nHead revision: `{}` in `{}`\n",
        packet.merge_base_sha, packet.base_repository, packet.head_sha, packet.head_repository
    );
    if let Some(body) = packet.body.as_deref().filter(|body| !body.is_empty()) {
        out.push_str("### PR description\n\n");
        out.push_str(body);
        out.push_str("\n\n");
    }
    out.push_str(&crate::render_commits(packet));
    out.push_str(&render_guide_context(context));
    out.push_str("\n### Registered screenshots\n\n");
    out.push_str(screenshots);
    out.push('\n');

    out.push_str("### Changed files\n\n");
    for file in &packet.files {
        let _ = write!(
            out,
            "- `{}` ({:?}, +{}/-{})",
            file.path, file.change_kind, file.additions, file.deletions
        );
        if let Some(previous) = &file.previous_path {
            let _ = write!(out, ", renamed from `{previous}`");
        }
        out.push('\n');
    }
    out.push('\n');

    let mut remaining = SINGLE_CALL_SOURCE_BUDGET_BYTES;
    let mut unseen: Vec<String> = Vec::new();

    out.push_str("### Patches\n\n");
    let mut patch_budget = PATCH_BUDGET_BYTES.min(remaining);
    for file in &packet.files {
        let Some(patch) = file.patch.as_deref().filter(|patch| !patch.is_empty()) else {
            continue;
        };
        let shown = cut_at_line(patch, PATCH_FILE_CAP_BYTES.min(patch_budget));
        if shown.is_empty() {
            unseen.push(format!("`{}`: patch not shown (budget)", file.path));
            continue;
        }
        let _ = writeln!(out, "#### `{}`\n\n```diff\n{shown}\n```", file.path);
        if shown.len() < patch.len() {
            let _ = writeln!(out, "(patch cut after {} of {} bytes)", shown.len(), patch.len());
            unseen.push(format!("`{}`: patch cut", file.path));
        }
        out.push('\n');
        patch_budget = patch_budget.saturating_sub(shown.len());
        remaining = remaining.saturating_sub(shown.len());
    }

    out.push_str("### Numbered source\n\nLines are shown as `<number> | <text>`. The number is the line number to use in a link.\n\n");
    let mut linkable: Vec<String> = Vec::new();
    for file in &packet.files {
        let Some((side, source)) = linkable_source(file) else {
            if file.patch.is_some() || matches!(file.change_kind, ChangeKind::Deleted) {
                unseen.push(format!("`{}`: no source content captured", file.path));
            }
            continue;
        };
        let text = source.content.as_deref().unwrap_or_default();
        let numbered = number_lines(text);
        if numbered.len() > remaining {
            unseen.push(format!("`{}`: source not shown (budget)", file.path));
            continue;
        }
        remaining -= numbered.len();
        let (repository, sha, label) = match side {
            SourceSide::Before => (&packet.base_repository, &packet.merge_base_sha, "merge-base"),
            SourceSide::After => (&packet.head_repository, &packet.head_sha, "head"),
        };
        let _ = writeln!(
            out,
            "#### `{}` at the {label} revision\n\n```\n{numbered}```\n",
            file.path
        );
        linkable.push(format!(
            "- `{}`: lines 1-{}; repository `{repository}`, sha `{sha}`",
            file.path,
            text.lines().count()
        ));
    }

    out.push_str("### Linkable sources\n\n");
    if linkable.is_empty() {
        out.push_str("None. Do not include source links.\n");
    } else {
        for line in &linkable {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !unseen.is_empty() || !packet.omissions.is_empty() {
        out.push_str("\n### Material not supplied\n\nThe following was not supplied. Do not describe it beyond what the supplied material shows, and do not link to it.\n\n");
        for line in &unseen {
            let _ = writeln!(out, "- {line}");
        }
        for omission in &packet.omissions {
            let _ = writeln!(
                out,
                "- `{}`: {}",
                omission.path.as_deref().unwrap_or("(unknown path)"),
                omission.reason
            );
        }
    }
    out
}

/// The one side of `file` this prompt shows and links: head content for any
/// file that exists at head, merge-base content for a deleted file.
fn linkable_source(file: &SourceFile) -> Option<(SourceSide, &boss_pr_review_sources::PinnedSource)> {
    let (side, source) = if matches!(file.change_kind, ChangeKind::Deleted) {
        (SourceSide::Before, file.before.as_ref()?)
    } else {
        (SourceSide::After, file.after.as_ref()?)
    };
    source.content.as_deref().filter(|text| !text.is_empty())?;
    Some((side, source))
}

fn number_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.lines().count() * 8);
    for (index, line) in text.lines().enumerate() {
        let _ = writeln!(out, "{:>5} | {line}", index + 1);
    }
    out
}

/// The longest prefix of `text` within `limit` bytes that ends on a line
/// boundary, so a cut patch never ends mid-line or mid-character.
fn cut_at_line(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    match text[..end].rfind('\n') {
        Some(newline) => &text[..newline],
        None => "",
    }
}

/// Validate the model's reply against the packet it was written from: the same
/// structural rules as the agent path, with links resolved against the packet's
/// captured content (there is no checkout to resolve them against).
///
/// A reply wrapped in a code fence, or preceded by a line of chatter before the
/// title, is unwrapped first; those are formatting slips, not content errors.
pub fn validate_single_call_output(
    raw: &str,
    packet: &SourcePacket,
) -> Result<ValidatedGuide, Vec<GuideValidationIssue>> {
    let cleaned = clean_reply(raw);
    validate_guide_output_with_resolver(&cleaned, packet, |sha, path, start, end| {
        [SourceSide::Before, SourceSide::After].into_iter().any(|side| {
            let expected = match side {
                SourceSide::Before => &packet.merge_base_sha,
                SourceSide::After => &packet.head_sha,
            };
            sha == expected && validate_pinned_reference(packet, side, path, start, end).is_ok()
        })
    })
}

/// Strip an outer ```` ```markdown ```` fence and anything before the first
/// top-level heading.
fn clean_reply(raw: &str) -> String {
    let mut text = raw.trim();
    if let Some(rest) = text.strip_prefix("```") {
        let after_info = rest.split_once('\n').map_or("", |(_, body)| body);
        if let Some(body) = after_info.trim_end().strip_suffix("```") {
            text = body.trim();
        }
    }
    match text.lines().position(|line| line.starts_with("# ")) {
        Some(0) | None => text.to_owned(),
        Some(index) => text.lines().skip(index).collect::<Vec<_>>().join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use boss_pr_review_sources::PinnedSource;
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::RootTask;

    const BASE: &str = "1111111111111111111111111111111111111111";
    const HEAD: &str = "2222222222222222222222222222222222222222";

    fn pinned(sha: &str, path: &str, content: &str) -> PinnedSource {
        PinnedSource::builder()
            .repository("acme/widgets")
            .sha(sha)
            .path(path)
            .content(content)
            .content_hash(format!("{:x}", Sha256::digest(content.as_bytes())))
            .build()
    }

    fn file(
        path: &str,
        kind: ChangeKind,
        patch: Option<&str>,
        before: Option<&str>,
        after: Option<&str>,
    ) -> SourceFile {
        SourceFile {
            path: path.to_owned(),
            previous_path: None,
            change_kind: kind,
            additions: 3,
            deletions: 1,
            patch: patch.map(str::to_owned),
            before: before.map(|text| pinned(BASE, path, text)),
            after: after.map(|text| pinned(HEAD, path, text)),
        }
    }

    fn packet(files: Vec<SourceFile>) -> SourcePacket {
        SourcePacket::builder()
            .schema_version(3)
            .canonical_pr_url("https://github.com/acme/widgets/pull/7")
            .pr_number(7)
            .title("Cache widget lookups")
            .body("Adds a cache. Ran `cargo test`: 12 passed.")
            .base_repository("acme/widgets")
            .head_repository("acme/widgets")
            .observed_base_sha(BASE)
            .merge_base_sha(BASE)
            .head_sha(HEAD)
            .files(files)
            .omissions(Vec::new())
            .build()
    }

    fn context() -> GuideContext {
        GuideContext::builder()
            .root(
                RootTask::builder()
                    .name("Cache widget lookups")
                    .description("Lookups were slow for users with many widgets.")
                    .build(),
            )
            .build()
    }

    fn guide(link: &str) -> String {
        let mut text = String::from("# Widget lookup cache\n\n## Orientation\n\nLookups were slow.\n\n");
        for heading in ["Overview", "Implementation", "Walkthrough", "Tests"] {
            text.push_str(&format!("## {heading}\n\nSee [the cache]({link}).\n\n"));
        }
        text.push_str("## Evidence\n\nThe author ran `cargo test`; 12 passed.\n");
        text
    }

    fn link(path: &str, range: &str) -> String {
        format!("https://github.com/acme/widgets/blob/{HEAD}/{path}#{range}")
    }

    #[test]
    fn prompt_numbers_head_source_and_lists_exactly_what_is_linkable() {
        let packet = packet(vec![file(
            "src/cache.rs",
            ChangeKind::Added,
            Some("@@ -0,0 +1,3 @@\n+a\n+b\n+c\n"),
            None,
            Some("fn a() {}\nfn b() {}\nfn c() {}\n"),
        )]);
        let prompt = render_single_call_prompt(&packet, &context(), "No screenshots are registered.\n");
        assert!(prompt.contains("Pull request: https://github.com/acme/widgets/pull/7"));
        assert!(prompt.contains("```diff\n@@ -0,0 +1,3 @@"));
        assert!(prompt.contains("    2 | fn b() {}"));
        assert!(prompt.contains(&format!(
            "- `src/cache.rs`: lines 1-3; repository `acme/widgets`, sha `{HEAD}`"
        )));
        assert!(prompt.contains("#### Original change"), "task context is carried");
        assert!(!prompt.contains("Material not supplied"), "nothing was dropped");
        assert!(prompt.contains("Not captured on this packet. Do not invent commit messages."));
    }

    #[test]
    fn prompt_includes_captured_commit_messages() {
        let mut packet = packet(vec![file(
            "src/cache.rs",
            ChangeKind::Added,
            None,
            None,
            Some("fn a() {}\n"),
        )]);
        packet.commits = Some(vec![boss_pr_review_sources::PrCommit {
            sha: HEAD.to_owned(),
            headline: "Cache widget lookups".to_owned(),
            body: Some("Lookups were slow after the catalog grew.".to_owned()),
            truncated: false,
        }]);
        let prompt = render_single_call_prompt(&packet, &context(), "");
        assert!(prompt.contains("### PR commits"));
        assert!(prompt.contains("Cache widget lookups"));
        assert!(prompt.contains("Lookups were slow after the catalog grew."));
    }

    #[test]
    fn a_deleted_file_is_linkable_at_the_merge_base() {
        let packet = packet(vec![file(
            "old.rs",
            ChangeKind::Deleted,
            None,
            Some("one\ntwo\n"),
            None,
        )]);
        let prompt = render_single_call_prompt(&packet, &context(), "");
        assert!(prompt.contains(&format!("sha `{BASE}`")));
        assert!(prompt.contains("`old.rs` at the merge-base revision"));
    }

    #[test]
    fn source_over_budget_is_listed_as_not_supplied_and_not_linkable() {
        let big = "x\n".repeat(SINGLE_CALL_SOURCE_BUDGET_BYTES);
        let packet = packet(vec![
            file("src/big.rs", ChangeKind::Modified, None, None, Some(&big)),
            file("src/small.rs", ChangeKind::Modified, None, None, Some("ok\n")),
        ]);
        let prompt = render_single_call_prompt(&packet, &context(), "");
        assert!(prompt.contains("`src/big.rs`: source not shown (budget)"));
        assert!(prompt.contains("- `src/small.rs`: lines 1-1;"));
        assert!(!prompt.contains("- `src/big.rs`: lines"));
    }

    #[test]
    fn a_long_patch_is_cut_on_a_line_boundary_and_says_so() {
        let patch: String = (0..5000).map(|n| format!("+line {n}\n")).collect();
        let packet = packet(vec![file("src/a.rs", ChangeKind::Modified, Some(&patch), None, None)]);
        let prompt = render_single_call_prompt(&packet, &context(), "");
        assert!(prompt.contains("(patch cut after"));
        assert!(prompt.contains("`src/a.rs`: patch cut"));
        assert!(prompt.len() < patch.len(), "the prompt is bounded by the patch cap");
    }

    #[test]
    fn cut_at_line_never_splits_a_character() {
        assert_eq!(cut_at_line("ab\ncd", 4), "ab");
        assert_eq!(cut_at_line("é\né", 2), "");
        assert_eq!(cut_at_line("short", 100), "short");
    }

    #[test]
    fn a_guide_linking_into_supplied_lines_is_accepted() {
        let packet = packet(vec![file(
            "src/cache.rs",
            ChangeKind::Added,
            None,
            None,
            Some("a\nb\nc\n"),
        )]);
        let validated = validate_single_call_output(&guide(&link("src/cache.rs", "L1-L3")), &packet).unwrap();
        assert!(validated.markdown.starts_with("# Widget lookup cache"));
    }

    #[test]
    fn a_link_past_the_end_of_the_supplied_file_is_invented() {
        let packet = packet(vec![file(
            "src/cache.rs",
            ChangeKind::Added,
            None,
            None,
            Some("a\nb\nc\n"),
        )]);
        let issues = validate_single_call_output(&guide(&link("src/cache.rs", "L1-L40")), &packet).unwrap_err();
        assert!(
            issues
                .iter()
                .any(|issue| matches!(issue, GuideValidationIssue::InventedReference { .. }))
        );
    }

    #[test]
    fn a_link_to_a_file_the_packet_does_not_hold_is_invented() {
        let packet = packet(vec![file("src/cache.rs", ChangeKind::Added, None, None, Some("a\n"))]);
        let issues = validate_single_call_output(&guide(&link("src/other.rs", "L1")), &packet).unwrap_err();
        assert!(
            issues
                .iter()
                .any(|issue| matches!(issue, GuideValidationIssue::InventedReference { .. }))
        );
    }

    #[test]
    fn a_whole_file_link_without_an_anchor_is_refused() {
        let packet = packet(vec![file("src/cache.rs", ChangeKind::Added, None, None, Some("a\n"))]);
        let bare = format!("https://github.com/acme/widgets/blob/{HEAD}/src/cache.rs");
        assert!(validate_single_call_output(&guide(&bare), &packet).is_err());
    }

    #[test]
    fn structure_is_enforced_like_the_agent_path() {
        let packet = packet(vec![file("src/cache.rs", ChangeKind::Added, None, None, Some("a\n"))]);
        let issues = validate_single_call_output("# Title\n\n## Orientation\n\nText.\n", &packet).unwrap_err();
        assert!(issues.contains(&GuideValidationIssue::TooFewSections { found: 1 }));
        assert!(issues.contains(&GuideValidationIssue::MissingEvidence));
        assert_eq!(
            validate_single_call_output("  \n", &packet).unwrap_err(),
            vec![GuideValidationIssue::Empty]
        );
    }

    #[test]
    fn a_fenced_or_chatty_reply_is_unwrapped_before_validation() {
        let packet = packet(vec![file("src/cache.rs", ChangeKind::Added, None, None, Some("a\n"))]);
        let body = guide(&link("src/cache.rs", "L1"));
        for reply in [
            format!("```markdown\n{body}```"),
            format!("Here is the guide:\n\n{body}"),
        ] {
            let validated = validate_single_call_output(&reply, &packet).unwrap();
            assert!(validated.markdown.starts_with("# Widget lookup cache"), "{reply}");
        }
    }
}
