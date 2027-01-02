//! How a worker is taught to use its tools: declaring a wait on a long-running
//! job.

use super::{ExecutionKind, WorkerKind, worker_kind_for_execution};

/// Teach the worker the structured wait verb so a legitimate background
/// build/test wait is declared instead of narrated in prose. The produce-a-PR
/// nudge probe repeats the same command; this prompt copy is the earlier
/// teaching so the worker can declare before the first Stop.
pub(super) fn worker_wait_protocol_directive() -> String {
    use crate::turn_end_wording::{WAIT_PROTOCOL_END, WAIT_PROTOCOL_HEADING};
    format!(
        "{WAIT_PROTOCOL_HEADING}\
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
     the stale-worker reap or other safety checks. After expiry, normal nudging resumes. {WAIT_PROTOCOL_END}"
    )
}

#[cfg(test)]
pub(in crate::runner) fn with_exploration_subagent_rule(
    prompt: String,
    treated: bool,
    driver: &str,
    kind: &ExecutionKind,
    remote_workspace: bool,
) -> String {
    with_exploration_subagent_evidence(prompt, treated, driver, kind, remote_workspace, &mut Default::default())
}

/// Apply and record the `exploration_subagent` routing rule for treated local
/// Claude Standard workers. Reviewers, other restricted worker kinds, non-Claude
/// drivers, remote workspaces, and control/stopped launches keep today's prompt
/// byte-for-byte.
pub(in crate::runner) fn with_exploration_subagent_evidence(
    prompt: String,
    treated: bool,
    driver: &str,
    kind: &ExecutionKind,
    remote_workspace: bool,
    applications: &mut crate::work::TreatmentApplications,
) -> String {
    let standard = worker_kind_for_execution(kind) == WorkerKind::Standard;
    let applied = treated && !remote_workspace && driver == "claude" && standard;
    let skip_reason = if remote_workspace {
        "remote_launch_options_unsupported"
    } else if !standard {
        "worker_kind"
    } else {
        "driver"
    };
    crate::runner::worker_spawn::application::decision(
        applications,
        crate::feature_flags::EXPLORATION_SUBAGENT_EXPERIMENT,
        applied,
        Some("prompt_and_launch_option"),
        skip_reason,
    );
    if applied {
        with_exploration_subagent_directive(prompt)
    } else {
        prompt
    }
}

/// Worker rule for routing codebase-location ("where does X live") questions
/// to the per-run Haiku exploration subagent while keeping reasoning, design
/// decisions, verification, and pre-edit re-reads on the main model.
pub(super) fn exploration_subagent_directive() -> String {
    let agent = crate::driver::claude::EXPLORATION_SUBAGENT_NAME;
    format!(
        "\n**Codebase exploration.** When you need to answer a \"where does X live\" or codebase-discovery question across multiple files, delegate that lookup to the `{agent}` subagent instead of pulling bulk search results and whole files into your main context. Ask focused location questions and use its summary to find the right files. Do not delegate reasoning, design decisions, or verification to it, and always re-read the exact lines of any file yourself before editing.\n"
    )
}

/// Insert [`exploration_subagent_directive`] directly under the prompt's
/// opening line, beside the other worker rules.
pub(super) fn with_exploration_subagent_directive(prompt: String) -> String {
    super::insert_under_opening_line(prompt, &exploration_subagent_directive())
}
