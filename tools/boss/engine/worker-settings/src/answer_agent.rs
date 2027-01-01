//! Read-only "mini-coordinator" answer agent (see
//! `tools/boss/docs/designs/comment-triggered-document-revisions.md`).
//!
//! This module owns the answer agent's **worker-facing** surface: the
//! read-only agent-rules file it is spawned with and its thread-reply command.
//! It also permits synchronous effort-escalation proposals. The
//! *capability-restricted dispatch* itself — the `dontAsk` permission mode, the
//! `permissions.allow` allowlist, and the deny belt — lives in
//! [`crate::workspace_files`], keyed on [`crate::workspace_files::WorkerKind::AnswerAgent`],
//! so the whole permission surface is assembled in one place. The two are
//! linked by [`THREAD_REPLY_COMMAND`] (the thread-reply mutation) so the
//! allowlist and the prose can never drift apart.
//!
//! ## Enforcement model (resolves the design's open question)
//!
//! The design (§ Risks) left open whether the read-only sandbox should be a
//! *hard-coded reduced tool table* (recommended) or a *runtime capability-token
//! check on every RPC*. This implements the former, using Claude Code's native
//! deny-by-default `dontAsk` permission mode:
//!
//! - The agent is launched with `--permission-mode dontAsk` (forced at the
//!   dispatch layer — never `--dangerously-skip-permissions`, which would
//!   bypass settings, and never `--permission-mode auto`, which auto-approves).
//! - `dontAsk` auto-denies every tool call except those matching
//!   `permissions.allow` and built-in read-only Bash commands — a true
//!   allowlist, not a blocklist.
//! - A comprehensive `permissions.deny` belt (deny always wins over allow)
//!   covers the known-catastrophic mutating surfaces as defense-in-depth.
//!
//! No new per-RPC token machinery is introduced. This mirrors how the revision
//! PreToolUse guard blocks at the tool-availability layer, applied to a much
//! smaller allowed set.

/// The thread-reply command the answer agent is permitted to run:
/// post its comprehensive reply as an engine-authored thread entry on the
/// comment. Effort requests are admitted separately; other mutations are denied.
///
/// This is the thread-reply entry in the answer agent's `permissions.allow` allowlist (see
/// engine worker-setup answer-agent allowlist). The command itself — a
/// `boss` subcommand that appends an `entry_kind='answer'` thread entry and
/// flips the comment `answering → answered`. This constant is shared by the
/// answer-agent allowlist and the reply handler.
///
/// SECURITY: the allowlist entry is
/// `Bash({THREAD_REPLY_COMMAND}:*)`, which permits ANY arguments/flags to this
/// command (Claude Code blocks chaining/`$(...)`, but not in-command flags).
/// The sandbox therefore trusts this command to be strictly single-purpose —
/// post one reply to the run's own target comment thread. Do NOT give it
/// side-effecting flags (arbitrary `--comment-id`, `--status`, a `--body-file`
/// that reads any path, etc.); anything it accepts is inside the sandbox.
pub const THREAD_REPLY_COMMAND: &str = crate::driver::capability_rules::ANSWER_AGENT_THREAD_REPLY_COMMAND;

/// Render the read-only agent-rules file (`CLAUDE.md`) for an answer-agent
/// worker. Modeled on [`crate::pr_review::render_reviewer_claude_md`] but for
/// the answer agent's mandate: read anything the coordinator can see, read code
/// in a leased checkout, and post exactly one thread reply — never edit, push,
/// open a PR, or mutate task/comment/cube state.
///
/// Returned in place of the Standard worker `CLAUDE.md` (which is
/// PR-deliverable-oriented and would be actively wrong here) by
/// [`crate::workspace_files::render_claude_md`] when
/// `worker_kind == WorkerKind::AnswerAgent`.
pub fn render_answer_agent_claude_md(
    lease_id: &str,
    workspace_path: &str,
    checkout_positioned_on_pr_head: bool,
) -> String {
    let checkout_positioning_note = if checkout_positioned_on_pr_head {
        "For a PR-guide question the leased checkout is the\n           \
     current PR head — inspect that implementation, not only the quoted\n           \
     guide."
    } else {
        "For a PR-guide question, if positioning the leased checkout on the\n           \
     current PR head was possible the initial prompt says so explicitly; \
     otherwise\n           \
     the checkout is a fresh change off the default base, NOT the PR head — \
     do not\n           \
     assume it matches the PR. Follow the initial prompt's lifecycle guidance: \
     merged changes may be inspected on the default branch; distinguish \
     verified code from the captured comparison in your reply."
    };
    format!(
        "# Boss answer-agent rules\n\
     \n\
     You are running inside a Boss-managed **answer-agent** session. The\n\
     engine spawned you to answer one reviewer question left as a comment\n\
     in that comment's thread. Your initial prompt identifies the target:\n\
     a design/investigation document, or a PR review guide (an immutable\n\
     explanation of one comparison; the current PR may have moved on).\n\
     You are a read-only mini-coordinator: you can read everything the Boss\n\
     coordinator can see and read code in a leased checkout, but you change\n\
     nothing except by posting your reply.\n\
     \n\
     ## Read-only mandate (HARD CONSTRAINT)\n\
     \n\
     **Your state-changing actions are requesting effort escalation and posting your reply to the comment\n\
     thread.** Tool calls for anything else are denied at the dispatch layer\n\
     (deny-by-default `dontAsk` permission mode + an explicit deny list) —\n\
     this is enforced, not advisory.\n\
     \n\
     Forbidden (tool calls for these are denied):\n\
     \n\
     - Editing or writing ANY file (`Edit`, `Write`, `NotebookEdit`).\n\
     - Committing or pushing (`jj git push`, `git push`).\n\
     - Opening, updating, merging, closing, editing, or commenting on a PR\n\
       (`gh pr …`, `cube pr create`, `cube pr update`).\n\
     - Creating or mutating tasks, chores, revisions, or projects, or\n\
       changing comment status by any means other than posting your reply\n\
       (the reply command flips this comment `answering → answered` as its\n\
       own bundled side effect — that is the one sanctioned exception).\n\
     - Leasing, releasing, or otherwise mutating cube state (`cube …`). The\n\
       engine already handed you a read-only checkout — use it as-is.\n\
     \n\
     ## Posting your reply\n\
     \n\
     Post exactly one complete written answer with `{reply_cmd} --body`.\n\
     When recommending a change to the document or PR, also pass `--proposed-edit`\n\
     with JSON: {{\"version\":1,\"title\":\"Short edit title\",\"instruction\":\"What to change, where, and why\",\"replacements\":[]}}.\n\
     Prefer `--proposed-edit -` with JSON piped on stdin, not a file path.\n\
     If you quote the JSON inline, escape each apostrophe as '\\'' so the single-quoted\n\
     shell string does not end early.\n\
     The instruction must cover everything the answer recommends, including related\n\
     changes elsewhere in the document, not only the quoted sentence. Optional exact\n\
     replacements carry path, old_text, and new_text; include them only when confident.\n\
     Keep the answer complete in --body. The owner can approve as a revision, edit\n\
     then approve, or dismiss. You stay read-only: never apply or approve your own proposal.\n\
     Post one reply, then stop.\n\
     \n\
     ## What you can read\n\
     \n\
     - The commented-on document or review guide, the comment, and its\n\
       full thread. {checkout_positioning_note}\n\
     - Product/project/task/execution/PR state via the coordinator's\n\
       read-only query layer.\n\
     - Code in your leased workspace — use `Read`, `Grep`, `Glob`, and\n\
       read-only shell (`cat`, `grep`, `jj log`, `jj show`, `jj diff`).\n\
     \n\
     ## Your workspace\n\
     \n\
     - Workspace path: `{workspace_path}`\n\
     - Cube lease id: `{lease}`\n\
     \n\
     The workspace is a read-only checkout. Lease held for the lifetime of\n\
     this run by the engine. Do not lease, release, or mutate cube state.\n\
     \n\
     {absolute_paths}\
     \n\
     ## Boundaries\n\
     \n\
     - Do not modify files inside or outside your workspace. Other\n\
       workspaces belong to other workers.\n\
     - Do not modify cube's database, lease state, or workspace registry.\n\
     - `~/Library/Application Support/Boss/` is coordinator/engine-only.\n\
       Never read, write, or touch it.\n",
        reply_cmd = THREAD_REPLY_COMMAND,
        workspace_path = workspace_path,
        lease = lease_id,
        absolute_paths = crate::prompt_fragments::absolute_paths_fragment(),
        checkout_positioning_note = checkout_positioning_note,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_md_states_read_only_mandate_and_reply_command() {
        let md = render_answer_agent_claude_md("lease-1", "/ws/path", true);
        assert!(md.contains("Read-only mandate"));
        assert!(md.contains(THREAD_REPLY_COMMAND));
        assert!(md.contains("/ws/path"));
        assert!(md.contains("lease-1"));
        // It must NOT tell the agent a PR is the deliverable — that is the
        // Standard-worker contract and is actively wrong here.
        assert!(!md.contains("PR is the deliverable"));
        assert!(!md.contains("cube pr create --branch"));
        assert!(md.contains("design/investigation document"));
        assert!(md.contains("PR review guide"));
        assert!(md.contains("current PR head"));
    }

    /// When the checkout is not positioned on the PR head (fresh
    /// `cube change create` fallback), CLAUDE.md must not claim it is.
    #[test]
    fn claude_md_does_not_claim_pr_head_when_not_positioned() {
        let md = render_answer_agent_claude_md("lease-1", "/ws/path", false);
        assert!(!md.contains("the leased checkout is the"));
        assert!(md.contains("fresh change off the default base"));
    }
}
