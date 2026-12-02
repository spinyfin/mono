//! How a worker is taught to use its tools: declaring a wait on a long-running
//! job, and (for one arm of an experiment) batching independent lookups.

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

/// Worker rule telling a worker to issue independent searches and reads in one
/// turn. It states the habit and the one exception, and names nothing about why
/// it is there: a worker has no use for the experiment it happens to be in.
const BATCHED_SEARCH_DIRECTIVE: &str = "\n**Batch independent tool calls.** When you need several independent searches, listings or file reads, issue them together as parallel tool calls in a single turn rather than one per turn. Locate with a few searches issued together, then read the files they point to in one batch. Sequence calls only when a later call needs the result of an earlier one.\n";

/// Insert [`BATCHED_SEARCH_DIRECTIVE`] directly under the prompt's opening
/// line, where the other rules every worker inherits sit.
pub(super) fn with_batched_search_directive(prompt: String) -> String {
    super::insert_under_opening_line(prompt, BATCHED_SEARCH_DIRECTIVE)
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
/// deliverables and required structured outputs intact. Names nothing about why
/// it is there: a worker has no use for the experiment it happens to be in.
const TERSE_WORKER_OUTPUT_DIRECTIVE: &str = "\n**Do not narrate between tool calls.** No one is watching your terminal. Do not announce next steps, restate plans, or recap what you just did between tool calls — invoke tools directly. Write full prose only where it is consumed: commit messages, PR titles and bodies, code comments, design or investigation documents and other files you are asked to write, and direct replies to questions or probes. Keep any required structured markers or final-output sections intact; otherwise, end with at most a few lines stating the outcome and anything that needs a human.\n";

/// Insert [`TERSE_WORKER_OUTPUT_DIRECTIVE`] directly under the prompt's opening
/// line, where the other rules every worker inherits sit.
pub(super) fn with_terse_worker_output_directive(prompt: String) -> String {
    super::insert_under_opening_line(prompt, TERSE_WORKER_OUTPUT_DIRECTIVE)
}
