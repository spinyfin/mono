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
//! - It may link only to lines the prompt shows it. Patch lines carry their
//!   line numbers (head side, or merge-base side for a deleted file), and a
//!   file with captured content but no patch is rendered numbered in full. A
//!   link into content the packet does not hold is invented and fails
//!   [`validate_single_call_output`], exactly as in the agent path.
//! - The prompt has a size budget. Files are rendered in manifest order until it
//!   is spent; whatever did not fit is listed, so the model knows what it did
//!   not see.
//!
//! The previous format sent every patch and then every changed file in full.

use std::fmt::Write as _;

use boss_pr_review_sources::{ChangeKind, SourceFile, SourcePacket, SourceSide, validate_pinned_reference};

use crate::{
    ConciseCheckPolicy, GuideContext, GuideFormat, GuideValidationIssue, ValidatedGuide,
    validate_guide_output_with_resolver,
};

/// Version of the single-call prompt below. Bump it with any change to
/// [`SINGLE_CALL_INSTRUCTIONS`] or to how the source material is rendered, so
/// a stored guide says which wording produced it.
pub const SINGLE_CALL_PROMPT_VERSION: &str = "review-guide-single-call-v13";

/// The `driver` an attempt records when its guide is written by one direct
/// model call instead of an agent session. Such an attempt is `running` with no
/// execution, which is how every other path tells it apart.
pub const SINGLE_CALL_DRIVER: &str = "utility_model";

/// Upper bound on the previous format's source material (patches plus numbered
/// file content), in bytes. Roughly 90k tokens.
pub const SINGLE_CALL_SOURCE_BUDGET_BYTES: usize = 360_000;

/// Upper bound on the numbered patches: the whole source material of the
/// concise format, and the patch share of the previous one.
const PATCH_BUDGET_BYTES: usize = 160_000;

/// The patch of one file is cut after this many bytes.
const PATCH_FILE_CAP_BYTES: usize = 30_000;

/// The system prompt of the single call.
pub const SINGLE_CALL_INSTRUCTIONS: &str = concat!(
    "Write a short review guide to a PR for the repository owner. Use only the PR description, task context, changed-file manifest and numbered patches.

Reply with Markdown only: no preamble or code fence.",
    "\n\n",
    guide_format!(),
    "\n\n",
    "A PR whose purpose is not performance must have no `Verdict:` line. Test pass rates and test durations, including before/after tables of them, are test results and do not make it a performance PR.",
    "\n\n",
    "Links use `https://github.com/<repository>/blob/<sha>/<path>#L<start>-L<end>` (or `#L<line>`), with a line anchor, that file's Linkable sources repository and SHA, and only shown line numbers. Omit unsupported links.",
    "\n\n",
    guide_rules!(),
);

/// The user message of the single call: PR identity, description, task context,
/// manifest and numbered patches, within the source budget.
pub fn render_single_call_prompt(packet: &SourcePacket, context: &GuideContext, screenshots: &str) -> String {
    render_single_call_prompt_in(GuideFormat::Concise, packet, context, screenshots)
}

/// [`render_single_call_prompt`] for either format.
pub fn render_single_call_prompt_in(
    format: GuideFormat,
    packet: &SourcePacket,
    context: &GuideContext,
    screenshots: &str,
) -> String {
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
    out.push_str(&crate::render_commits(packet, format));
    out.push_str(&crate::context::render_guide_context_in(format, context));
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

    let source = match format {
        GuideFormat::Concise => numbered_patches(packet),
        GuideFormat::Previous => patches_and_full_source(packet),
    };
    out.push_str(&source.text);
    let SourceSections { linkable, unseen, .. } = source;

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

/// The source material of a prompt: the rendered sections, which lines of which
/// file may be linked, and what was left out.
#[derive(Default)]
struct SourceSections {
    text: String,
    linkable: Vec<String>,
    unseen: Vec<String>,
}

/// One patch per file with each line numbered, so nothing is sent twice. A file
/// with captured content but no patch is rendered numbered in full instead.
fn numbered_patches(packet: &SourcePacket) -> SourceSections {
    let mut sections = SourceSections::default();
    sections.text.push_str(
        "### Numbered patches\n\nLines are shown as `<number> | <diff line>`. The number is the line number to use in a link: \
         the head revision's, or the merge-base revision's for a deleted file. Unnumbered lines are not linkable.\n\n",
    );
    let mut remaining = PATCH_BUDGET_BYTES;
    for file in &packet.files {
        let side = if matches!(file.change_kind, ChangeKind::Deleted) {
            SourceSide::Before
        } else {
            SourceSide::After
        };
        let source = linkable_source(file);
        let (numbered, fence) = match (file.patch.as_deref().filter(|patch| !patch.is_empty()), source) {
            (Some(patch), _) => (number_patch(patch, side), "diff"),
            (None, Some((_, source))) => (number_lines(source.content.as_deref().unwrap_or_default()), ""),
            (None, None) => {
                if matches!(file.change_kind, ChangeKind::Deleted) {
                    sections
                        .unseen
                        .push(format!("`{}`: no source content captured", file.path));
                }
                continue;
            }
        };
        let shown = cut_at_line(&numbered, PATCH_FILE_CAP_BYTES.min(remaining));
        if shown.is_empty() {
            sections.unseen.push(format!("`{}`: not shown (budget)", file.path));
            continue;
        }
        remaining -= shown.len();
        let shown = shown.trim_end_matches('\n');
        let _ = writeln!(sections.text, "#### `{}`\n\n```{fence}\n{shown}\n```", file.path);
        if shown.len() < numbered.trim_end_matches('\n').len() {
            let _ = writeln!(sections.text, "(cut after {} of {} bytes)", shown.len(), numbered.len());
            sections.unseen.push(format!("`{}`: cut", file.path));
        }
        sections.text.push('\n');
        if source.is_none() {
            sections.unseen.push(format!(
                "`{}`: no source content captured, so do not link to it",
                file.path
            ));
            continue;
        }
        let (repository, sha) = pinned_side(packet, side);
        sections.linkable.push(format!(
            "- `{}`: lines {}; repository `{repository}`, sha `{sha}`",
            file.path,
            shown_ranges(shown)
        ));
    }
    sections
}

/// The previous format: every patch, then every changed file numbered in full.
fn patches_and_full_source(packet: &SourcePacket) -> SourceSections {
    let mut sections = SourceSections::default();
    let SourceSections {
        text: out,
        linkable,
        unseen,
    } = &mut sections;
    let mut remaining = SINGLE_CALL_SOURCE_BUDGET_BYTES;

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
        let (repository, sha) = pinned_side(packet, side);
        let label = match side {
            SourceSide::Before => "merge-base",
            SourceSide::After => "head",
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
    sections
}

/// Repository and SHA that a link on `side` uses.
fn pinned_side(packet: &SourcePacket, side: SourceSide) -> (&str, &str) {
    match side {
        SourceSide::Before => (&packet.base_repository, &packet.merge_base_sha),
        SourceSide::After => (&packet.head_repository, &packet.head_sha),
    }
}

/// `patch` with each line that exists on `side` prefixed by its line number
/// there.
fn number_patch(patch: &str, side: SourceSide) -> String {
    let mut out = String::with_capacity(patch.len() + patch.lines().count() * 8);
    let mut next: Option<u32> = None;
    for line in patch.lines() {
        if line.starts_with("@@ ") {
            next = hunk_start(line, side);
            let _ = writeln!(out, "{line}");
            continue;
        }
        let on_side = match line.as_bytes().first() {
            Some(b'+') => side == SourceSide::After,
            Some(b'-') => side == SourceSide::Before,
            Some(b'\\') => false,
            _ => true,
        };
        match next.filter(|_| on_side) {
            Some(number) => {
                let _ = writeln!(out, "{number:>5} | {line}");
                next = Some(number + 1);
            }
            None => {
                let _ = writeln!(out, "      | {line}");
            }
        }
    }
    out
}

/// First line number of a `@@ -a,b +c,d @@` header on `side`.
fn hunk_start(header: &str, side: SourceSide) -> Option<u32> {
    let marker = match side {
        SourceSide::Before => '-',
        SourceSide::After => '+',
    };
    let span = header.split_whitespace().find_map(|part| part.strip_prefix(marker))?;
    span.split(',').next()?.parse().ok()
}

/// The line-number ranges a numbered block shows, as `3-9, 40-44`.
fn shown_ranges(numbered: &str) -> String {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for number in numbered
        .lines()
        .filter_map(|line| line.split_once(" |")?.0.trim().parse::<u32>().ok())
    {
        match ranges.last_mut() {
            Some((_, end)) if number == *end + 1 => *end = number,
            _ => ranges.push((number, number)),
        }
    }
    ranges
        .iter()
        .map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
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
    check_policy: ConciseCheckPolicy,
) -> Result<ValidatedGuide, Vec<GuideValidationIssue>> {
    let cleaned = clean_reply(raw);
    validate_guide_output_with_resolver(&cleaned, packet, check_policy, |sha, path, start, end| {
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

    fn validate_reply(raw: &str, packet: &SourcePacket) -> Result<ValidatedGuide, Vec<GuideValidationIssue>> {
        validate_single_call_output(raw, packet, ConciseCheckPolicy::Required)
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
        assert!(prompt.contains("```diff\n@@ -0,0 +1,3 @@\n    1 | +a\n    2 | +b"));
        assert!(
            !prompt.contains("fn b() {}"),
            "a patched file is not sent a second time"
        );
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
        assert!(prompt.contains("    2 | two"));
        assert!(prompt.contains(&format!(
            "- `old.rs`: lines 1-2; repository `acme/widgets`, sha `{BASE}`"
        )));
    }

    #[test]
    fn source_over_budget_is_listed_as_not_supplied_and_not_linkable() {
        let big = "x\n".repeat(SINGLE_CALL_SOURCE_BUDGET_BYTES);
        let packet = packet(vec![
            file("src/big.rs", ChangeKind::Modified, None, None, Some(&big)),
            file("src/small.rs", ChangeKind::Modified, None, None, Some("ok\n")),
        ]);
        let prompt = render_single_call_prompt(&packet, &context(), "");
        assert!(prompt.contains("`src/big.rs`: cut"));
        assert!(prompt.contains("- `src/small.rs`: lines 1;"));
        assert!(!prompt.contains(&format!("- `src/big.rs`: lines 1-{SINGLE_CALL_SOURCE_BUDGET_BYTES};")));

        let previous = render_single_call_prompt_in(GuideFormat::Previous, &packet, &context(), "");
        assert!(previous.contains("`src/big.rs`: source not shown (budget)"));
        assert!(!previous.contains("- `src/big.rs`: lines"));
    }

    #[test]
    fn patch_lines_are_numbered_on_the_side_that_is_linked() {
        let patch = "@@ -10,3 +20,3 @@ fn a()\n keep\n-old\n+new\n\\ No newline at end of file";
        let after = number_patch(patch, SourceSide::After);
        assert_eq!(
            after,
            "@@ -10,3 +20,3 @@ fn a()\n   20 |  keep\n      | -old\n   21 | +new\n      | \\ No newline at end of file\n"
        );
        let before = number_patch(patch, SourceSide::Before);
        assert!(before.contains("   11 | -old\n      | +new"));
        assert_eq!(shown_ranges(&after), "20-21");
        assert_eq!(shown_ranges("    1 | a\n    4 | b\n    5 | c\n"), "1, 4-5");
    }

    #[test]
    fn only_the_concise_format_lists_push_boundaries() {
        let packet = packet(Vec::new());
        let mut context = context();
        context.push_references =
            vec!["Fix timing: [abc1234](https://github.com/acme/widget/commit/abc1234)".to_owned()];
        let concise = render_single_call_prompt_in(GuideFormat::Concise, &packet, &context, "");
        assert!(concise.contains("Recorded pushes"));
        let previous = render_single_call_prompt_in(GuideFormat::Previous, &packet, &context, "");
        assert!(!previous.contains("Recorded pushes"));
    }

    #[test]
    fn the_previous_format_still_sends_patches_and_full_source() {
        let packet = packet(vec![file(
            "src/cache.rs",
            ChangeKind::Added,
            Some("@@ -0,0 +1,3 @@\n+a\n+b\n+c\n"),
            None,
            Some("fn a() {}\nfn b() {}\nfn c() {}\n"),
        )]);
        let prompt = render_single_call_prompt_in(GuideFormat::Previous, &packet, &context(), "");
        assert!(prompt.contains("```diff\n@@ -0,0 +1,3 @@\n+a"));
        assert!(prompt.contains("    2 | fn b() {}"));
        assert!(prompt.contains("- `src/cache.rs`: lines 1-3;"));
    }

    #[test]
    fn a_long_patch_is_cut_on_a_line_boundary_and_says_so() {
        let patch: String = (0..5000).map(|n| format!("+line {n}\n")).collect();
        let packet = packet(vec![file("src/a.rs", ChangeKind::Modified, Some(&patch), None, None)]);
        let prompt = render_single_call_prompt(&packet, &context(), "");
        assert!(prompt.contains("(cut after"));
        assert!(prompt.contains("`src/a.rs`: cut"));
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
        let validated = validate_reply(&guide(&link("src/cache.rs", "L1-L3")), &packet).unwrap();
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
        let issues = validate_reply(&guide(&link("src/cache.rs", "L1-L40")), &packet).unwrap_err();
        assert!(
            issues
                .iter()
                .any(|issue| matches!(issue, GuideValidationIssue::InventedReference { .. }))
        );
    }

    #[test]
    fn a_link_to_a_file_the_packet_does_not_hold_is_invented() {
        let packet = packet(vec![file("src/cache.rs", ChangeKind::Added, None, None, Some("a\n"))]);
        let issues = validate_reply(&guide(&link("src/other.rs", "L1")), &packet).unwrap_err();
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
        assert!(validate_reply(&guide(&bare), &packet).is_err());
    }

    #[test]
    fn structure_is_enforced_like_the_agent_path() {
        let packet = packet(vec![file("src/cache.rs", ChangeKind::Added, None, None, Some("a\n"))]);
        let issues = validate_reply("# Title\n\n## Orientation\n\nText.\n", &packet).unwrap_err();
        assert!(issues.contains(&GuideValidationIssue::TooFewSections { found: 1 }));
        assert!(issues.contains(&GuideValidationIssue::MissingEvidence));
        assert_eq!(
            validate_reply("  \n", &packet).unwrap_err(),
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
            let validated = validate_reply(&reply, &packet).unwrap();
            assert!(validated.markdown.starts_with("# Widget lookup cache"), "{reply}");
        }
    }
}
