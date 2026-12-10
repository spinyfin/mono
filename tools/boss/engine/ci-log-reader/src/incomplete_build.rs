//! Failed builds without a failing command need infrastructure recovery.

use anyhow::{Result, ensure};

use crate::{BuildkiteBuild, CiLogReader, is_terminal_failure_state};

pub const SIGNATURE: &str = "build_without_failed_job";
pub const SIGNAL_LABEL: &str = "Build failed without a failed command";
pub const DECISION: &str = "awaiting_infra_retry";

/// Whether a non-superseded job vetoes whole-build infrastructure recovery.
///
/// Running/assigned/accepted jobs are still in flight. Any nonzero exit status
/// other than `-1` is a real command failure. A terminal failure job that
/// actually started (`started_at` set) also vetoes recovery unless it ended
/// with an agent-loss signal (or exit `-1` on a non-`timed_out` job): a
/// started `timed_out` job hit its command timeout and may be a real hang in
/// the code under test, whereas an unstarted `timed_out`/`expired`/`canceled`
/// job never ran a command.
fn job_vetoes_build_recovery(job: &crate::BuildkiteJob) -> bool {
    if job.retry.superseded {
        return false;
    }
    if matches!(job.outcome.state.as_str(), "running" | "assigned" | "accepted") {
        return true;
    }
    if job
        .outcome
        .exit_status
        .is_some_and(|status| status != 0 && status != -1)
    {
        return true;
    }
    let started = job.started_at.as_deref().is_some_and(|s| !s.trim().is_empty());
    if started && is_terminal_failure_state(&job.outcome.state) {
        let agent_lost = crate::transient::is_agent_loss_signal(job.outcome.signal_reason.as_deref());
        if job.outcome.state == "timed_out" {
            return !agent_lost;
        }
        return !agent_lost && job.outcome.exit_status != Some(-1);
    }
    false
}

/// Only terminal red builds with no current failing command qualify.
/// Buildkite uses -1 for an agent lost before reporting an exit status.
/// Superseded attempts are historical evidence, not the current result.
pub fn evidence(build: &BuildkiteBuild) -> Option<String> {
    if !matches!(build.state.as_str(), "failed" | "canceled" | "cancelled")
        || build.jobs.iter().any(job_vetoes_build_recovery)
    {
        return None;
    }
    let jobs = build
        .jobs
        .iter()
        .map(|job| {
            format!(
                "{} ({}): state={}, exit_status={:?}, signal_reason={:?}, superseded={}",
                job.id,
                job.step_key.as_deref().unwrap_or("no step key"),
                job.outcome.state,
                job.outcome.exit_status,
                job.outcome.signal_reason,
                job.retry.superseded
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "Build {} state={}; no current job has a failed exit status.\n{}",
        build.number,
        build.state,
        if jobs.is_empty() { "No jobs recorded" } else { &jobs }
    ))
}

/// Stable across check/job aliases, scoped to the provider's full build URL.
pub fn key(build: &BuildkiteBuild) -> String {
    format!("build:{}", build.web_url.split('#').next().unwrap_or(&build.web_url))
}

/// Pipeline scope for a pending/ambiguous rebuild whose successor is not known yet.
pub fn scope_key(build: &BuildkiteBuild) -> String {
    key(build)
        .rsplit_once("/builds/")
        .map(|(scope, _)| scope.to_owned())
        .unwrap_or_default()
}

/// A rebuild returns a plain build URL; job retry URLs contain a fragment.
/// Carry the reservation onto the new build so new numbers cannot reset it.
pub fn rebuilt_key(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .rev()
        .find(|line| {
            line.starts_with("https://buildkite.com/")
                && !line.contains('#')
                && crate::parse_buildkite_build_id(line).is_some()
        })
        .map(|url| format!("build:{url}"))
}

/// Retry interrupted jobs where supported. Only an explicit provider rejection
/// permits a rebuild; an ambiguous network failure must not duplicate work.
pub async fn retry(reader: &dyn CiLogReader, build: &BuildkiteBuild) -> Result<String> {
    ensure!(
        evidence(build).is_some(),
        "build has a failed command or is not terminal red"
    );
    let jobs: Vec<_> = build
        .jobs
        .iter()
        .filter(|job| !job.retry.superseded && is_terminal_failure_state(&job.outcome.state))
        .collect();
    let mut outputs = Vec::new();
    for job in jobs {
        match reader.retry_job(&job.id).await {
            Ok(output) => outputs.push(output),
            Err(err) => {
                let message = format!("{err:#}").to_ascii_lowercase();
                if message.contains("not retryable")
                    || message.contains("cannot be retried")
                    || message.contains("can't be retried")
                    || message.contains("only failed, timed out or canceled jobs can be retried")
                {
                    outputs.push(reader.retrigger(&build.number.to_string()).await?);
                    return Ok(outputs.join("\n"));
                }
                return Err(err);
            }
        }
    }
    if outputs.is_empty() {
        reader.retrigger(&build.number.to_string()).await
    } else {
        Ok(outputs.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BuildkiteJob, JobOutcome, JobRetry};

    #[test]
    fn terminal_builds_without_failed_exit_include_job_states() {
        for state in ["canceled", "expired", "timed_out", "waiting", "failed", "passed"] {
            let build = BuildkiteBuild {
                state: "failed".into(),
                number: 336,
                jobs: vec![BuildkiteJob {
                    id: "job".into(),
                    outcome: JobOutcome {
                        state: state.into(),
                        exit_status: None,
                        signal_reason: Some("agent_lost".into()),
                    },
                    ..Default::default()
                }],
                ..Default::default()
            };
            let detail = evidence(&build).unwrap();
            assert!(detail.contains(&format!("state={state}")));
            assert!(detail.contains("agent_lost"));
        }
    }

    #[test]
    fn nonzero_exit_vetoes_build_recovery_but_superseded_attempt_does_not() {
        let mut build = BuildkiteBuild {
            state: "failed".into(),
            jobs: vec![BuildkiteJob {
                outcome: JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(1),
                    signal_reason: None,
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(evidence(&build).is_none());
        build.jobs[0].outcome.exit_status = Some(-1);
        assert!(evidence(&build).is_some());
        build.jobs[0].outcome.exit_status = None;
        build.jobs[0].outcome.state = "running".into();
        assert!(evidence(&build).is_none(), "a live retry must not be duplicated");
        build.jobs[0].outcome.state = "failed".into();
        build.jobs[0].outcome.exit_status = Some(1);
        build.jobs[0].retry = JobRetry {
            superseded: true,
            ..Default::default()
        };
        assert!(evidence(&build).is_some());
        for state in ["running", "scheduled", "passed", "blocked"] {
            build.state = state.into();
            assert!(evidence(&build).is_none());
        }
        build.state = "canceled".into();
        assert!(evidence(&build).is_some());
    }

    #[test]
    fn started_timed_out_or_terminal_job_without_agent_loss_vetoes_recovery() {
        let mut build = BuildkiteBuild {
            state: "failed".into(),
            number: 400,
            jobs: vec![BuildkiteJob {
                id: "job-timeout".into(),
                started_at: Some("2026-12-09T10:00:00Z".into()),
                outcome: JobOutcome {
                    state: "timed_out".into(),
                    exit_status: None,
                    signal_reason: None,
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(
            evidence(&build).is_none(),
            "started timed_out job without agent-loss signal must veto build recovery"
        );

        // Even with exit_status -1 (command killed on step timeout), a started
        // timed_out job without an agent-loss signal is a command timeout.
        build.jobs[0].outcome.exit_status = Some(-1);
        build.jobs[0].outcome.signal_reason = Some("command_timeout".into());
        assert!(evidence(&build).is_none());

        // An explicit agent-loss signal on a started timed_out job still counts as infra.
        build.jobs[0].outcome.signal_reason = Some("agent_lost".into());
        assert!(evidence(&build).is_some());

        // An unstarted timed_out job (timed out waiting for an agent) counts as infra.
        build.jobs[0].started_at = None;
        build.jobs[0].outcome.exit_status = None;
        build.jobs[0].outcome.signal_reason = None;
        assert!(evidence(&build).is_some());

        // A started failed job without agent-loss signal and without exit -1 vetoes recovery.
        build.jobs[0].started_at = Some("2026-12-09T10:00:00Z".into());
        build.jobs[0].outcome.state = "failed".into();
        assert!(evidence(&build).is_none());

        // A started failed job with exit -1 (agent lost before reporting exit) counts as infra.
        build.jobs[0].outcome.exit_status = Some(-1);
        assert!(evidence(&build).is_some());
    }
}
