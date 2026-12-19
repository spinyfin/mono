//! Native waiting policy: strip the end-turn waiting guidance and leave
//! command waiting to the installed runtime.
//!
//! This adds no instructions of its own. Each fragment that tells a worker how
//! to wait (declare a wait, end the turn, read the result when next prompted)
//! is removed, or cut down to the obligation it carried (see CI through, read
//! the real exit code). If a worker goes idle on a running job, the engine's
//! own nudge asks it to declare a wait. Claude's `run_in_background`
//! directive is the exception: it describes that driver's own completion
//! callback, so it is kept as written.

use super::*;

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
            ". Every captured failed Buildkite job must pass on that exact head. Then run the delivery command below; the engine verifies the jobs itself.",
        ),
        (
            CI_RERUN_WAIT,
            "Publish the rebased head. Once the re-run's required checks have finished:",
        ),
        (CI_WAIT, "Follow the required checks until they finish."),
        (
            REPO_GATE_RUN,
            "Report the commands and their exit codes in your final response.",
        ),
        (
            LONG_COMMANDS_POINTER,
            "Follow the \"Long-running build and test commands\" section in the worker rules (no shell `timeout`; inspect only this invocation's logs).",
        ),
        (QUEUE_MAIN_ADVANCES, "If main advances, rebase and push again."),
        (CI_RECHECK, "and check CI again."),
        (CHECKLEFT_PREAMBLE_CI, "Check CI after pushing"),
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
