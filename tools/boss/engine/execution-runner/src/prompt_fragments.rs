//! Shared text fragments used verbatim across multiple agent-prompt
//! renderers.
//!
//! Several agent prompts (see [`crate::pr_review`],
//! [`crate::automation_triage`]) end with an identical `## Boundaries` +
//! `## Probes` block. Keeping one copy here prevents the renderers from
//! drifting apart and makes an intentional wording change a one-line edit.
//!
//! Note that not every prompt shares this fragment: renderers with
//! *intentionally* different boundaries wording keep their own copy —
//! [`crate::answer_agent`] widens the first rule to "inside or outside"
//! (a strictly read-only agent) and omits the probes section,
//! and [`crate::worker_setup`] names a concrete sibling-workspace path and
//! adds a work-taxonomy sentence. Do not fold those onto this fragment
//! without matching each site's semantics.
//!
//! [`absolute_paths_fragment`], by contrast, IS shared by every worker
//! prompt — the harness behaviour it describes is not worker-kind-specific.

/// The `## Boundaries` + `## Probes` block shared verbatim by the
/// `pr_review` and `automation_triage` agent prompts.
///
/// The string starts at the `## Boundaries` heading and ends with a trailing
/// newline after the probes sentence, so a caller embeds it right
/// after the blank line that precedes the boundaries section.
pub fn boundaries_and_probes_fragment() -> &'static str {
    "## Boundaries\n\
     \n\
     - Do not modify files outside your workspace. Other workspaces\n\
     belong to other workers.\n\
     - Do not modify cube's database, lease state, or workspace registry.\n\
     - `~/Library/Application Support/Boss/` is engine-only.\n\
     Never read, write, or touch it.\n\
     `bossctl` is not available to workers.\n\
     \n\
     ## Probes\n\
     \n\
     Messages may arrive between turns. Treat them as questions from a\n\
     human reviewer — short, specific answers.\n"
}

/// The post-rebase verification sentence every worker gets by default.
const AFTER_REBASE_BUILD_SENTENCE: &str = "After a rebase, re-run the builds and tests affected by the upstream changes and conflict resolutions before pushing, even when the rebase looked clean.";

/// The post-rebase sentence for a `ci_as_build` treated run: resolve, push, and let the PR's CI run be the build.
const AFTER_REBASE_CI_AS_BUILD_SENTENCE: &str = "After a rebase, do not re-run the full builds and tests before pushing: push the rebased branch and treat the PR's CI run as the build, as the \"CI is your build\" section of this prompt describes. Building or testing an individual target while you resolve a conflict is fine.";

/// Publication-time freshness check shared by PR-producing briefs and driver rules.
pub fn prepush_rebase_fragment() -> String {
    prepush_rebase_fragment_for(false)
}

/// [`prepush_rebase_fragment`], with the post-rebase build-and-test sentence
/// replaced by the `ci_as_build` treatment's when `ci_as_build` is set.
pub fn prepush_rebase_fragment_for(ci_as_build: bool) -> String {
    let after_rebase = if ci_as_build {
        AFTER_REBASE_CI_AS_BUILD_SENTENCE
    } else {
        AFTER_REBASE_BUILD_SENTENCE
    };
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    format!(
        "### Before every PR branch push\n\n\
         Stacked changes are not supported. Never create, bind, or retarget a PR to any branch other than the repository default branch. If required code exists only in another open PR, stop and declare blocked with `--answer-type link-prerequisite-task --prerequisite-pr <that PR's URL>` so the engine links the task that owns that PR and holds this work until the PR lands in the default branch. Use `create-prerequisite-task` only when no open task owns the PR. Wait until its PR lands in the default branch before continuing; do not base work on its branch, auto-retarget, or treat a merge into another branch as completion.\n\n\
         Before the first push and every later push (`{cube} pr create` or `{cube} pr update`), fetch and compare the branch's base with its current upstream tip; do not rely on the base recorded at dispatch or an earlier check. Use `{cube} workspace local-rebase --pr <bound-pr-number> --json` for an existing PR: it resolves the actual GitHub remote and PR base, which must be the repository default branch. Before a PR exists, use the same flow with `{cube} workspace local-rebase --base <intended-pr-base-branch> --json`, naming the repository default branch: the engine refuses to complete a new PR whose base is any other branch.\n\n\
         The command fetches that remote and rebases the preserved working-copy history onto the freshly fetched tracking ref without publishing, repositioning the working copy, or collapsing commits. Use `jj` and the returned `destination` to compare ancestry and inspect the result. If the base has advanced, the branch must include the latest base before pushing.\n\n\
         When the rebase leaves conflicts, the same command resolves the mechanical ones before it reports: it runs the engine's deterministic conflict resolvers over the conflicted commits, from the base upward. Lockfiles (`MODULE.bazel.lock`, `Cargo.lock` and other package-manager lockfiles) are regenerated with their own tool, and insertions both sides made at the same spot are both kept. The `mechanical_resolution` field of its output lists what was `resolved` and what is `remaining` for you; fully mechanical resolutions are already recorded for conflict telemetry. For a mixed result, record all resolved and remaining paths together after completing the hand resolution. Never hand-edit or hand-merge `MODULE.bazel.lock` or `Cargo.lock`, and never settle a lockfile conflict by taking one side. If a lockfile is still conflicted, the manifest beside it (`MODULE.bazel`, `Cargo.toml`) is conflicted: resolve the manifest and run the command again. If the command fails because a resolver failed, it changed nothing: fix the cause it names and run it again. Use this command for a pre-push rebase, not a raw `jj rebase` with hand resolution. After any other rebase that reports conflicts (a raw `jj rebase`, `{cube} workspace rebase`), run `{boss} engine conflicts resolve-rebase --destination <the revision you rebased onto>` before resolving anything by hand.\n\n\
         Resolve every conflict it leaves, in every conflicted commit from the base upward, integrating both sides' intent; never discard upstream changes, take either side wholesale, drop commits, squash, or reword existing descriptions. Preserve published PR bookmarks after rebasing.\n\n\
         {after_rebase} Verify with `jj` that no commit to be pushed has unresolved conflicts. If the rebase or resolution cannot be completed cleanly, stop and report the conflicting files and reason; never push a half-resolved branch. Only then publish with the existing PR tooling.\n\n"
    )
}

/// The one-sentence rule for a command a worker deliberately runs in the
/// background: declare the wait, and never idle in a wait-loop without one.
///
/// This is the single copy of that wording for the prompts that do not carry
/// the full `## If you are waiting on a long-running job` section (triage, the
/// conflict-resolution gate). Callers put
/// their own "prefer the foreground" sentence in front of it, since what
/// counts as a long command differs per prompt. `boss` is the worker's
/// invocation of the boss binary
/// ([`boss_engine_worker_bin::WORKER_BOSS_INVOCATION`]).
pub fn background_wait_declaration(boss: &str) -> String {
    format!(
        "If you do background a long-running command, declare it with `{boss} propose wait --reason \"<what you are waiting on>\" --duration <bound>` before ending your turn, and never idle in a wait-loop without that declaration."
    )
}

/// The `## Always use absolute paths` block shared verbatim by every worker
/// prompt (standard, reviewer, triage, answer-agent).
///
/// Claude Code 2.1.257 added a permission-classifier branch that refuses to
/// auto-approve a compound Bash command pairing a `cd` with a *relative* file
/// read; 2.1.259 widened the same idea to a circuit breaker (explicitly not
/// classifier-approvable) over `grep`, `egrep`, `fgrep`, `rg`, `diff`, `git`,
/// `cp` and `mv`. An unattended `--permission-mode auto` worker that writes
/// commands in that shape stalls on a dialog nobody is watching.
///
/// Boss no longer arms the first of those branches (the Boss-data-dir fence
/// emits no `Read()` deny rule — see `worker_setup::deny_rules`), but this
/// instruction is a complement to that fix, not a substitute for it: the
/// absolute-path command shape is unaffected by either branch, and by
/// whatever the next release adds in the same vein. The engine-owned
/// boundaries are enforced by hooks regardless of how a path is spelled, so
/// nothing here relaxes a guard — it only steers the worker onto the command
/// shape that runs clean.
///
/// The string starts at the `## Always use absolute paths` heading and ends
/// with a trailing newline, so a caller embeds it right after the blank line
/// that precedes it.
pub fn absolute_paths_fragment() -> &'static str {
    "## Always use absolute paths — never `cd`\n\
     \n\
     Your shell already starts in your workspace, so a `cd` buys you nothing\n\
     and costs you the run: the agent harness refuses to auto-approve a\n\
     compound command that pairs a `cd` with a relative file read (and, for\n\
     `grep`/`rg`/`diff`/`git`/`cp`/`mv`, refuses outright), so the session\n\
     stops on a permission dialog with no human watching it.\n\
     \n\
     - Do NOT write `cd <dir> && <command>`, and do not `cd` as a separate\n\
     step either.\n\
     - Address every file and directory by its absolute path:\n\
     `cat /abs/path/to/file.rs`, `rg pattern /abs/path/to/dir`,\n\
     `sed -n '1,40p' /abs/path/to/file.rs`.\n\
     - For a tool that must run from a directory, use its own flag rather\n\
     than a `cd` — e.g. `git -C <abs dir> …`, `make -C <abs dir> …`.\n\
     \n\
     This is about the command shape, not about what you may access: the\n\
     engine's guards resolve every path the same way however it is spelled,\n\
     so writing paths in full is never a way around a boundary.\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_paths_fragment_forbids_cd_and_ends_with_a_newline() {
        let frag = absolute_paths_fragment();
        assert!(frag.starts_with("## Always use absolute paths"));
        assert!(frag.contains("never `cd`"));
        assert!(frag.contains("absolute path"));
        assert!(frag.ends_with('\n'));
    }

    #[test]
    fn fragment_has_both_headings_and_bossctl_note() {
        let frag = boundaries_and_probes_fragment();
        assert!(frag.starts_with("## Boundaries\n"));
        assert!(frag.contains("## Probes\n"));
        assert!(frag.contains("`bossctl` is not available to workers."));
        assert!(frag.ends_with("short, specific answers.\n"));
    }
}
