//! How a worker is taught to use its tools: declaring a wait on a long-running
//! job.

use super::{ExecutionKind, WorkerKind, worker_kind_for_execution};

#[cfg(test)]
pub(in crate::runner) fn with_blocking_waits_rule(
    prompt: String,
    treated: bool,
    driver: &str,
    kind: &ExecutionKind,
) -> String {
    with_blocking_waits_evidence(prompt, treated, driver, kind, &mut Default::default())
}

/// Apply and record the Claude Standard-worker prompt rule at the same gate.
/// Codex's launch option is recorded separately by the pane launcher.
pub(in crate::runner) fn with_blocking_waits_evidence(
    prompt: String,
    treated: bool,
    driver: &str,
    kind: &ExecutionKind,
    applications: &mut crate::work::TreatmentApplications,
) -> String {
    let standard = worker_kind_for_execution(kind) == WorkerKind::Standard;
    let applied = treated && driver == "claude" && standard;
    crate::runner::worker_spawn::application::decision(
        applications,
        crate::feature_flags::BLOCKING_WAITS_EXPERIMENT,
        applied,
        Some("prompt"),
        if standard { "driver" } else { "worker_kind" },
    );
    if applied {
        with_long_command_directive(prompt)
    } else {
        prompt
    }
}

/// Teach the worker the structured wait verb so a legitimate background
/// build/test wait is declared instead of narrated in prose. The produce-a-PR
/// nudge probe repeats the same command; this prompt copy is the earlier
/// teaching so the worker can declare before the first Stop.
pub(super) fn worker_wait_protocol_directive() -> String {
    "\n## If you are waiting on a long-running job\n\n\
     If you are legitimately waiting on a background build, test gate, or similar job, \
     run this command rather than ending the turn in prose:\n\n\
     ```\n\
     \"$BOSS_BIN\" propose wait --reason \"<what you are waiting on>\" --duration <bound>\n\
     ```\n\n\
     `--duration` is required (for example `30m` or `2h`; the engine caps a single wait at 2 hours). \
     Optionally pass `--waiting-on <task-id|pid|file>`. Re-running renews the wait. An accepted \
     wait remains valid until its deadline, including across turns answering status questions \
     or checking the job. Those turns neither cancel nor extend it; renew only if the job \
     needs more time. Each declaration charges its full duration against the cap, including \
     overlapping renewals; choose the expected remaining wait. An unexpired \
     wait holds the produce-a-PR nudge ladder and the nudge circuit breaker; it does not pause \
     the stale-worker reap or other safety checks. After expiry, normal nudging resumes. Total \
     wait-extension per execution is also capped.\n"
        .to_string()
}
/// Worker rule for a command expected to outlast the foreground limit: start
/// it in the background, declare the wait, and end the turn, so the session
/// is resumed when the command exits instead of polling it. The wait wording
/// is the shared declaration fragment, so it cannot drift from the rest of
/// the brief. It names the habit and the one exception, and nothing about why
/// it is there.
pub(super) fn long_command_directive() -> String {
    let background_wait =
        crate::prompt_fragments::background_wait_declaration(boss_engine_worker_bin::WORKER_BOSS_INVOCATION);
    format!(
        "\n**Long commands.** A command that runs in the foreground is cut off after ten minutes. When you expect a command to outlast that, such as a full test suite or a large build, start it with the Bash tool's `run_in_background` option instead of polling it, sending its output to a log file in your workspace's scratch space. {background_wait} Then end your turn. You are resumed when the background command exits; read its exit code and log at that point. A command you expect to finish within ten minutes stays in the foreground.\n"
    )
}

/// Insert [`long_command_directive`] directly under the prompt's opening
/// line, where the other rules every worker inherits sit.
pub(super) fn with_long_command_directive(prompt: String) -> String {
    super::insert_under_opening_line(prompt, &long_command_directive())
}

/// Worker rule telling a worker not to narrate between tool calls while keeping
/// deliverables and required structured outputs intact. Re-exported from
/// `boss_engine_driver` so the driver's pinned-Codex compatibility test and the
/// runner share the exact same directive text.
pub(in crate::runner) use crate::driver::TERSE_WORKER_OUTPUT_DIRECTIVE;

/// Insert [`TERSE_WORKER_OUTPUT_DIRECTIVE`] directly under the prompt's opening
/// line, where the other rules every worker inherits sit.
pub(super) fn with_terse_worker_output_directive(prompt: String) -> String {
    super::insert_under_opening_line(prompt, &format!("\n{TERSE_WORKER_OUTPUT_DIRECTIVE}\n"))
}

/// Whether a CLI `harness` has a developer/system instruction channel that
/// carries the terse worker output directive outside the prompt body: Claude's
/// `--append-system-prompt`, Codex's `developer_instructions` and Grok's
/// `--rules`. The Antigravity harness has only a rules-root `AGENTS.md`, which
/// this directive does not use, so every driver on that harness keeps the
/// prompt-top placement.
pub(in crate::runner) fn harness_has_worker_instruction_channel(harness: &str) -> bool {
    matches!(
        harness,
        crate::driver::HARNESS_CLAUDE | crate::driver::HARNESS_CODEX | crate::driver::HARNESS_GROK
    )
}

/// Whether `driver` has a developer/system instruction channel that carries
/// the terse worker output directive outside the prompt body. Resolves the
/// driver's [`crate::driver::DriverDescriptor::harness`] through the shared
/// registry, falling back to `driver` itself for unregistered test names.
pub(in crate::runner) fn driver_has_worker_instruction_channel(driver: &str) -> bool {
    driver_has_worker_instruction_channel_in(crate::driver::DriverRegistry::shared(), driver)
}

pub(in crate::runner) fn driver_has_worker_instruction_channel_in(
    registry: &crate::driver::DriverRegistry,
    driver: &str,
) -> bool {
    let harness = registry.get(driver).map_or(driver, |d| d.descriptor().harness);
    harness_has_worker_instruction_channel(harness)
}

/// Which channel carries the terse worker output rule for this launch, as
/// recorded on the run: `None` when the launch carries no rule (control,
/// stopped, unrecorded, or a non-Standard worker).
pub(in crate::runner) fn worker_output_channel(
    treated: bool,
    driver: &str,
    kind: &boss_protocol::ExecutionKind,
) -> Option<&'static str> {
    if !treated || super::worker_kind_for_execution(kind) != super::WorkerKind::Standard {
        return None;
    }
    Some(if driver_has_worker_instruction_channel(driver) {
        crate::effort::WORKER_OUTPUT_CHANNEL_INSTRUCTIONS
    } else {
        crate::effort::WORKER_OUTPUT_CHANNEL_PROMPT
    })
}

/// The terse worker output rule for a treated Standard worker on a driver with
/// no instruction channel: the same text, at the top of the prompt. A driver
/// that has an instruction channel gets the rule through its launch line
/// instead (see `worker_launch_options`), so its prompt comes back unchanged,
/// as does every control launch and every non-Standard worker.
pub(in crate::runner) fn with_terse_worker_output_rule(
    prompt: String,
    treated: bool,
    driver: &str,
    kind: &boss_protocol::ExecutionKind,
) -> String {
    if treated
        && !driver_has_worker_instruction_channel(driver)
        && super::worker_kind_for_execution(kind) == super::WorkerKind::Standard
    {
        with_terse_worker_output_directive(prompt)
    } else {
        prompt
    }
}
