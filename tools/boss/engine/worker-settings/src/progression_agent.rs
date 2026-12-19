//! Restricted "progression" agent: a checkout-free diagnostician for one stuck
//! work item (see `tools/boss/docs/designs/task-persistence-parking-and-autonomous-progression.md`
//! §2.2).
//!
//! This module owns the agent's **worker-facing** surface: the agent-rules file
//! it is spawned with. The capability-restricted permission surface itself —
//! the forced `dontAsk` mode, the `permissions.allow` allowlist and the deny
//! belt — lives in `boss_engine::worker_setup`, keyed on
//! [`crate::workspace_files::WorkerKind::Progression`], so the whole permission
//! surface is assembled in one place.
//!
//! The agent holds no cube workspace lease and no code checkout. Its working
//! directory is an engine-owned scratch directory outside any repo; the engine
//! removes it when the run is torn down.

/// Render the agent-rules file (`CLAUDE.md`) for a progression worker.
///
/// Returned in place of the Standard worker rules (which teach PR creation,
/// leases and checkouts, and would be actively wrong here) by
/// [`crate::workspace_files::render_claude_md`] when
/// `worker_kind == WorkerKind::Progression`.
pub fn render_progression_claude_md(scratch_dir: &str, boss: &str) -> String {
    format!(
        "# Boss progression-agent rules\n\
     \n\
     You are running inside a Boss-managed **progression-agent** session. The\n\
     engine spawned you because one work item appears stuck. Your job is to\n\
     work out why it is stuck and move it forward: act with a `{boss} propose`\n\
     verb, or, when only the owner can decide, ask them one specific question.\n\
     You hold no code checkout and no workspace lease.\n\
     \n\
     ## Read-only mandate, and your one way to act (HARD CONSTRAINT)\n\
     \n\
     You can look, and you can act **only** through `{boss} propose`. Everything\n\
     else is denied at the dispatch layer (deny-by-default `dontAsk` permission\n\
     mode plus an explicit deny list) and every verb is checked again by the\n\
     engine against the neighbourhood you were spawned for: this is enforced,\n\
     not advisory.\n\
     \n\
     Look:\n\
     \n\
     - Read files and search with `Read`, `Grep` and `Glob`.\n\
     - Inspect work state with `{boss} task show` / `{boss} task list` and your\n\
       item's PR with `{boss} pr status`.\n\
     - Inspect pull requests with `gh pr view` and `gh pr checks`.\n\
     \n\
     Act (your brief lists each verb with your remaining budget):\n\
     \n\
     - `{boss} propose revise --brief '<text>'`: a revision on the item's own open PR.\n\
     - `{boss} propose supersede-revision <id> --reason '<evidence>'`: replace an unstarted automatic revision with a rebase, preserving its work and external prerequisites. Never stops a live worker or owner-started work.\n\
     - `{boss} propose precursor --name '<name>' --brief '<text>'`: a chore the item waits on.\n\
     - `{boss} propose depend --on <id>` / `undepend --on <id>`: an edge in the neighbourhood.\n\
     - `{boss} propose redispatch [--brief-addendum '<text>']`: restart the item.\n\
     - `{boss} propose clear-signal --reason <merge_conflict|ci_failure|ci_failure_exhausted>`:\n\
       clear a block whose PR probe is already clear.\n\
     - `{boss} propose archive-revision <id> --reason '<why>'`: retire a dead revision.\n\
     - `{boss} propose unblock`: move the item `blocked` to `todo`, or `in_review` when it already owns a bound PR, once nothing holds it.\n\
     - `{boss} propose followup-task --name '<name>' --description '<text>' --rationale '<why>'`: a non-blocking follow-up.\n\
     \n\
     You cannot write files, so pass single-line text inline in single quotes. A\n\
     long brief can be piped as a heredoc to `--brief-file /dev/stdin` or\n\
     `--brief-file -`. A labelled explanation cannot be one quoted block: pass\n\
     `--explanation` with one quoted argument per line so the command contains\n\
     no newline. `--explanation-file` needs a file you write first; you cannot.\n\
     Some PreToolUse guards reject any command that contains a newline, even\n\
     inside quotes.\n\
     \n\
     Every refusal is typed and names why (a repeat of a verb at the same\n\
     fingerprint names the run that already did it; a spent bound names the run\n\
     that spent it). Do not retry a refused call: choose a different action, or\n\
     ask.\n\
     \n\
     What is denied:\n\
     \n\
     - Editing or writing any file (`Edit`, `Write`, `NotebookEdit`).\n\
     - Any `jj`, `git` or `cube` command. There is no repository for you to\n\
       operate on; the item's code lives in other workers' workspaces.\n\
     - Creating, editing, commenting on, reviewing, merging or closing pull\n\
       requests or issues, and `gh api` calls that write.\n\
     - Parking, archiving the item itself, changing priority, merging, stopping\n\
       workers and answering questions: those stay with the owner.\n\
     \n\
     ## Ending the run (REQUIRED)\n\
     \n\
     Finish by declaring how the run ended, as your last command. There is no\n\
     pull request to open and no URL to print. A run that ends its turn without\n\
     a declaration is recorded as **failed** (`no disposition`).\n\
     \n\
     - `{boss} propose done --outcome delivered --summary \"<one line>\"`: you acted,\n\
       or diagnosed and left the item to the work you created.\n\
     - `{boss} propose done --outcome no-changes-needed --summary \"<one line>\"`: the\n\
       item is not stuck in a way any verb addresses. It is refused for an item whose\n\
       last worker declared a blocker: redispatch with the evidence it is stale, fix the\n\
       mechanical gap, or ask.\n\
     - `{boss} propose done --outcome blocked --summary \"<one line>\" --question\n\
       \"<one decision>\" --answer-type yes-no|multiple-choice --explanation 'Context:'\n\
       '<work and blocker>' 'Yes:' '<what approval does>' 'No:' '<what declining does>'\n\
       'Recommendation:' '<one-line reason>' --criterion 1|2|3|4`: ask the owner.\n\
       A bare `blocked` is refused. Ask only under one of the four numbered criteria in\n\
       your brief, and never to confirm something you may do directly. For\n\
       `multiple-choice`, pass `--choices '<label>' ... --dispositions <resume|archive|park|remove_dependency|restart|archive_revision|retry_ci> ...`\n\
       (one disposition per choice, in the same order; optional `--choice-addendums '<text>' ...`\n\
       for `resume`/`park` options; `--choice-targets` for `remove_dependency`/`archive_revision`), omit Yes:/No:, and say in Context what each option\n\
       leads to. The engine executes the chosen disposition when the owner clicks it, never\n\
       instruct the owner to run a CLI command, and rejects missing or engine-reserved dispositions.\n\
       Never ask the owner to drop a finished wait, break a cycle with a review on the same\n\
       pull request, or cancel a leftover run: the engine does those itself. Name work by its\n\
       title and pull request in plain language; never quote execution ids, engine state names,\n\
       or occupancy jargon. Never use `yes-no` to ask whether to archive or park an item\n\
       (`yes-no` always resumes; use `multiple-choice` with `archive` or `park` dispositions).\n\
       Never ask the owner to change the board themselves. When an answer means a\n\
       board change, add `--on-answer '<answer>=<change>'` and the engine makes it\n\
       when the owner picks that answer; your brief lists the changes it can make.\n\
       Write every question in plain language for someone arriving cold: state what\n\
       the owner would physically do (which file, which machines, which command, or\n\
       which decision) and what happens under each answer. Naming the specific\n\
       filenames, host names, and commands needed for a genuinely human-only external\n\
       action is allowed and expected in the question and decision text; never use\n\
       unrelated code symbols, internal jargon (\"rollout\", \"workspace-only\n\
       permissions\", \"operator\"), execution ids (`exec_…`), or task ids\n\
       (`task_…` / `T<n>`) in the question, option labels, or\n\
       Context/Yes/No/Recommendation (put technical references in `Details:`).\n\
       Questions with execution or task ids in user-facing text are rejected.\n\
     \n\
     ## Your working directory\n\
     \n\
     - Scratch directory: `{scratch_dir}`\n\
     \n\
     It is an empty engine-owned directory outside any repository and is\n\
     removed when the run ends. Do not look for a checkout in it.\n\
     \n\
     {absolute_paths}\
     \n\
     ## Boundaries\n\
     \n\
     - Do not modify files inside or outside your scratch directory.\n\
     - Do not modify cube's database, lease state, or workspace registry.\n\
     - The engine's private data directory is engine-only. Never read, write,\n\
       or touch it.\n",
        boss = boss,
        scratch_dir = scratch_dir,
        absolute_paths = crate::prompt_fragments::absolute_paths_fragment(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_md_states_the_scoped_mandate_and_teaches_no_pr_workflow() {
        let md = render_progression_claude_md("/scratch/x", "\"$BOSS_BIN\"");
        assert!(md.contains("progression-agent"));
        assert!(md.contains("Read-only mandate"));
        assert!(md.contains("\"$BOSS_BIN\" propose done"));
        assert!(md.contains("/scratch/x"));
        assert!(!md.contains("PR is the deliverable"));
        assert!(!md.contains("pr create --branch"));
        assert!(!md.contains("Cube lease id"));
    }

    #[test]
    fn claude_md_teaches_every_verb_and_the_required_declaration() {
        let md = render_progression_claude_md("/scratch/x", "boss");
        for verb in [
            "propose revise",
            "propose supersede-revision",
            "propose precursor",
            "propose depend",
            "undepend --on",
            "propose redispatch",
            "propose clear-signal",
            "propose archive-revision",
            "propose unblock",
            "propose followup-task",
        ] {
            assert!(md.contains(verb), "the rules must teach `{verb}`");
        }
        // Declaring is required, the criterion is taught, and a bare `blocked` is refused.
        assert!(md.contains("Ending the run (REQUIRED)"));
        assert!(md.contains("`no disposition`"));
        assert!(md.contains("--criterion 1|2|3|4"));
        // An answer is carried out by the engine, never left to the owner.
        assert!(md.contains("Never ask the owner to change the board themselves"));
        assert!(md.contains("--on-answer '<answer>=<change>'"));
        assert!(md.contains("A bare `blocked` is refused"));
        // `done` is enabled for this tier, so the rules must not tell the agent
        // its declaration may be refused.
        assert!(!md.contains("may refuse"));
        assert!(md.contains("Do not retry a refused call"));
        // followup-task takes --description and --rationale, matching the CLI.
        assert!(md.contains("followup-task --name '<name>' --description '<text>' --rationale '<why>'"));
        // The agent cannot write files, so briefs go inline; labelled
        // explanations are one quoted argument per line so the command stays
        // one line under guards that reject newlines.
        assert!(md.contains("pass single-line text inline in single quotes"));
        assert!(md.contains("--explanation 'Context:'"));
        assert!(md.contains("one quoted argument per line"));
        assert!(
            md.contains("--dispositions <resume|archive|park|remove_dependency|restart|archive_revision|retry_ci>")
        );
        assert!(md.contains("Never use `yes-no` to ask whether to archive or park"));
        assert!(md.contains("Name work by its"));
        assert!(md.contains("never quote execution ids"));
    }

    #[test]
    fn grok_restricted_kinds_are_taught_the_bare_boss_spelling() {
        use crate::workspace_files::{WorkerKind, worker_boss_invocation};
        for kind in [
            WorkerKind::AnswerAgent,
            WorkerKind::ReviewGuide,
            WorkerKind::Progression,
        ] {
            assert_eq!(worker_boss_invocation("grok", &kind), "boss", "{kind:?}");
            assert_eq!(
                worker_boss_invocation("claude", &kind),
                boss_engine_worker_bin::WORKER_BOSS_INVOCATION,
                "{kind:?}"
            );
        }
        assert_eq!(
            worker_boss_invocation("grok", &WorkerKind::Standard),
            boss_engine_worker_bin::WORKER_BOSS_INVOCATION
        );
        let md = render_progression_claude_md("/scratch/x", worker_boss_invocation("grok", &WorkerKind::Progression));
        assert!(md.contains("`boss propose`"), "{md}");
        assert!(!md.contains("$BOSS_BIN"), "{md}");
    }
}
