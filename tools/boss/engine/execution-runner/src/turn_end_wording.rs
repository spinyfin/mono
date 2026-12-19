//! Worker waiting guidance and the final render that selects a waiting policy.
//! `native_command_waiting` (default on) removes the end-turn waiting guidance
//! so the installed runtime waits for commands in its own way; when off, the
//! older `end_turn_while_waiting` switch selects between its two policies.

use boss_engine_worker_bin::WORKER_BOSS_INVOCATION;

use crate::prompt_fragments::{HARD_CAP_RULE_MARKER, background_wait_declaration};

mod native;

/// Apply the runtime waiting policy after all prompt/rules fragments are assembled.
/// The native policy takes precedence over both legacy end-turn flag settings.
pub fn apply(text: &str, options: &boss_engine_driver::LaunchOptions) -> String {
    if !options.disable_native_command_waiting {
        native::render(text)
    } else if options.restore_in_turn_polling {
        restore_in_turn_polling(text)
    } else {
        text.to_owned()
    }
}

/// Opens the prompt section that teaches the wait verb.
pub(crate) const WAIT_PROTOCOL_HEADING: &str = "\n## If you are waiting on a long-running job\n\n";

/// Closes the prompt section that teaches the wait verb.
pub(crate) const WAIT_PROTOCOL_END: &str = "Total wait-extension per execution is also capped.\n";

/// Triage runs are finalised at their first stop, so they must not wait by
/// ending the turn.
pub(crate) const STOP_ENDS_RUN: &str =
    "This run ends the moment you stop, so never end your turn to wait for a command.";

/// How a run waits for the CI of the PR it just pushed.
pub(crate) const CI_WAIT: &str = "Do not watch CI inside your turn: run `\"$BOSS_BIN\" propose wait --reason \"CI on the pushed PR\" --duration <expected>`, end your turn, and when you are next prompted check once with `gh pr checks <pr-number>` (add `-R <owner/repo>`, taken from the PR URL, because a jj workspace has no `.git`). If required checks are still running, declare another wait and end your turn again.";

/// Step 2 of the CI section that also delegates `checkleft` to CI.
pub(crate) const CI_AS_CHECKLEFT_STEP_PREFIX: &str = "2. The run does not end at the push.";

pub(crate) const CI_AS_BUILD_CLOSE: &str = "Do not wrap `bazel build`, `bazel test`, `bazel run` or `checkleft run` in a shell `timeout`. Run short commands in the FOREGROUND and read each exit code directly.";

pub(crate) const CI_AS_CHECKLEFT_CLOSE: &str = "Do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout`. Run short commands in the FOREGROUND and read each exit code directly.";

pub(crate) const BAZEL_GATE_FOREGROUND: &str = "Run short commands in the FOREGROUND and read each exit code directly. Long-running build-class commands (Bazel, checkleft, test suites) are different.";

pub(crate) const WEDGED_DIAGNOSE: &str = "inspect that invocation's logs rather than guessing at the cause.";

pub(crate) const CONFLICT_GATE_BUILD: &str = "Treat the build as a long command and read its real exit code.";

pub(crate) const REPO_GATE_RUN: &str = "Run short commands in the FOREGROUND and read each exit code directly. For a long build or test, run it in the background with its output and exit code in a log file, declare `\"$BOSS_BIN\" propose wait`, end your turn, and read the log once when next prompted. Report the commands and their exit codes in your final response.";

pub(crate) const LONG_COMMANDS_POINTER: &str = "Follow the \"Long-running build and test commands\" section in the worker rules (no shell `timeout`; run a long build or test in the background behind `propose wait` and end your turn; inspect only this invocation's logs).";

pub(crate) const STILL_RUNNING_INSTEAD: &str = "wait for a still-running command behind `propose wait`";

pub(crate) const CI_RERUN_WAIT: &str = "Do not watch the re-run inside your turn: publish the rebased head, run `\"$BOSS_BIN\" propose wait --reason \"CI re-run\" --duration <expected>`, end your turn, and check `gh pr checks` once when you are next prompted. While required checks are still running, declare another wait and end your turn again. Once they have finished:";

pub(crate) const CI_RERUN_SETTLED: &str = "so call it only after every required check has finished.";

/// What a CI-as-build section says after a fix has been pushed.
pub(crate) const CI_RECHECK: &str = "declare another wait and end your turn.";

pub(crate) const CI_FOLLOW_BELOW: &str = "follow CI as described below";

/// Completes "rebase and push onto current origin/main" on the queue repair's
/// head-CI route. The engine verifies the jobs when delivery is declared.
pub(crate) const QUEUE_HEAD_CI: &str = ". Every captured failed Buildkite job must pass on that exact head. Do not watch it inside your turn: run `\"$BOSS_BIN\" propose wait --reason \"CI on the pushed head\" --duration <expected>`, end your turn, and when you are next prompted run the delivery command below; the engine verifies the jobs itself. If it answers that a job has not passed, read that job: if it is still running, declare another wait and end your turn again; if it failed, fix it.";

pub(crate) const QUEUE_MAIN_ADVANCES: &str = "If main advances, rebase, push, declare another wait and end your turn.";

// The next four also appear as literal text: in the rebase-only revision
// clauses (`runner/prompt.rs`) and the driver's checkleft preamble sentence.
const REBASE_CI_LABEL: &str = "VCS only — not a CI skip";

const REBASE_CI_APPLIES: &str = "It does NOT exempt you from seeing CI pass.";

const REBASE_THEN_CI: &str = "then follow the PR's CI as the";

const CHECKLEFT_PREAMBLE_CI: &str = "Check CI after pushing, behind `propose wait`,";

const OLD_CI_AS_BUILD_WAIT: &str = "Wait in this same run with `\"$BOSS_BIN\" pr checks --wait --timeout 2h` and keep waiting until the required checks settle. The command resolves your session to your PR, waits for the latest pushed head, and registers a declared wait to prevent hang/nudge escalation. A timeout or missing observation is an error, never a passing result; if CI is still running, start another bounded wait. Do not poll GitHub in a loop of your own, and do not end your turn while the checks are still running.";

const OLD_CI_AS_CHECKLEFT_STEP: &str = "2. Wait for CI in this same run with `\"$BOSS_BIN\" pr checks --wait --timeout 2h` until the required checks settle. The run does not end at the push. The command resolves your session to your PR, waits for the latest pushed head, and registers a declared wait to prevent hang/nudge escalation. A timeout or missing observation is an error, never a passing result; if CI is still running, start another bounded wait. Do not poll GitHub in a loop of your own, and do not end your turn while the checks are still running.";

const OLD_CI_AS_BUILD_CLOSE: &str = "Do not wrap `bazel build`, `bazel test`, `bazel run`, `checkleft run` or the CI wait in a shell `timeout`; a still-running wait is progress, so keep polling it. Prefer to run every long-running command in the FOREGROUND and read its exit code directly.";

const OLD_CI_AS_CHECKLEFT_CLOSE: &str = "Do not wrap `bazel build`, `bazel test`, `bazel run`, `checkleft run`, or the CI wait in a shell `timeout`; a still-running wait is progress, so keep polling it. Prefer to run every long-running command in the FOREGROUND and read its exit code directly.";

const OLD_BAZEL_GATE_FOREGROUND: &str = "Prefer to run every long-running build-class command (Bazel, checkleft, tests, etc.) in the FOREGROUND and read its exit code directly. For a tool that yields a session, FOREGROUND means keep polling that session until it returns `exit_code`; it does not mean issue one invocation and discard its session handle. Backgrounding one (a trailing shell `&` or a backgrounded/asynchronous invocation) is the exception, not the default.";

const OLD_WEDGED_DIAGNOSE: &str =
    "inspect that invocation's logs rather than guessing, and keep polling a still-running command.";

const OLD_CONFLICT_GATE_BUILD: &str = "Run the build in the FOREGROUND and read its exit code directly.";

const OLD_REPO_GATE_RUN: &str = "Run them in the FOREGROUND, read each exit code directly, and report the commands and their exit codes in your final response.";

const OLD_LONG_COMMANDS_POINTER: &str = "Follow the \"Long-running build and test commands\" section in the worker rules (no shell `timeout`; keep polling a still-compiling build; inspect only this invocation's logs).";

const OLD_STILL_RUNNING_INSTEAD: &str = "keep polling a still-running command instead";

const OLD_CI_RERUN_WAIT: &str = "Wait for the re-run's required checks to settle (`\"$BOSS_BIN\" pr checks --wait --timeout 2h`; the command registers the wait and follows the latest pushed head). Then:";

const OLD_CI_RERUN_SETTLED: &str = "so actually wait for the shared CI check command to finish.";

const OLD_CI_RECHECK: &str = "and wait again.";

const OLD_CI_FOLLOW_BELOW: &str = "wait on CI as described below";

const OLD_QUEUE_HEAD_CI: &str = " and wait for every captured failed Buildkite job to pass on that exact head.";

const OLD_QUEUE_MAIN_ADVANCES: &str = "If main advances, rebase, push and wait again.";

const OLD_REBASE_CI_LABEL: &str = "VCS only — not a CI-wait skip";

const OLD_REBASE_CI_APPLIES: &str = "It does NOT exempt you from waiting on CI.";

const OLD_REBASE_THEN_CI: &str = "then wait on the PR's CI as the";

const OLD_CHECKLEFT_PREAMBLE_CI: &str = "Wait for CI after pushing";

const OLD_WAIT_BOUND: &str =
    "If a wait bound is needed (for example a polling yield), keep polling the running command instead of killing it.";

const OLD_HARD_CAP: &str = " If a hard cap is ever unavoidable for some other command, it must be at least two hours, and a timeout must never be treated as a reason to rerun the same command under the same cap.";

/// What follows the wait rule in the long-running commands rules section.
pub(crate) const DIAGNOSE_PREFIX: &str = "To diagnose a command,";

fn old_background_wait_declaration(boss: &str) -> String {
    format!(
        "If you do background a long-running command, declare it with `{boss} propose wait --reason \"<what you are waiting on>\" --duration <bound>` before ending your turn, and never idle in a wait-loop without that declaration."
    )
}

/// Put the in-turn waiting wording back into a composed prompt or rules file.
pub fn restore_in_turn_polling(text: &str) -> String {
    let boss = WORKER_BOSS_INVOCATION;
    let wait = background_wait_declaration(boss);
    let old_wait = old_background_wait_declaration(boss);

    // The long-running section first: it holds the wait rule too, but replaces
    // it with its own sentence. A preamble that already states the hard cap
    // never had it repeated here.
    let hard_cap = if text.contains(HARD_CAP_RULE_MARKER) {
        ""
    } else {
        OLD_HARD_CAP
    };
    let mut restored = text.replace(
        &format!("{wait} {DIAGNOSE_PREFIX}"),
        &format!("{OLD_WAIT_BOUND}{hard_cap} {DIAGNOSE_PREFIX}"),
    );

    let checkleft_step = format!("{CI_AS_CHECKLEFT_STEP_PREFIX} {CI_WAIT}");
    let pairs: [(&str, &str); 21] = [
        (STOP_ENDS_RUN, &old_wait),
        (&checkleft_step, OLD_CI_AS_CHECKLEFT_STEP),
        (CI_WAIT, OLD_CI_AS_BUILD_WAIT),
        (CI_AS_BUILD_CLOSE, OLD_CI_AS_BUILD_CLOSE),
        (CI_AS_CHECKLEFT_CLOSE, OLD_CI_AS_CHECKLEFT_CLOSE),
        (BAZEL_GATE_FOREGROUND, OLD_BAZEL_GATE_FOREGROUND),
        (WEDGED_DIAGNOSE, OLD_WEDGED_DIAGNOSE),
        (CONFLICT_GATE_BUILD, OLD_CONFLICT_GATE_BUILD),
        (REPO_GATE_RUN, OLD_REPO_GATE_RUN),
        (LONG_COMMANDS_POINTER, OLD_LONG_COMMANDS_POINTER),
        (STILL_RUNNING_INSTEAD, OLD_STILL_RUNNING_INSTEAD),
        (CI_RERUN_WAIT, OLD_CI_RERUN_WAIT),
        (CI_RERUN_SETTLED, OLD_CI_RERUN_SETTLED),
        // Before `CI_RECHECK`, which is part of it.
        (QUEUE_MAIN_ADVANCES, OLD_QUEUE_MAIN_ADVANCES),
        (CI_RECHECK, OLD_CI_RECHECK),
        (CI_FOLLOW_BELOW, OLD_CI_FOLLOW_BELOW),
        (QUEUE_HEAD_CI, OLD_QUEUE_HEAD_CI),
        (REBASE_CI_LABEL, OLD_REBASE_CI_LABEL),
        (REBASE_CI_APPLIES, OLD_REBASE_CI_APPLIES),
        (REBASE_THEN_CI, OLD_REBASE_THEN_CI),
        (CHECKLEFT_PREAMBLE_CI, OLD_CHECKLEFT_PREAMBLE_CI),
    ];
    for (new, old) in pairs {
        restored = restored.replace(new, old);
    }
    restored.replace(&wait, &old_wait)
}
