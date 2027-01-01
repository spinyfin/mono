//! Native waiting policy: strip the end-turn waiting guidance and leave
//! command waiting to the installed runtime.
//!
//! The one instruction it adds is to follow CI with the engine's shared wait,
//! so that workers do not each poll GitHub. Each fragment that tells a worker how
//! to wait (declare a wait, end the turn, read the result when next prompted)
//! is removed, or cut down to the obligation it carried (see CI through, read
//! the real exit code). If a worker goes idle on a running job, the engine's
//! own nudge asks it to declare a wait. Claude's `run_in_background`
//! directive is the exception: it describes that driver's own completion
//! callback, so it is kept as written.

use super::*;
use crate::prompt_fragments::background_wait_declaration;
use boss_engine_worker_bin::WORKER_BOSS_INVOCATION;

/// Every text that asks for CI to be followed says this. A wait that returns
/// while checks are still running loses nothing: the observations live in the
/// engine, which releases the wait.
const SHARED_CI_WAIT: &str = "Follow the required checks until they finish with `\"$BOSS_BIN\" pr checks --wait`, not by polling GitHub yourself; if the command returns while checks are still running, run it again.";

/// The sentence of the rules file [`SHARED_CI_RULE`] follows, and the sentence
/// after it, so that a second render finds nothing to replace.
const RULES_NO_BABYSIT: &str = "`gh pr view` loops either. Finish required post-push artifacts";

const SHARED_CI_RULE: &str = "`gh pr view` loops either. When you are told to follow your PR's CI, use `\"$BOSS_BIN\" pr checks --wait` and do not poll GitHub yourself; if the command returns while checks are still running, run it again. A single `gh pr checks` lookup is fine only where that command cannot answer. Finish required post-push artifacts";

/// Kept verbatim while the generic wait sentence inside it is removed.
const CLAUDE_BG_SENTINEL: &str = "\u{0}claude-background-wait\u{0}";

pub(super) fn render(text: &str) -> String {
    let wait = background_wait_declaration(WORKER_BOSS_INVOCATION);
    let claude_bg_wait = format!("{wait} Then end your turn. You are resumed when the background command exits");
    let bazel_gate_wait = format!("{BAZEL_GATE_FOREGROUND} {wait} ");
    // Non-standard run-done gate exception: drop the `propose wait` clause
    // and keep the surrounding "do not wrap in timeout" obligation.
    let still_running_clause = format!(" — {STILL_RUNNING_INSTEAD},");
    // Replace whole fragments before shorter phrases nested within them.
    let pairs = [
        (claude_bg_wait.as_str(), CLAUDE_BG_SENTINEL),
        (bazel_gate_wait.as_str(), ""),
        (still_running_clause.as_str(), ","),
        (STILL_RUNNING_INSTEAD, "wait for a still-running command"),
        (
            QUEUE_HEAD_CI,
            ". Every captured failed Buildkite job must pass on that exact head. Follow those checks until they finish with `\"$BOSS_BIN\" pr checks --wait`, not by polling GitHub yourself (if the command returns while checks are still running, run it again), then run the delivery command below; the engine verifies the jobs itself.",
        ),
        (
            CI_RERUN_WAIT,
            "Publish the rebased head and follow the re-run with `\"$BOSS_BIN\" pr checks --wait`, not by polling GitHub yourself (if the command returns while checks are still running, run it again). Once the re-run's required checks have finished:",
        ),
        (CI_WAIT, SHARED_CI_WAIT),
        (
            REPO_GATE_RUN,
            "Report the commands and their exit codes in your final response.",
        ),
        (
            LONG_COMMANDS_POINTER,
            "Follow the \"Long-running build and test commands\" section in the worker rules (no shell `timeout`; inspect only this invocation's logs).",
        ),
        (QUEUE_MAIN_ADVANCES, "If main advances, rebase and push again."),
        (CI_RECHECK, "and check CI again the same way."),
        (
            CHECKLEFT_PREAMBLE_CI,
            "Check CI after pushing with `\"$BOSS_BIN\" pr checks --wait`,",
        ),
        (RULES_NO_BABYSIT, SHARED_CI_RULE),
    ];
    let mut rendered = without_wait_protocol_section(text);
    for (old, new) in pairs {
        rendered = rendered.replace(old, new);
    }
    // The generic wait sentence sits between other sentences; take one
    // neighbouring space with it.
    for old in [format!("{wait} "), format!(" {wait}"), wait.clone()] {
        rendered = rendered.replace(&old, "");
    }
    rendered.replace(CLAUDE_BG_SENTINEL, &claude_bg_wait)
}

/// Drop the "If you are waiting on a long-running job" section, which only
/// teaches the wait verb. The engine's idle nudge teaches the same command.
fn without_wait_protocol_section(text: &str) -> String {
    let Some(start) = text.find(WAIT_PROTOCOL_HEADING) else {
        return text.to_owned();
    };
    let Some(len) = text[start..].find(WAIT_PROTOCOL_END) else {
        return text.to_owned();
    };
    let end = start + len + WAIT_PROTOCOL_END.len();
    format!("{}{}", &text[..start], &text[end..])
}
