//! `bossctl ci log|retry` — engine-mediated CI job log inspection and
//! infrastructure-classified job retry.

use anyhow::{Context, Result, bail};
use boss_protocol::{CiJobLogExcerpt, CiJobRetryReceipt, FrontendEvent, FrontendRequest};
use clap::Subcommand;

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum CiAction {
    /// Read a bounded failing-job log excerpt (failed targets, first errors)
    /// and metadata for a PR via the engine's Buildkite access.
    Log {
        /// Pull request reference: `<repo#n>`, `<owner/repo#n>`, or full GitHub PR URL.
        #[arg(long)]
        pr: String,
        /// Optional job/check name, step key, or provider job id (defaults to the first failing check).
        #[arg(long)]
        job: Option<String>,
    },
    /// Retry a failing CI job, all still-failed infrastructure checks, or a failed build with no failed command.
    ///
    /// For the unattended background coordinator, retries are permitted only
    /// when the failure is infrastructure-classified, bounded to at most one
    /// automatic retry per check per head commit (falling back to once per
    /// PR/job per hour when `head_sha` is unknown or `bg_coordinator_infra_ci_rerun`
    /// is off), and audited on the card and in the gatekeeper digest.
    Retry {
        /// Pull request reference: `<repo#n>`, `<owner/repo#n>`, or full GitHub PR URL.
        #[arg(long)]
        pr: String,
        /// Job/check name, step key, or provider job id. Omit to re-run all
        /// still-failed infrastructure-classified checks on the current PR head
        /// (skipping sibling checks that are already running or passed) or to
        /// recover a failed build with no failed command. When
        /// `bg_coordinator_infra_ci_rerun` is off, omit only for a failed build
        /// with no failed command.
        #[arg(long)]
        job: Option<String>,
        /// Short explanation of why the job is being retried (recorded in audit).
        #[arg(long)]
        reason: String,
    },
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, action: CiAction) -> Result<()> {
    let mut client = super::connect(socket_path).await?;
    match action {
        CiAction::Log { pr, job } => {
            let reply = client
                .send_request(&FrontendRequest::ReadCiJobLog { pr, job })
                .await
                .context("reading CI job log")?;
            match reply {
                FrontendEvent::CiJobLog { log } => {
                    println!("{}", render_log(&log, json)?);
                    Ok(())
                }
                other => fail_reply("reading CI job log", other),
            }
        }
        CiAction::Retry { pr, job, reason } => {
            let reply = client
                .send_request(&FrontendRequest::RetryCiJob {
                    pr,
                    job: job.unwrap_or_default(),
                    reason,
                })
                .await
                .context("retrying CI job")?;
            match reply {
                FrontendEvent::CiJobRetried { receipt } => {
                    println!("{}", render_retry(&receipt, json)?);
                    Ok(())
                }
                other => fail_reply("retrying CI job", other),
            }
        }
    }
}

fn fail_reply(op: &str, event: FrontendEvent) -> Result<()> {
    match event {
        FrontendEvent::GatekeeperRejected { reason, message, .. } => {
            bail!("{op} refused ({reason:?}): {message}")
        }
        FrontendEvent::GatekeeperSupersededByOperator { event_id } => {
            bail!("{op} refused: gatekeeper event {event_id} was superseded by human")
        }
        FrontendEvent::WorkerTierDenied { denial } => {
            bail!("{op} denied ({:?}): {}", denial.reason, denial.message)
        }
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            bail!("{op} failed: {message}")
        }
        other => bail!("{op} failed with unexpected reply: {other:?}"),
    }
}

pub(crate) fn render_log(log: &CiJobLogExcerpt, json: bool) -> Result<String> {
    if json {
        return serde_json::to_string_pretty(log).context("serializing CI job log excerpt");
    }
    let mut out = String::new();
    out.push_str(&format!("PR: {}\n", log.pr_url));
    if let Some(sha) = log.head_sha.as_deref() {
        out.push_str(&format!("Head: {sha}\n"));
    }
    out.push_str(&format!(
        "Job: {} ({}, {})\n",
        log.job_name, log.conclusion, log.provider
    ));
    if let Some(job_id) = log.job_id.as_deref() {
        out.push_str(&format!("Job ID: {job_id}\n"));
    }
    if let Some(build_id) = log.build_id.as_deref() {
        out.push_str(&format!("Build: {build_id}\n"));
    }
    out.push_str(&format!("URL: {}\n", log.url));
    if log.agent.is_some() || log.os.is_some() {
        out.push_str(&format!(
            "Host: {} (OS: {})\n",
            log.agent.as_deref().unwrap_or("unknown"),
            log.os.as_deref().unwrap_or("unknown")
        ));
    }
    let cls = &log.classification;
    let sig = cls
        .signal_label
        .as_deref()
        .or(cls.matched_signature.as_deref())
        .unwrap_or("none");
    out.push_str(&format!(
        "Classification: {} ({sig}, source={})\n",
        cls.verdict, cls.source
    ));
    if let Some(ev) = cls.evidence.as_deref() {
        out.push_str(&format!("Evidence: {ev}\n"));
    }
    if !log.targets.is_empty() {
        out.push_str("\nFailed targets:\n");
        for target in &log.targets {
            out.push_str(&format!("- {} [{}]\n", target.label, target.status));
            if let Some(error) = target.error.as_deref() {
                for line in error.lines() {
                    out.push_str(&format!("    {line}\n"));
                }
            }
        }
    }
    if let Some(tail) = log.log_tail.as_deref() {
        out.push_str("\nLog excerpt:\n");
        out.push_str(tail);
        if !tail.ends_with('\n') {
            out.push('\n');
        }
    }
    if log.available_jobs.len() > 1 {
        out.push_str(&format!("\nOther failing jobs: {}\n", log.available_jobs.join(", ")));
    }
    Ok(out.trim_end().to_owned())
}

pub(crate) fn render_retry(receipt: &CiJobRetryReceipt, json: bool) -> Result<String> {
    if json {
        return serde_json::to_string_pretty(receipt).context("serializing CI job retry receipt");
    }
    let target =
        if receipt.matched_signature.as_deref() == Some(boss_engine::ci_log_reader::incomplete_build::SIGNATURE) {
            "build"
        } else {
            "job"
        };
    let mut out = format!(
        "Retried CI {target} `{}` (`{}`) on {}\n",
        receipt.job_name, receipt.job_id, receipt.pr_url
    );
    if let Some(retry_id) = receipt.retry_job_id.as_deref() {
        out.push_str(&format!("Retry job ID: {retry_id}\n"));
    }
    let sig = receipt
        .signal_label
        .as_deref()
        .or(receipt.matched_signature.as_deref())
        .unwrap_or(&receipt.classification_verdict);
    out.push_str(&format!("Classification: {} ({sig})\n", receipt.classification_verdict));
    out.push_str(&format!("Evidence: {}\n", receipt.evidence));
    out.push_str(&format!("Reason: {}\n", receipt.reason));
    if let Some(action_id) = receipt.gatekeeper_action_id.as_deref() {
        out.push_str(&format!("Gatekeeper audit action: {action_id}\n"));
    }
    if !receipt.provider_output.trim().is_empty() {
        out.push_str(&format!("Provider: {}\n", receipt.provider_output.trim()));
    }
    Ok(out.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{CiJobFailureClassification, CiJobTargetDetail};
    use clap::Parser;

    #[test]
    fn parses_ci_log_and_retry_subcommands() {
        let log_cli = crate::Cli::try_parse_from(["bossctl", "ci", "log", "--pr", "mono#4336"]).unwrap();
        match log_cli.command {
            crate::Command::Ci {
                action: CiAction::Log { pr, job },
            } => {
                assert_eq!(pr, "mono#4336");
                assert_eq!(job, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let log_job_cli = crate::Cli::try_parse_from([
            "bossctl",
            "ci",
            "log",
            "--pr",
            "spinyfin/mono#4336",
            "--job",
            "bazel-build-test",
            "--json",
        ])
        .unwrap();
        assert!(log_job_cli.json);
        match log_job_cli.command {
            crate::Command::Ci {
                action: CiAction::Log { pr, job },
            } => {
                assert_eq!(pr, "spinyfin/mono#4336");
                assert_eq!(job.as_deref(), Some("bazel-build-test"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let retry_cli = crate::Cli::try_parse_from([
            "bossctl",
            "ci",
            "retry",
            "--pr",
            "mono#4336",
            "--job",
            "bazel-build-test",
            "--reason",
            "CI host disk full",
        ])
        .unwrap();
        match retry_cli.command {
            crate::Command::Ci {
                action: CiAction::Retry { pr, job, reason },
            } => {
                assert_eq!(pr, "mono#4336");
                assert_eq!(job.as_deref(), Some("bazel-build-test"));
                assert_eq!(reason, "CI host disk full");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn retry_without_job_selects_incomplete_build() {
        let cli =
            crate::Cli::try_parse_from(["bossctl", "ci", "retry", "--pr", "mono#42", "--reason", "No failed job"])
                .unwrap();
        assert!(matches!(
            cli.command,
            crate::Command::Ci {
                action: CiAction::Retry { job: None, .. }
            }
        ));
    }

    #[test]
    fn renders_log_and_retry_human_and_json() {
        let log = CiJobLogExcerpt::builder()
            .pr_url("https://github.com/spinyfin/mono/pull/4336")
            .head_sha("abc123")
            .job_name("buildkite/mono/bazel-build-test")
            .job_id("job-1")
            .build_id("500")
            .provider("buildkite")
            .conclusion("FAILURE")
            .url("https://buildkite.com/spinyfin/mono/builds/500#job-1")
            .agent("rascal")
            .os("macos")
            .targets(vec![CiJobTargetDetail {
                label: "//tools/boss/engine/app:app_test".into(),
                status: "FAIL".into(),
                error: Some("error: No space left on device".into()),
            }])
            .classification(
                CiJobFailureClassification::builder()
                    .verdict("infra")
                    .source("live")
                    .matched_signature("disk_full")
                    .signal_label("disk full")
                    .evidence("No space left on device")
                    .build(),
            )
            .build();
        let text = render_log(&log, false).unwrap();
        assert!(text.contains("Classification: infra (disk full, source=live)"));
        assert!(text.contains("//tools/boss/engine/app:app_test [FAIL]"));
        let json_out = render_log(&log, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed["classification"]["verdict"], "infra");

        let mut flaky = log.clone();
        flaky.classification.verdict = "flaky".into();
        flaky.classification.signal_label = Some("flaky test failure".into());
        flaky.classification.evidence = Some("//pkg:test passed in build 42, commit=abc".into());
        let text = render_log(&flaky, false).unwrap();
        assert!(text.contains("Classification: flaky (flaky test failure, source=live)"));
        assert!(text.contains("build 42, commit=abc"));
        let json: serde_json::Value = serde_json::from_str(&render_log(&flaky, true).unwrap()).unwrap();
        assert_eq!(json["classification"]["verdict"], "flaky");
        assert_eq!(
            json["classification"]["evidence"],
            flaky.classification.evidence.unwrap()
        );

        let receipt = CiJobRetryReceipt::builder()
            .pr_url("https://github.com/spinyfin/mono/pull/4336")
            .job_name("buildkite/mono/bazel-build-test")
            .job_id("job-1")
            .retry_job_id("job-2")
            .provider_output("https://buildkite.com/spinyfin/mono/builds/500#job-2")
            .classification_verdict("infra")
            .matched_signature("disk_full")
            .signal_label("disk full")
            .evidence("No space left on device")
            .reason("disk full on host rascal")
            .gatekeeper_action_id("gka_1")
            .build();
        let retry_text = render_retry(&receipt, false).unwrap();
        assert!(retry_text.contains("Gatekeeper audit action: gka_1"));
        assert!(retry_text.contains("Reason: disk full on host rascal"));
    }
}
