//! `bossctl ci log|retry` — engine-mediated CI job log inspection and
//! infrastructure-classified job retry.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use boss_protocol::{CiJobLogExcerpt, CiJobRetryReceipt, CiRetryTarget, FrontendEvent, rpc};
use boss_protocol_client_convert::{ci_job_log_from_proto, ci_retry_receipt_from_proto};
use boss_protocol_client_operator::v1 as proto;
use clap::Subcommand;
use tonic::Code;

use crate::api_client::{ApiClient, PermissionHint, request, take_operator_outcome};

const READ_CI_JOB_LOG_PATH: &str = "/boss.client.v1.MergeReviewService/ReadCiJobLog";
const RETRY_CI_JOB_PATH: &str = "/boss.client.v1.MergeReviewService/RetryCiJob";

// Allow sequential provider calls, log fallback, and retry receipt lookup.
const CI_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(300);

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
    /// PR/job per hour when `head_sha` is unknown), and audited on the card
    /// and in the gatekeeper digest.
    Retry {
        /// Pull request reference: `<repo#n>`, `<owner/repo#n>`, or full GitHub PR URL.
        #[arg(long)]
        pr: String,
        /// Job/check name, step key, or provider job id. Omit to re-run all
        /// still-failed infrastructure-classified checks on the current PR head
        /// (skipping sibling checks that are already running or passed) or to
        /// recover a failed build with no failed command.
        #[arg(long)]
        job: Option<String>,
        /// Short explanation of why the job is being retried (recorded in audit).
        #[arg(long)]
        reason: String,
    },
}

fn wrap_ci_status(api: &ApiClient, path: &str, op: &str, status: tonic::Status) -> anyhow::Error {
    let message = status.message().to_owned();
    match status.code() {
        Code::FailedPrecondition if message.starts_with("refused") => anyhow!("{op} {message}"),
        Code::FailedPrecondition => anyhow!("{op} failed: {message}"),
        Code::PermissionDenied if message.starts_with("denied") => anyhow!("{op} {message}"),
        Code::PermissionDenied => anyhow!("{op} denied: {message}"),
        _ => api.explain_call_status(path, status),
    }
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, action: CiAction) -> Result<()> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    match action {
        CiAction::Log { pr, job } => {
            let client = api.merge_review_client();
            let body = proto::ReadCiJobLogRequest {
                run_id: None,
                pr: pr.clone(),
                job: job.clone(),
            };
            match take_operator_outcome(
                READ_CI_JOB_LOG_PATH,
                api.call_outcome_with_status_and_attempt_timeout(READ_CI_JOB_LOG_PATH, CI_ATTEMPT_TIMEOUT, || {
                    let mut client = client.clone();
                    let body = body.clone();
                    async move {
                        client
                            .read_ci_job_log(request(body))
                            .await
                            .map(|reply| reply.into_inner())
                    }
                })
                .await,
                |status| wrap_ci_status(&api, READ_CI_JOB_LOG_PATH, "reading CI job log", status),
            )? {
                Some(response) => {
                    let log = response
                        .log
                        .ok_or_else(|| anyhow!("reading CI job log failed: missing required field `log`"))?;
                    let log =
                        ci_job_log_from_proto(log).map_err(|error| anyhow!("reading CI job log failed: {error}"))?;
                    println!("{}", render_log(&log, json)?);
                    Ok(())
                }
                None => {
                    let mut client = super::connect(socket_path).await?;
                    match client.call(rpc::ReadCiJobLog { run_id: None, pr, job }).await {
                        Ok(reply) => {
                            println!("{}", render_log(&reply.log, json)?);
                            Ok(())
                        }
                        Err(boss_client::RpcCallError::Transport(error)) => Err(error).context("reading CI job log"),
                        Err(boss_client::RpcCallError::Reply(event)) => fail_reply("reading CI job log", *event),
                    }
                }
            }
        }
        CiAction::Retry { pr, job, reason } => {
            let client = api.merge_review_client();
            let job = job.unwrap_or_default();
            let body = proto::RetryCiJobRequest {
                pr: pr.clone(),
                job: job.clone(),
                reason: reason.clone(),
            };
            match take_operator_outcome(
                RETRY_CI_JOB_PATH,
                api.call_outcome_with_status_and_attempt_timeout(RETRY_CI_JOB_PATH, CI_ATTEMPT_TIMEOUT, || {
                    let mut client = client.clone();
                    let body = body.clone();
                    async move { client.retry_ci_job(request(body)).await.map(|reply| reply.into_inner()) }
                })
                .await,
                |status| wrap_ci_status(&api, RETRY_CI_JOB_PATH, "retrying CI job", status),
            )? {
                Some(response) => {
                    let receipt = response
                        .receipt
                        .ok_or_else(|| anyhow!("retrying CI job failed: missing required field `receipt`"))?;
                    let receipt = ci_retry_receipt_from_proto(receipt)
                        .map_err(|error| anyhow!("retrying CI job failed: {error}"))?;
                    println!("{}", render_retry(&receipt, json)?);
                    Ok(())
                }
                None => {
                    let mut client = super::connect(socket_path).await?;
                    match client.call(rpc::RetryCiJob { pr, job, reason }).await {
                        Ok(reply) => {
                            println!("{}", render_retry(&reply.receipt, json)?);
                            Ok(())
                        }
                        Err(boss_client::RpcCallError::Transport(error)) => Err(error).context("retrying CI job"),
                        Err(boss_client::RpcCallError::Reply(event)) => fail_reply("retrying CI job", *event),
                    }
                }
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
    Ok(log.render_text())
}

pub(crate) fn render_retry(receipt: &CiJobRetryReceipt, json: bool) -> Result<String> {
    if json {
        return serde_json::to_string_pretty(receipt).context("serializing CI job retry receipt");
    }
    let target = match receipt.retry_target {
        CiRetryTarget::Build => "build",
        CiRetryTarget::Job => "job",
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

    #[tokio::test(start_paused = true)]
    async fn no_retry_allows_slow_ci_provider_operations() {
        let api = ApiClient::for_grpc_socket(
            std::path::PathBuf::from("/tmp/unused-ci-test.sock"),
            boss_client::RetryPolicy::disabled(),
            PermissionHint::CoordinatorAllowed,
        );
        for path in [READ_CI_JOB_LOG_PATH, RETRY_CI_JOB_PATH] {
            let outcome = api
                .call_outcome_with_status_and_attempt_timeout(path, CI_ATTEMPT_TIMEOUT, || async {
                    tokio::time::sleep(Duration::from_secs(21)).await;
                    Ok(())
                })
                .await
                .unwrap();
            assert!(matches!(outcome, crate::api_client::ApiCallOutcome::Ok(())));
        }
    }

    #[tokio::test]
    async fn retry_transport_errors_warn_before_resending() {
        let api = ApiClient::for_grpc_socket(
            std::path::PathBuf::from("/tmp/unused-ci-test.sock"),
            boss_client::RetryPolicy::disabled(),
            PermissionHint::CoordinatorAllowed,
        );
        for status in [
            tonic::Status::unavailable("dropped"),
            tonic::Status::deadline_exceeded("late"),
        ] {
            let error = wrap_ci_status(&api, RETRY_CI_JOB_PATH, "retrying CI job", status).to_string();
            assert!(error.contains("outcome unknown"), "{error}");
            assert!(error.contains("Check the current state before retrying"), "{error}");
        }
    }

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
        assert!(log_job_cli.global.json);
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

        let build_receipt = CiJobRetryReceipt::builder()
            .pr_url("https://github.com/spinyfin/mono/pull/4336")
            .job_name("buildkite/mono/bazel-build-test")
            .job_id("job-1")
            .retry_job_id("job-2")
            .provider_output("https://buildkite.com/spinyfin/mono/builds/500#job-2")
            .classification_verdict("infra")
            .matched_signature("disk_full")
            .evidence("build failed without a failed command")
            .reason("infrastructure failure")
            .retry_target(CiRetryTarget::Build)
            .build();
        let build_text = render_retry(&build_receipt, false).unwrap();
        assert!(build_text.starts_with("Retried CI build `"), "{build_text}");
        let build_json: serde_json::Value = serde_json::from_str(&render_retry(&build_receipt, true).unwrap()).unwrap();
        assert_eq!(build_json["retry_target"], "build");
    }
}
