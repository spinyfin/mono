//! Treatment prompt text and eligibility for the `ci_as_checkleft` experiment.
//!
//! Control workers run a pre-push `checkleft run` (enforced by cube's push
//! path, the PreToolUse checkleft push guard, and the rules/prompt wording).
//! A treated worker skips that pre-push checkleft pass: it pushes directly
//! after local builds/tests, waits for CI in the same run, treats CI's
//! checkleft results like local lint output, fixes findings in-session, and
//! pushes again until green. Running individual checks locally while fixing a
//! specific lint failure remains allowed.

use std::path::Path;

use boss_protocol::ExecutionKind;

use crate::turn_end_wording::{
    CI_AS_CHECKLEFT_CLOSE, CI_AS_CHECKLEFT_STEP_PREFIX, CI_FOLLOW_BELOW, CI_RECHECK, CI_WAIT,
};
use crate::work::{TreatmentApplication, TreatmentApplications};
use crate::worker_setup::{WorkerKind, worker_kind_for_execution};

use super::ci_as_build::RULES_FILE_NO_CI_WAIT_PHRASE;

/// Heading of the treated checkleft section.
pub(crate) const HEADING: &str = "## CI is your checkleft gate";

/// Whether this launch's repository is one the treatment applies to: a local
/// workspace with Buildkite CI and a root `CHECKS.yaml` or `CHECKS.toml`. A
/// remote workspace cannot be probed from here, and a repository without
/// Buildkite CI or checkleft configuration keeps today's gate (fail closed).
pub(crate) fn eligible(workspace_path: &Path, remote_workspace: bool) -> bool {
    !remote_workspace
        && workspace_path.join(".buildkite").is_dir()
        && (workspace_path.join("CHECKS.yaml").is_file() || workspace_path.join("CHECKS.toml").is_file())
}

/// Whether `kind` is a Standard worker kind whose PR push flow is covered by
/// this treatment. Non-Standard workers (reviewers, triage, answer agents,
/// review guides, progression) and legacy `CiRemediation` runs are never
/// treated.
pub(crate) fn applies_to_execution(kind: &ExecutionKind) -> bool {
    worker_kind_for_execution(kind) == WorkerKind::Standard && !matches!(kind, ExecutionKind::CiRemediation)
}

/// Whether prompt composition applied the `ci_as_checkleft` treatment to this
/// run. Reading the decision recorded during composition instead of re-probing
/// the workspace at pane spawn guarantees the prompt and the enforcement gates
/// (env, PreToolUse guard, rules file) never diverge.
pub(crate) fn applied(applications: &TreatmentApplications) -> bool {
    applications
        .get(crate::feature_flags::flags::ci_as_checkleft::KEY)
        .is_some_and(TreatmentApplication::is_applied)
}

/// The "CI is your checkleft gate" section injected for treated runs.
pub(super) fn gate_text(run_done_seam_enabled: bool) -> String {
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let blocked_action = super::prepush_blocked_action(run_done_seam_enabled);
    let background_wait = crate::prompt_fragments::background_wait_declaration(boss);
    let read_log = super::ci_log::ci_log_advice();
    format!(
        "\n{HEADING}\n\
         \n\
         This repository runs checkleft in CI on every push. For this run, CI's checkleft step replaces the pre-push `checkleft run` gate (both cube's pre-push checkleft gate and the pre-push checkleft hook are off for this run). This section supersedes every other instruction in this prompt, the workspace rules file, and the repository's `AGENTS.md` that tells you to run `bin/checkleft run` (or `checkleft run`) before pushing, or to leave CI to the engine and not wait on it. In particular, for this run the rules file's \"{RULES_FILE_NO_CI_WAIT_PHRASE}\" does not apply: {CI_FOLLOW_BELOW}.\n\
         \n\
         What stays the same:\n\
         - The pre-push build and test gate is unchanged: still run the required local builds, tests, and compiler lint checks (such as Clippy) before pushing.\n\
         - You may still run individual checkleft checks locally while fixing a specific lint failure (or run `bin/checkleft fix` for formatting). What goes away is running a full pre-push `bin/checkleft run` before pushing. This does not waive a merge-queue CI verification contract that explicitly requires local lint evidence.\n\
         - The root-cause fix rules and done criteria are unchanged: never bypass, exclude, or weaken a failing check, except a mechanical file-count refactor the target repo documents. You are finished only when CI is green, or when a still-red target is shown with evidence to be pre-existing or environmental.\n\
         \n\
         What to do instead:\n\
         1. Once your change is built and tested, push with `{cube} pr create` or `{cube} pr update` without running a pre-push `checkleft run`.\n\
         {CI_AS_CHECKLEFT_STEP_PREFIX} {CI_WAIT}\n\
         3. Treat CI's checkleft results like local lint output: if CI's checkleft step (or another check) fails, {read_log}, fix the findings at the root cause in this session, rebase on the freshly fetched base as before, push again with `{cube} pr update`, {CI_RECHECK} Repeat until CI is green.\n\
         4. Do not declare the run finished while CI is red or still running, except when a still-red target is shown with evidence to be pre-existing or environmental, in which case say so in your final response and in the PR's evidence section (the observed base reproduction or passing rerun), never as a CI status line.\n\
         \n\
         If a CI checkleft or build check fails and the failure is attributable to your change but you cannot fix it (or it genuinely requires human approval), do NOT keep pushing and waiting in circles, and do NOT bypass checks. {blocked_action}. Escalating a blocker is correct; pushing a known-broken branch you caused is not.\n\
         \n\
         {CI_AS_CHECKLEFT_CLOSE} {background_wait}\n"
    )
}
