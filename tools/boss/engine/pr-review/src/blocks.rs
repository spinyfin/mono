//! Renderable prompt blocks shared across reviewer roles.
//!
//! [`render_supersession_flag_block`] and [`render_boss_construct_sweep_block`]
//! are pure `&[String] -> String` renderers over the *already scanned* hit
//! lines the engine carries on [`crate::PrReviewContext`]. The deterministic
//! scans that produce those lines live in the engine (`supersession_scan`,
//! `boss_construct_scan`); only the reviewer-facing rendering lives here,
//! next to the prompt it is interpolated into.
//!
//! [`REPO_RULE_PRECEDENCE_GUIDANCE`] is the standing rule that a finding
//! must never require the worker to violate a repo instruction file, plus
//! the attach-only screenshot evidence rule. Every reviewer, supervisor,
//! delta, and post-merge prompt interpolates it.
//!
//! [`render_verdict_submission_block`] is unrelated to those scans: it
//! renders the fixed instructions telling a reviewer/supervisor role how to
//! submit its verdict for a given review batch.

/// Rules-file section shared by implementer, reviewer and review-guide
/// workers: the instruction files are already in context, so reading them
/// again only duplicates them.
pub const REPO_INSTRUCTIONS_SECTION: &str = "## Repo instruction files\n\
     \n\
     The repo instruction files that apply to this run are already included in \
     your prompt: `AGENTS.md` / `CLAUDE.md` / `.claude/CLAUDE.md` as your \
     harness loads them, and `BOSS.md`, when this run gets it, as the \
     `[repo-boss-guidance]` block. Follow them. Do NOT re-read them with `cat` \
     or any other tool; that only adds a second copy to your context.\n\
     \n\
     - If the change you are reviewing or making edits one of them, read the \
     new version from the diff.\n\
     - An instruction file that is NOT in your prompt (for example a nested \
     `AGENTS.md` covering a directory the change touches) may be read once.\n\
     \n";

/// Shared reviewer/supervisor rule: follow the same repo instruction files
/// the producing worker followed, never raise a finding that would require
/// violating them, and treat Boss attachments as the screenshot evidence.
///
/// Distinctive phrases the prompt tests pin: "the repo rule wins",
/// "Screenshot evidence lives in Boss attachments", "Do not demand images
/// or image URLs in the PR body", "say so as a coverage limitation".
pub const REPO_RULE_PRECEDENCE_GUIDANCE: &str = "## Repo rules take precedence — CRITICAL\n\
     \n\
     Follow the same repo instruction files the producing worker followed: \
     `AGENTS.md`, `CLAUDE.md` / `.claude/CLAUDE.md`, `BOSS.md`, and \
     equivalents. They are already included in your prompt; do not re-read \
     them. When the PR edits one, take the new version from the diff. An \
     injected `[repo-boss-guidance]` block is the same `BOSS.md` the producing \
     worker was given; it is binding too.\n\
     \n\
     A finding must never require the worker to violate a repo rule or the \
     worker's own instructions. When the work-item brief's wording conflicts \
     with a current repo rule, the repo rule wins and the brief is read in \
     its light. That conflict is not a finding.\n\
     \n\
     Example: a brief that says \"add a screenshot of each new view to the \
     PR\" is satisfied by `boss attach --caption` screenshots with those \
     captions listed in the PR body. Demanding images, image URLs, or GitHub \
     uploads in the PR body would require violating the attach-only \
     screenshot rule.\n\
     \n\
     ### Screenshots\n\
     \n\
     A PR that changes what the Boss macOS app (`tools/boss/app-macos`) shows \
     must carry before/after screenshot attachments for each visual state it \
     touches, and its body must list them (or name a state that could not be \
     captured and why). A missing list is a finding.\n\
     \n\
     Screenshot evidence lives in Boss attachments (`boss attach --caption`), \
     not on GitHub. Verify that the PR body lists each screenshot's caption \
     and how it was produced. Do not demand images or image URLs in the PR \
     body, as committed files, or as GitHub uploads. If you cannot see the \
     attachments themselves, say so as a coverage limitation — never claim \
     they are missing, and never raise a finding that the images are absent \
     from the PR body or GitHub.\n\
     \n";

/// How a finding states what the author must do, for every reviewer whose
/// output schema has a `required_changes` array.
pub const REQUIRED_CHANGES_GUIDANCE: &str = "## Required changes — list each one\n\
     \n\
     Whatever the author must do about a finding goes in that finding's required \
     changes or becomes its own finding. Never leave a required change in an \
     aside or a closing remark; a remark the author is not required to act on \
     must say so (\"Not required:\").\n\
     \n\
     - When a finding needs two or more changes (for example, a test for one \
     call site and a test for a second), add `required_changes`: an array with \
     one entry per change, including the main one. Do not repeat the list in \
     the finding's prose.\n\
     - When it needs one change, omit `required_changes` and keep the finding \
     as short as usual.\n\
     \n\
     This governs how a finding is written. It is not a reason to add findings \
     or change severities.\n\
     \n";

/// [`REQUIRED_CHANGES_GUIDANCE`] for the reviewer whose schema has no
/// `required_changes` array, so the list lives in `detail`.
pub const REQUIRED_CHANGES_IN_DETAIL_GUIDANCE: &str = "## Required changes — list each one\n\
     \n\
     Whatever the author must do about a finding goes in that finding's required \
     changes or becomes its own finding. Never leave a required change in an \
     aside or a closing remark; a remark the author is not required to act on \
     must say so (\"Not required:\").\n\
     \n\
     - When a finding needs two or more changes, end its `detail` with \
     `Required changes:` and a numbered list, one change per item, including \
     the main one.\n\
     - When it needs one change, keep the finding as short as usual, with no \
     list.\n\
     \n\
     This governs how a finding is written. It is not a reason to add findings \
     or change severities.\n\
     \n";

/// Supervisor-only continuation of [`REPO_RULE_PRECEDENCE_GUIDANCE`]: drop
/// leaf findings that contradict a repo rule, and do not re-raise a
/// worker's cited-rule rejection unless the leaf cites an overriding rule.
pub const SUPERVISOR_REPO_RULE_DROP_GUIDANCE: &str = "Drop any leaf finding that contradicts a \
     repo rule or would require the worker to violate one; put it in \
     `rejected` with that reason. A finding a worker already rejected with a \
     cited repo rule is not re-raised unless the leaf cites a later or more \
     specific rule that actually overrides it. Restating the original \
     brief's wording is not an override.\n\
     \n";

/// Render an authoritative reviewer-prompt block for a set of deterministic
/// supersession flag lines (from the engine's `hit_lines` helper). Returns an empty string when
/// there are no flags, so the caller can unconditionally interpolate it.
///
/// The block is phrased so the reviewer must *verify a design-doc citation*
/// for each flagged claim — the reviewer's job is verification, the engine's
/// job (this scan) is to guarantee the claim is not silently overlooked.
pub fn render_supersession_flag_block(flag_lines: &[String]) -> String {
    if flag_lines.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str("## Supersession-claim citation check (engine-flagged) — CRITICAL\n\n");
    out.push_str(
        "For EACH flagged replacement or obsolescence claim below, require design authorization: \
         verify a specific design doc citation (path + section), read it, and raise a `regression` \
         finding if it is absent or does not support replacement. A clean build, apparent dead \
         code, or this PR removing the only caller is not authorization. The finding should require restoring the removed surface \
         or escalating; do not accept the narrative at face value.\n\nFlagged phrases:\n\n",
    );
    for line in flag_lines {
        out.push_str(&format!("- {line}\n"));
    }
    out.push('\n');
    out
}

/// Render an authoritative reviewer-prompt block for a set of deterministic
/// Boss-construct-id sweep lines (from the engine's `hit_lines` helper). Returns an empty
/// string when there are no hits, so the caller can unconditionally
/// interpolate it.
///
/// The block converts each hit into a forced disposition: the reviewer must
/// either raise it as an `agent_isms` finding or explicitly state why it is
/// not one. It does not decide the disposition itself — like
/// [`render_supersession_flag_block`], it guarantees the candidate is not silently
/// overlooked.
pub fn render_boss_construct_sweep_block(flag_lines: &[String]) -> String {
    if flag_lines.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str("## Boss work-item id sweep (engine-computed) — CRITICAL\n\n");
    out.push_str(
        "The engine's deterministic scan found bare Boss work-item id tokens \
         (`T<n>`/`P<n>`) in this PR's added diff lines and/or its title or \
         description. In a Boss-managed repo every such bare token IS a Boss \
         work-item id — there is no other tracker using this format. \
         Pre-existing `T<n>`/`P<n>` references already in the repo are \
         earlier leaks and never legitimize new ones, and an id appearing in \
         this prompt's own Task description is evidence FOR a violation if \
         the worker echoed it into the PR, not evidence the id is ordinary \
         project vocabulary — see the agent-isms rubric's Boss-construct \
         sub-rule above.\n\n\
         For EACH candidate below you MUST either raise it as an \
         `agent_isms` finding, or explicitly state in your review why it is \
         not one. Silently skipping a candidate is not an acceptable \
         disposition.\n\n\
         Candidates:\n\n",
    );
    for line in flag_lines {
        out.push_str(&format!(
            "- candidate Boss-construct reference {line} — you must either flag it as a finding or state why it is not one.\n"
        ));
    }
    out.push('\n');
    out
}

/// Render the shared "Required output — CRITICAL" verdict-submission
/// contract block embedded in both the supervisor's and the post-merge
/// reviewer's initial prompt: the write-then-submit steps and the exact
/// `boss propose review-verdict` invocation. Both roles submit the same
/// [`crate::supervisor_types::SupervisorVerdict`] shape through the same
/// command, so this text — including a future flag rename or a new
/// required field in the write-then-submit contract — must never drift
/// between the two prompts. The caller appends its own `Schema:` section
/// immediately after, since the JSON schema itself differs per role.
pub fn render_verdict_submission_block(batch_id: &str, body_path: &str) -> String {
    format!(
        "## Required output — CRITICAL\n\
         \n\
         You must submit exactly one structured verdict while this session is alive.\n\
         \n\
         1. Write the JSON object below to this exact engine-owned body file:\n\
         \n\
         `{body_path}`\n\
         \n\
         2. Submit it immediately with:\n\
         \n\
         ```sh\n\
         \"$BOSS_BIN\" propose review-verdict --batch-id {batch_id} --verdict-file \"{body_path}\"\n\
         ```\n\
         \n\
         The command validates the verdict immediately. If it rejects the file, correct the\n\
         reported field errors and submit again before ending your turn. Do not put the JSON\n\
         in your final response: transcript recovery is intentionally unavailable for batch\n\
         reviews. The one body-file write and this local `\"$BOSS_BIN\" propose` call are permitted;\n\
         do not edit repository files or publish anything.\n",
        body_path = body_path,
        batch_id = batch_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_rule_guidance_says_instruction_files_are_already_loaded() {
        assert!(REPO_RULE_PRECEDENCE_GUIDANCE.contains("already included in your prompt; do not re-read"));
        assert!(REPO_RULE_PRECEDENCE_GUIDANCE.contains("take the new version from the diff"));
        assert!(!REPO_RULE_PRECEDENCE_GUIDANCE.contains("instruction files in the checkout"));
    }
}
