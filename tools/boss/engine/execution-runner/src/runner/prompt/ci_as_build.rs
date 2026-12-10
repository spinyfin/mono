//! Default CI build workflow for eligible local Bazel workspaces.
//!
//! Workers push, wait for CI, and fix failures in the same session. The
//! local lint gate remains unchanged.

use std::path::Path;

/// The one command a worker waits on CI with. This is the wait
/// method the CI-remediation brief already teaches, so the workflow does
/// not depend on any other command that a separate experiment may block.
pub(super) const CI_WAIT_COMMAND: &str = "gh pr checks <pr-number> --watch";

/// Whether this launch's repository is one the CI workflow applies to: a
/// Bazel workspace whose PRs run Buildkite CI, composed on the local
/// filesystem. A remote workspace cannot be probed for the Buildkite marker
/// from here, so it keeps today's gate.
pub(super) fn eligible(workspace_path: &Path, bazel_workspace: Option<bool>, remote_workspace: bool) -> bool {
    bazel_workspace == Some(true) && !remote_workspace && workspace_path.join(".buildkite").is_dir()
}

/// The sentence of the workspace rules file that tells a worker not to wait on
/// CI. The rules file is shared across repositories, so the CI section quotes
/// it to name exactly what it overrides.
pub(crate) const RULES_FILE_NO_CI_WAIT_PHRASE: &str = "Do not babysit CI with `gh pr checks` or `gh pr view` loops";

/// The post-rebase sentence of the workspace rules file the CI section
/// overrides, quoted for the same reason.
pub(crate) const RULES_FILE_AFTER_REBASE_PHRASE: &str = "After a rebase, re-run the builds and tests affected by the upstream changes and conflict resolutions before pushing";

/// Heading of the CI build section. Combined with `ci_as_checkleft` uses
/// [`COMBINED_HEADING`] instead.
pub(crate) const HEADING: &str = "## CI is your build";

/// Heading of the combined build-and-checkleft section when the checkleft treatment
/// applies alongside the default CI build workflow.
pub(crate) const COMBINED_HEADING: &str = "## CI is your build and checkleft gate";

/// The "CI is your build" section that replaces the pre-push build gate.
/// `conflict_resolution` selects the wording for a conflict-resolution
/// revision, whose local gate is the merge-correctness build.
/// `run_done_seam_enabled` selects the same blocked-escalation wording
/// the local gate uses.
pub(super) fn gate_text(conflict_resolution: bool, run_done_seam_enabled: bool) -> String {
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let what_goes_away = if conflict_resolution {
        "the merge-correctness build and affected-test run you would otherwise do before pushing the resolution"
    } else {
        "the clean `bazel build` and `bazel test` of everything you touched that you would otherwise do before pushing"
    };
    let push_step = if conflict_resolution {
        "Resolve every conflict, confirm with `jj` that no commit to be pushed still has one, then push the resolution"
    } else {
        "When the change is ready, push it"
    };
    let blocked_action = super::prepush_blocked_action(run_done_seam_enabled);
    let background_wait = crate::prompt_fragments::background_wait_declaration(boss);
    format!(
        "\n{HEADING} (Bazel workspace with Buildkite CI)\n\
         \n\
         This repository is a Bazel workspace and its PRs run Buildkite CI, which rebuilds and retests everything on every push on the same remote-execution pool your local builds use. For this run the PR's CI replaces {what_goes_away}. This section supersedes every other instruction in this prompt and in the workspace rules file that tells you to run a full build and test before pushing, to re-run builds and tests after a rebase, or to leave CI to the engine and not wait on it; wherever one of them says \"the full pre-push build and test gate\", read it as this section. In particular, for this run the rules file's \"{RULES_FILE_NO_CI_WAIT_PHRASE}\" and \"{RULES_FILE_AFTER_REBASE_PHRASE}\" do not apply: wait on CI as described below, and push after a rebase without a full local rebuild.\n\
         \n\
         What stays the same:\n\
         - You may still build or test individual targets locally while you develop (one crate's tests while iterating, a quick `bazel build` of the target you are editing). What goes away is the full verify-everything pass before the push.\n\
         - The pre-push lint gate is unchanged: run `bin/checkleft run` with no flags before you push, and fix what it reports at the root cause.\n\
         - The rules for what counts as done are unchanged. You are finished only when CI is green, or when a red target is shown with evidence to be pre-existing or environmental. Do not bypass, exclude or weaken a failing check to get to green.\n\
         \n\
         What to do instead:\n\
         1. {push_step} with `{cube} pr create` or `{cube} pr update`, as described elsewhere in this prompt. Do not hold the push back for a local build.\n\
         2. Then monitor the PR's CI the way you would a local build. The run does not end at the push. Wait in this same run with `{CI_WAIT_COMMAND}` (add `-R <owner/repo>`, taken from the PR URL, because a jj workspace has no `.git`) and keep waiting until the required checks settle. Do not poll in a loop of your own, and do not end your turn while the checks are still running.\n\
         3. If a check fails, read the failing job's log (`bk job log` for a Buildkite job, or `gh run view --log-failed`), fix the cause in this session, rebase on the freshly fetched base as before, push again with `{cube} pr update`, and wait again. Repeat until CI is green.\n\
         4. Do not declare the run finished while CI is red or still running, except when a still-red target is shown with evidence to be pre-existing or environmental, in which case say so in the PR and in your final response.\n\
         \n\
         If a CI check actually fails and the failure is attributable to your change but you cannot fix it, do NOT keep pushing and waiting in circles, and do NOT leave red code in the PR. {blocked_action}. Escalating a blocker is correct; pushing a known-broken branch you caused is not.\n\
         \n\
         Do not wrap `bazel build`, `bazel test`, `bazel run`, `checkleft run` or the CI wait in a shell `timeout`; a still-running wait is progress, so keep polling it. Prefer to run every long-running command in the FOREGROUND and read its exit code directly. {background_wait}\n"
    )
}

/// One combined gate when the CI build workflow and `ci_as_checkleft` apply to the
/// same run: no local full build/test, no pre-push `checkleft run`, wait on
/// CI. Cube's checkleft push gate and the pre-push checkleft hook are off
/// for the run. Individual local builds/tests and individual checkleft
/// checks while fixing a lint failure stay allowed.
pub(super) fn combined_gate_text(conflict_resolution: bool, run_done_seam_enabled: bool) -> String {
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let what_goes_away = if conflict_resolution {
        "the merge-correctness build and affected-test run you would otherwise do before pushing the resolution"
    } else {
        "the clean `bazel build` and `bazel test` of everything you touched that you would otherwise do before pushing"
    };
    let push_step = if conflict_resolution {
        "Resolve every conflict, confirm with `jj` that no commit to be pushed still has one, then push the resolution"
    } else {
        "When the change is ready, push it"
    };
    let blocked_action = super::prepush_blocked_action(run_done_seam_enabled);
    let background_wait = crate::prompt_fragments::background_wait_declaration(boss);
    format!(
        "\n{COMBINED_HEADING} (Bazel workspace with Buildkite CI)\n\
         \n\
         This repository is a Bazel workspace and its PRs run Buildkite CI, which rebuilds, retests, and runs checkleft on every push on the same remote-execution pool your local builds use. For this run the PR's CI replaces {what_goes_away} and the pre-push `checkleft run` gate (both cube's pre-push checkleft gate and the pre-push checkleft hook are off for this run). This section supersedes every other instruction in this prompt, the workspace rules file, and the repository's `AGENTS.md` that tells you to run a full build and test before pushing, to re-run builds and tests after a rebase, to run `bin/checkleft run` (or `checkleft run`) before pushing, or to leave CI to the engine and not wait on it; wherever one of them says \"the full pre-push build and test gate\" or requires a pre-push checkleft pass, read it as this section. In particular, for this run the rules file's \"{RULES_FILE_NO_CI_WAIT_PHRASE}\" and \"{RULES_FILE_AFTER_REBASE_PHRASE}\" do not apply: wait on CI as described below, and push after a rebase without a full local rebuild or a pre-push `checkleft run`.\n\
         \n\
         What stays the same:\n\
         - You may still build or test individual targets locally while you develop (one crate's tests while iterating, a quick `bazel build` of the target you are editing). What goes away is the full verify-everything pass before the push.\n\
         - You may still run individual checkleft checks locally while fixing a specific lint failure (or run `bin/checkleft fix` for formatting). What goes away is running a full pre-push `bin/checkleft run` before pushing. This does not waive a merge-queue CI verification contract that explicitly requires local lint evidence.\n\
         - The rules for what counts as done are unchanged. You are finished only when CI is green, or when a red target is shown with evidence to be pre-existing or environmental. Do not bypass, exclude or weaken a failing check to get to green.\n\
         \n\
         What to do instead:\n\
         1. {push_step} with `{cube} pr create` or `{cube} pr update`, as described elsewhere in this prompt. Do not hold the push back for a local build or a pre-push `checkleft run`.\n\
         2. Then monitor the PR's CI the way you would a local build. The run does not end at the push. Wait in this same run with `{CI_WAIT_COMMAND}` (add `-R <owner/repo>`, taken from the PR URL, because a jj workspace has no `.git`) and keep waiting until the required checks settle. Do not poll in a loop of your own, and do not end your turn while the checks are still running.\n\
         3. If a check fails, read the failing job's log (`bk job log` for a Buildkite job, or `gh run view --log-failed`), treat CI's checkleft results like local lint output, fix the cause in this session, rebase on the freshly fetched base as before, push again with `{cube} pr update`, and wait again. Repeat until CI is green.\n\
         4. Do not declare the run finished while CI is red or still running, except when a still-red target is shown with evidence to be pre-existing or environmental, in which case say so in the PR and in your final response.\n\
         \n\
         If a CI check actually fails and the failure is attributable to your change but you cannot fix it, do NOT keep pushing and waiting in circles, and do NOT leave red code in the PR. {blocked_action}. Escalating a blocker is correct; pushing a known-broken branch you caused is not.\n\
         \n\
         Do not wrap `bazel build`, `bazel test`, `bazel run`, `checkleft run` or the CI wait in a shell `timeout`; a still-running wait is progress, so keep polling it. Prefer to run every long-running command in the FOREGROUND and read its exit code directly. {background_wait}\n"
    )
}
