//! Default CI build workflow for eligible local Bazel workspaces.
//!
//! Workers push, wait for CI, and fix failures in the same session. The
//! local lint gate remains unchanged.

use std::path::Path;

use crate::turn_end_wording::{CI_AS_BUILD_CLOSE, CI_FOLLOW_BELOW, CI_RECHECK, CI_WAIT};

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

/// Wait policy for the "CI is your build" gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CiWaitPolicy {
    WaitInSession,
    ReleaseDuringCi,
}

/// The "CI is your build" section that replaces the pre-push build gate.
/// `conflict_resolution` selects the wording for a conflict-resolution
/// revision, whose local gate is the merge-correctness build.
/// `run_done_seam_enabled` selects the same blocked-escalation wording
/// the local gate uses.
/// `wait_policy` varies only the CI-following and completion steps so treated
/// and control arms keep identical local-build, post-rebase, and lint rules.
pub(super) fn gate_text(conflict_resolution: bool, run_done_seam_enabled: bool, wait_policy: CiWaitPolicy) -> String {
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
    let (override_clause, done_bullet, after_push_steps, close_line) = match wait_policy {
        CiWaitPolicy::WaitInSession => {
            let blocked_action = super::prepush_blocked_action(run_done_seam_enabled);
            let background_wait = crate::prompt_fragments::background_wait_declaration(boss);
            let read_log = super::ci_log::ci_log_advice();
            (
                format!(
                    "This section supersedes every other instruction in this prompt and in the workspace rules file that tells you to run a full build and test before pushing, to re-run builds and tests after a rebase, or to leave CI to the engine and not wait on it; wherever one of them says \"the full pre-push build and test gate\", read it as this section. In particular, for this run the rules file's \"{RULES_FILE_NO_CI_WAIT_PHRASE}\" and \"{RULES_FILE_AFTER_REBASE_PHRASE}\" do not apply: {CI_FOLLOW_BELOW}, and push after a rebase without a full local rebuild."
                ),
                "The rules for what counts as done are unchanged. You are finished only when CI is green, or when a red target is shown with evidence to be pre-existing or environmental. Do not bypass, exclude or weaken a failing check to get to green, except a mechanical file-count refactor the target repo documents.".to_owned(),
                format!(
                    "2. Then monitor the PR's CI the way you would a local build. The run does not end at the push. {CI_WAIT}\n\
                     3. If a check fails, {read_log}, fix the cause in this session, rebase on the freshly fetched base as before, push again with `{cube} pr update`, {CI_RECHECK} Repeat until CI is green.\n\
                     4. Do not declare the run finished while CI is red or still running, except when a still-red target is shown with evidence to be pre-existing or environmental, in which case say so in your final response and in the PR's evidence section (the observed base reproduction or passing rerun), never as a CI status line.\n\
                     \n\
                     If a CI check actually fails and the failure is attributable to your change but you cannot fix it, do NOT keep pushing and waiting in circles, and do NOT leave red code in the PR. {blocked_action}. Escalating a blocker is correct; pushing a known-broken branch you caused is not."
                ),
                format!("{CI_AS_BUILD_CLOSE} {background_wait}"),
            )
        }
        CiWaitPolicy::ReleaseDuringCi => (
            format!(
                "This section supersedes every other instruction in this prompt and in the workspace rules file that tells you to run a full build and test before pushing or to re-run builds and tests after a rebase; wherever one of them says \"the full pre-push build and test gate\", read it as this section. In particular, for this run the rules file's \"{RULES_FILE_AFTER_REBASE_PHRASE}\" does not apply: push after a rebase without a full local rebuild."
            ),
            "The rules for what counts as done are unchanged, except that delivery does not wait for CI to finish; the engine watches required checks on the delivered head. Do not claim CI passed. Do not bypass, exclude or weaken a failing check to get to green, except a mechanical file-count refactor the target repo documents.".to_owned(),
            format!(
                "2. Do not wait for CI or run `{boss} pr checks --wait`. Deliver the verified head as the \"Finish the worker while CI runs\" section describes.\n\
                 3. If CI has already failed before you declare delivery, report the observed failure without claiming delivery means green; the engine handles missing, cancelled, or failed CI after release."
            ),
            CI_AS_BUILD_CLOSE.to_owned(),
        ),
    };
    format!(
        "\n{HEADING} (Bazel workspace with Buildkite CI)\n\
         \n\
         This repository is a Bazel workspace and its PRs run Buildkite CI, which rebuilds and retests everything on every push on the same remote-execution pool your local builds use. For this run the PR's CI replaces {what_goes_away}. {override_clause}\n\
         \n\
         What stays the same:\n\
         - You may still build or test individual targets locally while you develop (one crate's tests while iterating, a quick `bazel build` of the target you are editing). What goes away is the full verify-everything pass before the push.\n\
         - The pre-push lint gate is unchanged: cube runs `checkleft run` in its push gate; do not run a separate pass first. Fix any findings at the root cause.\n\
         - {done_bullet}\n\
         \n\
         What to do instead:\n\
         1. {push_step} with `{cube} pr create` or `{cube} pr update`, as described elsewhere in this prompt. Do not hold the push back for a local build.\n\
         {after_push_steps}\n\
         \n\
         {close_line}\n"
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
    let read_log = super::ci_log::ci_log_advice();
    format!(
        "\n{COMBINED_HEADING} (Bazel workspace with Buildkite CI)\n\
         \n\
         This repository is a Bazel workspace and its PRs run Buildkite CI, which rebuilds, retests, and runs checkleft on every push on the same remote-execution pool your local builds use. For this run the PR's CI replaces {what_goes_away} and the pre-push `checkleft run` gate (both cube's pre-push checkleft gate and the pre-push checkleft hook are off for this run). This section supersedes every other instruction in this prompt, the workspace rules file, and the repository's `AGENTS.md` that tells you to run a full build and test before pushing, to re-run builds and tests after a rebase, to run `bin/checkleft run` (or `checkleft run`) before pushing, or to leave CI to the engine and not wait on it; wherever one of them says \"the full pre-push build and test gate\" or requires a pre-push checkleft pass, read it as this section. In particular, for this run the rules file's \"{RULES_FILE_NO_CI_WAIT_PHRASE}\" and \"{RULES_FILE_AFTER_REBASE_PHRASE}\" do not apply: {CI_FOLLOW_BELOW}, and push after a rebase without a full local rebuild or a pre-push `checkleft run`.\n\
         \n\
         What stays the same:\n\
         - You may still build or test individual targets locally while you develop (one crate's tests while iterating, a quick `bazel build` of the target you are editing). What goes away is the full verify-everything pass before the push.\n\
         - You may still run individual checkleft checks locally while fixing a specific lint failure (or run `bin/checkleft fix` for formatting). What goes away is running a full pre-push `bin/checkleft run` before pushing. This does not waive a merge-queue CI verification contract that explicitly requires local lint evidence.\n\
         - The rules for what counts as done are unchanged. You are finished only when CI is green, or when a red target is shown with evidence to be pre-existing or environmental. Do not bypass, exclude or weaken a failing check to get to green, except a mechanical file-count refactor the target repo documents.\n\
         \n\
         What to do instead:\n\
         1. {push_step} with `{cube} pr create` or `{cube} pr update`, as described elsewhere in this prompt. Do not hold the push back for a local build or a pre-push `checkleft run`.\n\
         2. Then monitor the PR's CI the way you would a local build. The run does not end at the push. {CI_WAIT}\n\
         3. If a check fails, {read_log}, treat CI's checkleft results like local lint output, fix the cause in this session, rebase on the freshly fetched base as before, push again with `{cube} pr update`, {CI_RECHECK} Repeat until CI is green.\n\
         4. Do not declare the run finished while CI is red or still running, except when a still-red target is shown with evidence to be pre-existing or environmental, in which case say so in your final response and in the PR's evidence section (the observed base reproduction or passing rerun), never as a CI status line.\n\
         \n\
         If a CI check actually fails and the failure is attributable to your change but you cannot fix it, do NOT keep pushing and waiting in circles, and do NOT leave red code in the PR. {blocked_action}. Escalating a blocker is correct; pushing a known-broken branch you caused is not.\n\
         \n\
         {CI_AS_BUILD_CLOSE} {background_wait}\n"
    )
}
