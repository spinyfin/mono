//! Failed builds without a failing command need infrastructure recovery.

use anyhow::{Result, anyhow, ensure};

use crate::{BuildkiteBuild, CiLogReader, PROVIDER_CALL_TIMEOUT, is_terminal_failure_state};

pub const SIGNATURE: &str = "build_without_failed_job";
pub const SIGNAL_LABEL: &str = "Build failed without a failed command";
pub const DECISION: &str = "awaiting_infra_retry";

/// Distinctive timeout marker so callers can leave an audit row pending
/// (fail closed) instead of recording a definite provider failure.
pub const PROVIDER_TIMEOUT_HINT: &str = "timed out calling CI provider";

/// Whether a non-superseded job vetoes whole-build infrastructure recovery.
///
/// Running/assigned/accepted jobs are still in flight. Any nonzero exit status
/// other than `-1` is a real command failure. A terminal failure job that
/// actually started (`started_at` set) also vetoes recovery unless it ended
/// with an agent-loss signal (or exit `-1` on a non-`timed_out` job): a
/// started `timed_out` job hit its command timeout and may be a real hang in
/// the code under test, whereas an unstarted `timed_out`/`expired`/`canceled`
/// job never ran a command.
///
/// A `failed` trigger, or a trigger that started and then `timed_out`, is a
/// child-build failure and vetoes recovery even when every script job on this
/// build passed. An unstarted canceled or expired trigger never launched a
/// child build, so it is treated like an unstarted script job and does not
/// veto on its own.
fn job_vetoes_build_recovery(job: &crate::BuildkiteJob) -> bool {
    if job.retry.superseded {
        return false;
    }
    if job.job_type == "trigger" {
        if job.outcome.state == "failed" {
            return true;
        }
        let started = job.started_at.as_deref().is_some_and(|s| !s.trim().is_empty());
        return started && job.outcome.state == "timed_out";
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

/// True when a provider error is a timeout of one bounded `bk` call.
pub fn is_provider_timeout(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains(PROVIDER_TIMEOUT_HINT)
}

fn job_retry_rejected(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("not retryable")
        || message.contains("cannot be retried")
        || message.contains("can't be retried")
        || message.contains("only failed, timed out or canceled jobs can be retried")
}

async fn timed_provider_call<T>(op: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(PROVIDER_CALL_TIMEOUT, op)
        .await
        .map_err(|_| anyhow!("{PROVIDER_TIMEOUT_HINT}"))?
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

/// Pipeline scope from a `build:<web_url>` key produced by [`key`] / [`rebuilt_key`].
pub fn scope_from_key(key: &str) -> Option<&str> {
    let trimmed = key.trim();
    if !trimmed.starts_with("build:https://buildkite.com/") {
        return None;
    }
    trimmed.rsplit_once("/builds/").map(|(scope, _)| scope)
}

/// Pipeline scope for a pending/ambiguous rebuild whose successor is not known yet.
pub fn scope_key(build: &BuildkiteBuild) -> String {
    scope_from_key(&key(build)).unwrap_or_default().to_owned()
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

/// Retry interrupted script jobs where supported. Each provider call is
/// bounded separately. Only an explicit provider rejection of the *first*
/// job retry permits a rebuild; after any successful job retry, later
/// rejections or timeouts return the partial outputs instead of rebuilding
/// on top of work already in flight. An ambiguous network failure with no
/// successes must not duplicate work.
pub async fn retry(reader: &dyn CiLogReader, build: &BuildkiteBuild) -> Result<String> {
    ensure!(
        evidence(build).is_some(),
        "build has a failed command or is not terminal red"
    );
    let jobs: Vec<_> = build
        .jobs
        .iter()
        .filter(|job| job.is_script() && !job.retry.superseded && is_terminal_failure_state(&job.outcome.state))
        .collect();
    let mut outputs = Vec::new();
    let mut skip_remaining: Option<String> = None;
    for job in jobs {
        if let Some(reason) = skip_remaining.as_ref() {
            outputs.push(format!("not retried: {}: {reason}", job.id));
            continue;
        }
        match timed_provider_call(reader.retry_job(&job.id)).await {
            Ok(output) => outputs.push(output),
            Err(err) => {
                if !outputs.is_empty() {
                    let reason = format!("{err:#}");
                    outputs.push(format!("not retried: {}: {reason}", job.id));
                    skip_remaining = Some(reason);
                    continue;
                }
                if job_retry_rejected(&format!("{err:#}")) && !is_provider_timeout(&err) {
                    break;
                }
                return Err(err);
            }
        }
    }
    if outputs.is_empty() {
        timed_provider_call(reader.retrigger(&build.number.to_string())).await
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

    #[test]
    fn failed_trigger_job_vetoes_recovery_even_when_script_jobs_passed() {
        let build = BuildkiteBuild {
            state: "failed".into(),
            number: 12,
            web_url: "https://buildkite.com/spinyfin/mono/builds/12".into(),
            jobs: vec![
                BuildkiteJob {
                    id: "script".into(),
                    job_type: "script".into(),
                    outcome: JobOutcome {
                        state: "passed".into(),
                        exit_status: Some(0),
                        signal_reason: None,
                    },
                    ..Default::default()
                },
                BuildkiteJob {
                    id: "trig".into(),
                    job_type: "trigger".into(),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: None,
                        signal_reason: None,
                    },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert!(
            evidence(&build).is_none(),
            "a failed trigger is a child-build failure, not infrastructure"
        );
    }

    #[test]
    fn unstarted_canceled_trigger_does_not_veto_recovery() {
        let build = BuildkiteBuild {
            state: "canceled".into(),
            number: 13,
            web_url: "https://buildkite.com/spinyfin/mono/builds/13".into(),
            jobs: vec![
                BuildkiteJob {
                    id: "script".into(),
                    job_type: "script".into(),
                    outcome: JobOutcome {
                        state: "canceled".into(),
                        exit_status: None,
                        signal_reason: None,
                    },
                    ..Default::default()
                },
                BuildkiteJob {
                    id: "trig".into(),
                    job_type: "trigger".into(),
                    outcome: JobOutcome {
                        state: "canceled".into(),
                        exit_status: None,
                        signal_reason: None,
                    },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert!(
            evidence(&build).is_some(),
            "an unstarted canceled trigger never launched a child build"
        );
    }

    #[test]
    fn started_timed_out_trigger_vetoes_recovery() {
        let build = BuildkiteBuild {
            state: "failed".into(),
            number: 14,
            jobs: vec![BuildkiteJob {
                id: "trig".into(),
                job_type: "trigger".into(),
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
            "a started timed_out trigger is a child-build timeout"
        );
    }

    #[test]
    fn scope_from_key_matches_scope_key_and_rejects_step_keys() {
        let build = BuildkiteBuild {
            web_url: "https://buildkite.com/spinyfin/mono/builds/501#job".into(),
            ..Default::default()
        };
        assert_eq!(key(&build), "build:https://buildkite.com/spinyfin/mono/builds/501");
        assert_eq!(scope_key(&build), "build:https://buildkite.com/spinyfin/mono");
        assert_eq!(
            scope_from_key(&key(&build)),
            Some("build:https://buildkite.com/spinyfin/mono")
        );
        assert_eq!(
            scope_from_key("build:https://buildkite.com/spinyfin/mono/builds/501"),
            Some("build:https://buildkite.com/spinyfin/mono")
        );
        assert_eq!(scope_from_key("bazel-build-test"), None);
    }

    struct SequenceReader {
        retry: std::sync::Mutex<std::collections::VecDeque<Result<String, String>>>,
        retrigger: Result<String, String>,
        retried: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl CiLogReader for SequenceReader {
        async fn read_log_tail(&self, _job_id: &str, _n_lines: usize) -> Result<String> {
            Ok(String::new())
        }

        async fn read_log_full(&self, _job_id: &str) -> Result<String> {
            Ok(String::new())
        }

        async fn retry_job(&self, job_id: &str) -> Result<String> {
            self.retried.lock().expect("retried").push(job_id.to_owned());
            match self.retry.lock().expect("retry").pop_front() {
                Some(Ok(output)) => Ok(output),
                Some(Err(err)) => Err(anyhow!("{err}")),
                None => Err(anyhow!("unexpected retry of {job_id}")),
            }
        }

        async fn retrigger(&self, id: &str) -> Result<String> {
            self.retried.lock().expect("retried").push(format!("rebuild:{id}"));
            match &self.retrigger {
                Ok(output) => Ok(output.clone()),
                Err(err) => Err(anyhow!("{err}")),
            }
        }

        fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
            job_id.to_owned()
        }
    }

    fn interrupted(id: &str) -> crate::BuildkiteJob {
        crate::BuildkiteJob {
            id: id.into(),
            job_type: "script".into(),
            outcome: JobOutcome {
                state: "canceled".into(),
                exit_status: None,
                signal_reason: None,
            },
            ..Default::default()
        }
    }

    fn incomplete(jobs: Vec<crate::BuildkiteJob>) -> BuildkiteBuild {
        BuildkiteBuild {
            state: "failed".into(),
            number: 336,
            web_url: "https://buildkite.com/spinyfin/mono/builds/336".into(),
            jobs,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn retry_rebuilds_when_the_first_job_is_rejected() {
        let reader = SequenceReader {
            retry: std::sync::Mutex::new(std::collections::VecDeque::from([Err("job is not retryable".into())])),
            retrigger: Ok("https://buildkite.com/spinyfin/mono/builds/337".into()),
            retried: std::sync::Mutex::new(Vec::new()),
        };
        let output = retry(&reader, &incomplete(vec![interrupted("expired")])).await.unwrap();
        assert!(output.contains("builds/337"), "{output}");
        assert_eq!(
            *reader.retried.lock().expect("retried"),
            vec!["expired".to_owned(), "rebuild:336".to_owned()]
        );
    }

    #[tokio::test]
    async fn retry_returns_partial_success_without_rebuilding() {
        let reader = SequenceReader {
            retry: std::sync::Mutex::new(std::collections::VecDeque::from([
                Ok("https://buildkite.com/spinyfin/mono/builds/336#a-retry".into()),
                Err("job is not retryable".into()),
            ])),
            retrigger: Ok("https://buildkite.com/spinyfin/mono/builds/337".into()),
            retried: std::sync::Mutex::new(Vec::new()),
        };
        let output = retry(&reader, &incomplete(vec![interrupted("first"), interrupted("second")]))
            .await
            .unwrap();
        assert!(output.contains("#a-retry"), "{output}");
        assert!(!output.contains("builds/337"), "{output}");
        assert!(output.contains("not retried: second: job is not retryable"), "{output}");
        assert_eq!(
            *reader.retried.lock().expect("retried"),
            vec!["first".to_owned(), "second".to_owned()]
        );
    }
}
