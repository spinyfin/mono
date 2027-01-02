//! Worker waiting guidance and the final render that applies the native
//! waiting policy. The installed runtime waits for commands in its own way;
//! the render removes the end-turn waiting guidance from assembled prompts
//! and rules.
//!
//! The constants below are the fragments prompt builders emit. They are not
//! the shipped policy: [`native::render`] rewrites them into the final native
//! wording.

mod native;

/// Apply the native waiting policy after all prompt/rules fragments are
/// assembled.
pub fn apply(text: &str) -> String {
    native::render(text)
}

/// Opens the prompt section that teaches the wait verb.
pub const WAIT_PROTOCOL_HEADING: &str = "\n## If you are waiting on a long-running job\n\n";

/// Closes the prompt section that teaches the wait verb.
pub const WAIT_PROTOCOL_END: &str = "Total wait-extension per execution is also capped.\n";

/// Triage runs are finalised at their first stop, so they must not wait by
/// ending the turn.
pub const STOP_ENDS_RUN: &str = "This run ends the moment you stop, so never end your turn to wait for a command.";

/// How a run waits for the CI of the PR it just pushed.
pub const CI_WAIT: &str = "Do not watch CI inside your turn: run `\"$BOSS_BIN\" propose wait --reason \"CI on the pushed PR\" --duration <expected>`, end your turn, and when you are next prompted check once with `gh pr checks <pr-number>` (add `-R <owner/repo>`, taken from the PR URL, because a jj workspace has no `.git`). If required checks are still running, declare another wait and end your turn again.";

/// Step 2 of the CI section that also delegates `checkleft` to CI.
pub const CI_AS_CHECKLEFT_STEP_PREFIX: &str = "2. The run does not end at the push.";

pub const CI_AS_BUILD_CLOSE: &str = "Do not wrap `bazel build`, `bazel test`, `bazel run` or `checkleft run` in a shell `timeout`. Run short commands in the FOREGROUND and read each exit code directly.";

pub const CI_AS_CHECKLEFT_CLOSE: &str = "Do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout`. Run short commands in the FOREGROUND and read each exit code directly.";

pub const BAZEL_GATE_FOREGROUND: &str = "Run short commands in the FOREGROUND and read each exit code directly. Long-running build-class commands (Bazel, checkleft, test suites) are different.";

pub const WEDGED_DIAGNOSE: &str = "inspect that invocation's logs rather than guessing at the cause.";

pub const CONFLICT_GATE_BUILD: &str = "Treat the build as a long command and read its real exit code.";

pub const REPO_GATE_RUN: &str = "Run short commands in the FOREGROUND and read each exit code directly. For a long build or test, run it in the background with its output and exit code in a log file, declare `\"$BOSS_BIN\" propose wait`, end your turn, and read the log once when next prompted. Report the commands and their exit codes in your final response.";

pub const LONG_COMMANDS_POINTER: &str = "Follow the \"Long-running build and test commands\" section in the worker rules (no shell `timeout`; run a long build or test in the background behind `propose wait` and end your turn; inspect only this invocation's logs).";

pub const STILL_RUNNING_INSTEAD: &str = "wait for a still-running command behind `propose wait`";

pub const CI_RERUN_WAIT: &str = "Do not watch the re-run inside your turn: publish the rebased head, run `\"$BOSS_BIN\" propose wait --reason \"CI re-run\" --duration <expected>`, end your turn, and check `gh pr checks` once when you are next prompted. While required checks are still running, declare another wait and end your turn again. Once they have finished:";

pub const CI_RERUN_SETTLED: &str = "so call it only after every required check has finished.";

/// What a CI-as-build section says after a fix has been pushed.
pub const CI_RECHECK: &str = "declare another wait and end your turn.";

pub const CI_FOLLOW_BELOW: &str = "follow CI as described below";

/// Completes "rebase and push onto current origin/main" on the queue repair's
/// head-CI route. The engine verifies the jobs when delivery is declared.
pub const QUEUE_HEAD_CI: &str = ". Every captured failed Buildkite job must pass on that exact head. Do not watch it inside your turn: run `\"$BOSS_BIN\" propose wait --reason \"CI on the pushed head\" --duration <expected>`, end your turn, and when you are next prompted run the delivery command below; the engine verifies the jobs itself. If it answers that a job has not passed, read that job: if it is still running, declare another wait and end your turn again; if it failed, fix it.";

pub const QUEUE_MAIN_ADVANCES: &str = "`main` advancing afterwards does not invalidate this, so do not rebase or start CI again because it moved. Rebase again only if GitHub reports a conflict: then push, declare another wait and end your turn.";

// Also appears as literal text in the driver's checkleft preamble sentence.
const CHECKLEFT_PREAMBLE_CI: &str = "Check CI after pushing, behind `propose wait`,";

/// What follows the wait rule in the long-running commands rules section.
pub const DIAGNOSE_PREFIX: &str = "To diagnose a command,";
