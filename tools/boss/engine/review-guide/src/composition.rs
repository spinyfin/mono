//! Shared composition and textual-source rules for engine and standalone guides,
//! including the text both generators share.

use boss_pr_review_sources::SourcePacket;

use crate::context::render_guide_context;
use crate::{GuideContext, render_source_context};

/// Append the same ordered context blocks to a primary, update, or evaluation template.
/// Callers must obtain task context before composing a prompt.
pub fn compose_prompt(template: String, packet: &SourcePacket, context: &GuideContext, screenshots: &str) -> String {
    format!(
        "{template}\n\n{}\n{}\n### Registered screenshots\n\n{screenshots}",
        render_source_context(packet),
        render_guide_context(context),
    )
}

/// Repository-relative paths cannot escape the pinned source tree.
pub fn valid_linked_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Validate a linked range independently of the object transport.
/// A zero/zero range denotes the whole textual file, including an empty file.
pub fn linked_range_ok(path: &str, start: u32, end: u32, blob: &[u8]) -> bool {
    if !valid_linked_path(path) || blob.len() > 16 * 1024 * 1024 {
        return false;
    }
    let Ok(text) = std::str::from_utf8(blob) else {
        return false;
    };
    !text.contains('\0')
        && ((start == 0 && end == 0) || (start > 0 && end >= start && end as usize <= text.lines().count()))
}

/// The sections of a guide and their length budgets.
macro_rules! guide_format {
    () => {
        "Format: a `# ` title a colleague would say for the change (no saying, principle or contrast), then only these `##` sections in order. One name per thing, the code's or app's. At most 700 words, sized to the change; limits are ceilings.

1. `## Orientation` (at most 180 words; no code). Explain internal terms to readers new to the code. With filed revisions: what the original change was, then what they do to it and why. Otherwise: open with what the PR does, then its history, such as the PR that added what changes. Fix: what went wrong (name any new trigger, or say unknown), what differs now. New: what is now possible; why only if the PR says, e.g. a problem it solves. Cleanup: what is simpler, behaviour unchanged. Say in a line what it adds to any containing project. Post-merge review follow-up: the original change in one line, then one line per finding → fix. In revisions or follow-ups, mark excluded or unfixed findings and any given reason.
2. `## Problems and fixes` (at most 120 words). One line per problem or finding: problem → fix, or no fix. Omit if revisions are filed, for a post-merge follow-up (Orientation covers both) or nothing already broken is fixed.
3. `## Core implementation` (at most 350 words). Essential code changes, most important first, each source-linked; at most two short excerpts. Skip incidental edits and needless examples.
4. `## Evidence` (at most 100 words). Only evidence that the change does what it is meant to do, as reported by its authors: a before/after reproduction, a named test that failed before and passes after, screenshots of the changed behaviour, measured output, or logs of the new behaviour. Never list routine steps (checkleft, formatting, lint, builds, \"tests pass\", CI). If there is none, write only: No behavioural evidence reported. When the PR or its task states a budget or target, say whether the reported numbers meet it. Whenever you discount reported evidence, say in plain words which evidence, why, and what would settle it.
   A performance PR (speed, memory, tokens, cost) instead opens it with a single line: `Verdict: faster|slower|no measurable change — <per quantity: before → after, change, %>`, from like-for-like numbers only; separate quantities with `; ` and keep them all on that line. Measurements from an earlier commit of the same PR still support a faster or slower verdict: name the commit measured, say what changed since, and say whether that could plausibly change the conclusion. Write `Verdict: unproven — <which evidence, why it does not settle the question, and what would settle it>` when there is no usable comparison, the numbers are not like-for-like (different host, steps or cache state, local against production, a side missing), or the changes since the measurement could plausibly change the result. Reported numbers are claims to check, not established facts."
    };
}

/// Rules on screenshots, voice and sources.
macro_rules! guide_rules {
    () => {
        "Cite relevant screenshot captions under Evidence; never inline images or attachment/localhost URLs, or ask for images in the PR body. Use third person; no process narration, guide limits or merge advice. Check PR descriptions and comments as claims; invent nothing, problems and reasons included. Name changes: link PR #number (title); cite a commit as a link reading its first 7 characters and what it did, never a 40-character hash; cite a range as [`short..short`](.../compare/<full>..<full>); quote work titles, never ids. Follow a vague label with such a link or a quoted title: the original change ([abc1234](https://github.com/acme/widget/commit/abc1234)). Never invent pushes."
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_require_text_valid_paths_and_existing_lines() {
        assert!(linked_range_ok("src/a.rs", 1, 2, b"a\nb\n"));
        assert!(linked_range_ok("empty", 0, 0, b""));
        for (start, end) in [(0, 1), (2, 1), (1, 3)] {
            assert!(!linked_range_ok("a", start, end, b"a\nb\n"));
        }
        for path in ["", "/a", "../a", "a/./b", "a//b", "a\0"] {
            assert!(!linked_range_ok(path, 0, 0, b"text"));
        }
        assert!(!linked_range_ok("a", 0, 0, b"a\0"));
        assert!(!linked_range_ok("a", 0, 0, &[255]));
        assert!(!linked_range_ok("a", 0, 0, &vec![b'a'; 16 * 1024 * 1024 + 1]));
    }
}
