//! How a worker reads a failing CI job's log: `boss ci log` (through the
//! engine) first, raw `bk` / `gh` commands as the fallback.

use crate::ci_log_reader::{parse_buildkite_build_id, parse_buildkite_pipeline_slug};

/// The read-the-log step for gates that wait on CI and do not know the PR
/// number when the prompt is composed.
pub(super) fn ci_log_advice() -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    format!(
        "read the failing job's log with `{boss} ci log --pr <PR number>` (`--job <id>` picks another failing job; if it cannot read the log, use `bk job log` for a Buildkite job, or `gh run view --log-failed`)"
    )
}

/// The first investigation step of a CI-fix brief.
pub(super) fn engine_ci_log_section(pr_number: i64) -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    format!(
        "### Read the failing job log first\n\n\
         ```\n{boss} ci log --pr {pr_number}\n```\n\n\
         The engine reads the log with its own Buildkite access and returns a bounded excerpt, \
         narrowed to the failed targets where it can tell, so there is no need to download and \
         search the raw log. It shows the first failing job and names the others; add \
         `--job <id>` to read one of those. Use `bk` or `gh run view --log-failed` only if it \
         refuses, cannot read the log, or the excerpt is not decisive.\n\n"
    )
}

/// One bullet for an ordinary revision's brief. Empty when `pr_url` names no PR.
pub(super) fn revision_ci_log_line(pr_url: &str) -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    boss_github::pr_url::pr_number_from_url(pr_url)
        .map(|n| {
            format!(
                "- To investigate a CI failure on that PR, start with `{boss} ci log --pr {n}` (bounded excerpt of the failing job, `--job <id>` for another) rather than downloading raw `bk` logs.\n"
            )
        })
        .unwrap_or_default()
}

/// Build a block of ready-to-run `bk` CLI commands for every Buildkite
/// entry in the `failed_checks` JSON. Returns `None` when the JSON
/// contains no Buildkite entries or the target URLs lack enough
/// information to construct pre-filled commands.
///
/// Emits two commands per failing Buildkite job:
///   `bk build view <N> --pipeline <slug>`  — enumerate all jobs in the build
///   `bk job log --pipeline <slug> --build-number <N> <job-uuid>`
pub(super) fn render_bk_log_commands(failed_checks_json: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        target_url: String,
        provider: String,
        #[serde(default)]
        provider_job_id: Option<String>,
    }
    let entries: Vec<Entry> = serde_json::from_str(failed_checks_json).ok()?;

    let mut commands = String::new();
    for e in &entries {
        if e.provider != "buildkite" {
            continue;
        }
        let Some(pipeline) = parse_buildkite_pipeline_slug(&e.target_url) else {
            continue;
        };
        let Some(build_num) = parse_buildkite_build_id(&e.target_url) else {
            continue;
        };
        commands.push_str(&format!("bk build view {build_num} --pipeline {pipeline}\n",));
        match e.provider_job_id.as_deref() {
            Some(job_id) => {
                commands.push_str(&format!(
                    "bk job log --pipeline {pipeline} --build-number {build_num} {job_id}\n",
                ));
            }
            None => {
                commands.push_str(&format!(
                    "# (replace <job-uuid> with an id from `bk build view` above)\n\
                     bk job log --pipeline {pipeline} --build-number {build_num} <job-uuid>\n",
                ));
            }
        }
    }

    if commands.is_empty() {
        return None;
    }

    let mut out = String::new();
    out.push_str("### Ready-to-run Buildkite log commands\n\n");
    out.push_str(
        "`bk` is the Buildkite CLI. These commands are pre-filled with the \
         pipeline, build number, and job id — no argument guessing required:\n\n",
    );
    out.push_str("```\n");
    out.push_str(&commands);
    out.push_str("```\n\n");
    Some(out)
}
