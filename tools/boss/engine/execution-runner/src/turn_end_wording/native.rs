//! Driver-neutral completion wording. Native driver instructions (for example
//! Claude's background task notification) remain authoritative for its tools.

use super::*;

const OBSERVE: &str = "Use the installed runtime's native long-running command mechanism. Preserve the command handle and output, observe completion, and read the real exit status before relying on the result. A yielded handle is pending, not success or failure. Choose the native tool calls appropriate to the installed runtime; normal tool polling and blocking waits on the same yielded session are allowed.";

const WAIT_PURPOSE: &str = "A declared wait provides liveness protection only; it does not schedule a completion notification or guarantee another turn. Do not end a turn, wait for a human or engine prompt, or chain wait declarations instead of observing completion. Use automatic completion callbacks only where the installed runtime explicitly supports them.";

const CI: &str = "Observe the required checks until they finish using ordinary GitHub checks monitoring, such as `gh pr checks <pr-number> --watch` where available (add `-R <owner/repo>` from the PR URL because a jj workspace has no `.git`). Choose the monitoring tool calls appropriate to the runtime. Handle any long-running command with the installed runtime's native waiting mechanism and inspect its real exit status and check results. Declare a legitimate wait for liveness protection as needed; the declaration does not arrange completion notification.";

pub(super) fn render(text: &str) -> String {
    let wait = background_wait_declaration(WORKER_BOSS_INVOCATION);
    let native_wait = format!(
        "{OBSERVE} For a legitimate long-running job, declare `{} propose wait --reason \"<what you are waiting on>\" --duration <expected>` as needed. {WAIT_PURPOSE}",
        WORKER_BOSS_INVOCATION,
    );
    let claude_bg_wait = format!("{wait} Then end your turn. You are resumed when the background command exits");
    let native_claude_bg_wait = format!(
        "For a legitimate long-running job, declare `{} propose wait --reason \"<what you are waiting on>\" --duration <expected>` for liveness protection. Then end your turn. You are resumed when the background command exits",
        WORKER_BOSS_INVOCATION,
    );
    let bazel_gate_wait = format!("{BAZEL_GATE_FOREGROUND} {wait}");
    let native_bazel_gate_wait =
        format!("Run short commands in the FOREGROUND and read each exit code directly. {native_wait}");
    let repo_gate = format!("{OBSERVE} Report the commands and their exit codes in your final response.");
    let queue_ci = format!(
        ". Every captured failed Buildkite job must pass on that exact head. {CI} Then run the delivery command below; the engine verifies the jobs itself. If it reports a job has not passed, inspect that job and observe its completion or fix its failure before retrying delivery."
    );
    let rerun = format!("Publish the rebased head. {CI} Once the required checks have finished:");
    // Replace whole fragments before shorter phrases nested within them.
    let pairs = [
        (QUEUE_HEAD_CI, queue_ci.as_str()),
        (CI_RERUN_WAIT, rerun.as_str()),
        (CI_WAIT, CI),
        (REPO_GATE_RUN, repo_gate.as_str()),
        (
            LONG_COMMANDS_POINTER,
            "Follow the \"Long-running build and test commands\" section in the worker rules: use native command waiting, obtain the real exit status, avoid shell `timeout`, and inspect only this invocation's logs.",
        ),
        (bazel_gate_wait.as_str(), native_bazel_gate_wait.as_str()),
        (BAZEL_GATE_FOREGROUND, OBSERVE),
        (
            STILL_RUNNING_INSTEAD,
            "observe a still-running command with the runtime's native waiting mechanism",
        ),
        (
            QUEUE_MAIN_ADVANCES,
            "If main advances, rebase, push, and observe the new head's CI to completion.",
        ),
        (CI_RECHECK, "observe the new head's CI to completion."),
        (CHECKLEFT_PREAMBLE_CI, "Observe CI completion after pushing"),
        (claude_bg_wait.as_str(), native_claude_bg_wait.as_str()),
        (wait.as_str(), native_wait.as_str()),
        (
            "run this command rather than ending the turn in prose:",
            "declare liveness protection with this command, then observe the job's completion through the installed runtime:",
        ),
    ];
    let mut rendered = text.to_owned();
    for (old, new) in pairs {
        rendered = rendered.replace(old, new);
    }
    // The standalone protocol section also appears in runs without a build gate.
    rendered.replace(
        "wait-extension per execution is also capped.",
        &format!("wait-extension per execution is also capped. {WAIT_PURPOSE}"),
    )
}
