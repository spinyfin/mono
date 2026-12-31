//! `boss pr status` / `boss pr body` / `boss pr checks` — bounded,
//! read-only worker verbs over PR state Boss already has stored, so a
//! worker session does not need `gh pr view` / `gh pr list --head` /
//! `gh pr checks` just to answer "what's my own PR's mergeable/CI state"
//! or "what's my own PR's current description."
//!
//! Same identity model as `boss context` / `boss propose`: no work-item
//! argument, the caller's own PR is resolved from `BOSS_RUN_ID` on the
//! engine side — see `require_run_id` in `context.rs`.
//!
//! Design: `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//! §"Read-only model access and the exposure boundary".

use boss_protocol::{FrontendEvent, FrontendRequest, PrBodyView, PrChecksOutcome, PrChecksView, PrStatusView, rpc};

use crate::propose::parse_wait_duration_secs;
use crate::propose::render_proposal_rejection;
use crate::{
    CliError, PrChecksArgs, PrCommand, PrStatusArgs, RunContext, connect_for_work, print_entity, unexpected_event,
};

/// Read this worker session's execution id. See `propose::require_run_id`
/// for the reasoning: neither `boss pr status` nor `boss pr body` accepts
/// it as a flag either, so a command copy-pasted between worker panes
/// fails loudly instead of reading another run's PR.
pub(crate) fn require_run_id() -> Result<String, CliError> {
    std::env::var("BOSS_RUN_ID")
        .ok()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| CliError::usage("BOSS_RUN_ID is not set — `boss pr` only works inside a Boss worker session."))
}

pub(crate) async fn run_pr_command(command: PrCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        PrCommand::Status(args) => run_pr_status_command(ctx, args).await,
        PrCommand::Body => run_pr_body_command(ctx).await,
        PrCommand::Checks(args) => run_pr_checks_command(ctx, args).await,
    }
}

async fn run_pr_status_command(ctx: &RunContext, args: PrStatusArgs) -> Result<(), CliError> {
    let run_id = require_run_id()?;
    let mut client = connect_for_work(ctx).await?;
    let response = client
        .send_request(&FrontendRequest::GetPrStatus {
            run_id,
            refresh: args.refresh,
        })
        .await
        .map_err(|err| {
            CliError::engine_unavailable(format!("boss pr status lost the engine connection mid-request: {err}"))
        })?;

    match response {
        FrontendEvent::PrStatusResult { status } => print_entity(ctx, &status, || print_pr_status_human(&status)),
        FrontendEvent::ProposalRejected { error } => Err(render_proposal_rejection(None, error)),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("pr status", &other)),
    }
}

fn print_pr_status_human(status: &PrStatusView) {
    let Some(pr_url) = &status.pr_url else {
        println!("No PR bound to this work item yet.");
        return;
    };
    println!("PR: {pr_url}");
    println!(
        "Mergeable: {}",
        status.mergeable.as_deref().unwrap_or("(not yet probed)")
    );
    println!(
        "Merge state: {}",
        status.merge_state_status.as_deref().unwrap_or("(not yet probed)")
    );
    println!("Head SHA: {}", status.head_sha.as_deref().unwrap_or("(not yet probed)"));
    match &status.observed_at {
        Some(observed_at) => println!("Observed at: {observed_at} (unix epoch seconds)"),
        None => println!("Observed at: never — the merge poller hasn't probed this PR yet"),
    }
    if status.refreshed {
        println!("This response reflects a live check just performed for this call.");
    } else if status.refresh_throttled {
        println!(
            "--refresh was requested but the engine-wide refresh budget was exhausted; \
             showing the last stored observation instead."
        );
    } else {
        println!(
            "This is Boss's last stored observation, not a live check — pass --refresh for \
             a bounded live check."
        );
    }
}

async fn run_pr_body_command(ctx: &RunContext) -> Result<(), CliError> {
    let run_id = require_run_id()?;
    let mut client = connect_for_work(ctx).await?;
    match client.call(rpc::GetPrBody { run_id }).await {
        Ok(rpc::replies::PrBodyResult { body }) => print_entity(ctx, &body, || print_pr_body_human(&body)),
        Err(boss_client::RpcCallError::Transport(err)) => Err(CliError::engine_unavailable(format!(
            "boss pr body lost the engine connection mid-request: {err}"
        ))),
        Err(boss_client::RpcCallError::Reply(event)) => match *event {
            FrontendEvent::ProposalRejected { error } => Err(render_proposal_rejection(None, error)),
            other => Err(CliError::rpc(
                "pr body",
                boss_client::RpcCallError::Reply(Box::new(other)),
            )),
        },
    }
}

async fn run_pr_checks_command(ctx: &RunContext, args: PrChecksArgs) -> Result<(), CliError> {
    let run_id = require_run_id()?;
    let timeout_secs = match args.timeout.as_deref() {
        Some(raw) => Some(parse_wait_duration_secs(raw).map_err(CliError::usage)?),
        None => None,
    };
    let wait = args.wait || timeout_secs.is_some();
    let mut client = connect_for_work(ctx).await?;
    // PostToolUse runs only after a compound shell command exits. Check the
    // local pushed tip before waiting so publish-and-wait cannot use old CI.
    let pushed_head = workspace_pushed_head().await?;
    let response = fetch_pr_checks(&run_id, wait, timeout_secs, pushed_head.as_deref(), async |request| {
        client
            .send_request(&request)
            .await
            .map_err(|err| CliError::engine_unavailable(err.to_string()))
    })
    .await?;

    match response {
        FrontendEvent::PrChecksResult { checks } => {
            if let Some(pushed) = &pushed_head {
                require_pushed_head(&checks, pushed)?;
            }
            print_entity(ctx, &checks, || print_pr_checks_human(&checks))?;
            match checks.outcome {
                PrChecksOutcome::Pass => Ok(()),
                PrChecksOutcome::Fail => Err(CliError::failed("CI failed")),
                PrChecksOutcome::Timeout => Err(CliError::application("CI wait timed out")),
                PrChecksOutcome::Cancelled => Err(CliError::application("CI wait was cancelled")),
                PrChecksOutcome::Error => Err(CliError::application(
                    checks.error.unwrap_or_else(|| "CI observation error".to_owned()),
                )),
                PrChecksOutcome::NoData => Err(CliError::application(checks.error.unwrap_or_else(|| {
                    "no complete CI observation for the announced head yet — pass --wait to hold until it settles"
                        .to_owned()
                }))),
                PrChecksOutcome::NoPr => Err(CliError::application("no PR bound to this work item yet")),
                PrChecksOutcome::Pending => {
                    Err(CliError::application(checks.error.unwrap_or_else(|| {
                        "CI is still running; run this command again".to_owned()
                    })))
                }
            }
        }
        FrontendEvent::ProposalRejected { error } => Err(render_proposal_rejection(None, error)),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("pr checks", &other)),
    }
}

async fn fetch_pr_checks(
    run_id: &str,
    wait: bool,
    timeout_secs: Option<u64>,
    pushed: Option<&str>,
    mut send: impl AsyncFnMut(FrontendRequest) -> Result<FrontendEvent, CliError>,
) -> Result<FrontendEvent, CliError> {
    let response = send(FrontendRequest::GetPrChecks {
        run_id: run_id.to_owned(),
        wait: wait && pushed.is_none(),
        timeout_secs: if pushed.is_none() { timeout_secs } else { None },
        pushed_head: pushed.map(str::to_owned),
    })
    .await?;
    if let (Some(pushed), FrontendEvent::PrChecksResult { checks }) = (pushed, &response) {
        require_pushed_head(checks, pushed)?;
        if wait
            && matches!(
                checks.outcome,
                PrChecksOutcome::NoData | PrChecksOutcome::Pending | PrChecksOutcome::Pass | PrChecksOutcome::Fail
            )
        {
            return send(FrontendRequest::GetPrChecks {
                run_id: run_id.to_owned(),
                wait: true,
                timeout_secs,
                pushed_head: Some(pushed.to_owned()),
            })
            .await;
        }
    }
    Ok(response)
}

async fn workspace_pushed_head() -> Result<Option<String>, CliError> {
    let cwd = std::env::current_dir().map_err(|err| CliError::application(err.to_string()))?;
    if !cwd.ancestors().any(|path| path.join(".jj").is_dir()) {
        return Ok(None);
    }
    let output = tokio::process::Command::new("jj")
        .args([
            "log",
            "--no-graph",
            "-r",
            "latest(remote_bookmarks() & ::@)",
            "-T",
            "commit_id",
        ])
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|err| CliError::application(format!("cannot inspect pushed workspace head: {err}")))?;
    let head = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || head.len() != 40 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CliError::application(
            "cannot verify the pushed workspace head; publish with cube before checking CI",
        ));
    }
    Ok(Some(head))
}

fn require_pushed_head(checks: &PrChecksView, pushed: &str) -> Result<(), CliError> {
    if let Some(observed) = checks.head_sha.as_deref() {
        if observed != pushed {
            return Err(CliError::application(format!(
                "CI head {observed} differs from workspace pushed head {pushed}. If publication just finished, run boss pr checks in a separate tool call so its announcement can finish. If the PR moved externally, fetch and move the workspace onto the PR's new head before checking CI."
            )));
        }
    } else if matches!(checks.outcome, PrChecksOutcome::Pass | PrChecksOutcome::Fail) {
        return Err(CliError::application(
            "settled CI result has no head SHA; cannot verify the pushed head",
        ));
    }
    Ok(())
}

fn print_pr_checks_human(checks: &PrChecksView) {
    match &checks.pr_url {
        Some(pr_url) => println!("PR: {pr_url}"),
        None => println!("PR: (none bound to this work item yet)"),
    }
    println!("Outcome: {}", outcome_label(checks.outcome));
    println!("Head SHA: {}", checks.head_sha.as_deref().unwrap_or("(none)"));
    match &checks.observed_at {
        Some(observed_at) => println!("Observed at: {observed_at} (unix epoch seconds)"),
        None => println!("Observed at: (none)"),
    }
    if let Some(completeness) = &checks.completeness {
        match &checks.completeness_reason {
            Some(reason) => println!("Completeness: {completeness} ({reason})"),
            None => println!("Completeness: {completeness}"),
        }
    }
    if let Some(error) = &checks.error {
        println!("Error: {error}");
    }
    if checks.checks.is_empty() {
        println!("Checks: (none)");
        return;
    }
    println!("Checks:");
    for check in &checks.checks {
        let required = if check.required { "required" } else { "optional" };
        let mut line = format!("  {} [{}] {} {}", check.name, check.role, required, check.verdict);
        if let Some(conclusion) = &check.conclusion {
            line.push_str(&format!(" ({conclusion})"));
        }
        if let Some(url) = &check.details_url {
            line.push_str(&format!(" {url}"));
        }
        println!("{line}");
    }
}

fn outcome_label(outcome: PrChecksOutcome) -> &'static str {
    match outcome {
        PrChecksOutcome::Pass => "pass",
        PrChecksOutcome::Fail => "fail",
        PrChecksOutcome::Pending => "pending",
        PrChecksOutcome::Timeout => "timeout",
        PrChecksOutcome::Cancelled => "cancelled",
        PrChecksOutcome::Error => "error",
        PrChecksOutcome::NoData => "no_data",
        PrChecksOutcome::NoPr => "no_pr",
    }
}

fn print_pr_body_human(body: &PrBodyView) {
    match &body.pr_url {
        Some(pr_url) => println!("PR: {pr_url}"),
        None => println!("PR: (none bound to this work item yet)"),
    }
    match &body.title {
        Some(title) => println!("Title: {title}"),
        None => println!("Title: (none stored)"),
    }
    match &body.body {
        Some(text) if text.is_empty() => println!("Body: (empty description)"),
        Some(text) => {
            println!("Body:");
            println!("{text}");
        }
        None => println!(
            "Body: (none stored — this execution never snapshotted a baseline, most likely \
             because it is about to open a brand-new PR rather than resume an existing one; \
             if you need to confirm this is not a fetch-failure case, fall back to `gh pr view \
             --json body`)"
        ),
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;

    #[test]
    fn publish_then_wait_refuses_previous_heads_pass() {
        let previous = PrChecksView::builder()
            .outcome(PrChecksOutcome::Pass)
            .head_sha("old")
            .build();
        assert!(require_pushed_head(&previous, "new").is_err());
        let unknown = PrChecksView::builder().outcome(PrChecksOutcome::NoData).build();
        assert!(require_pushed_head(&unknown, "new").is_ok());
        let current = PrChecksView::builder()
            .outcome(PrChecksOutcome::Pass)
            .head_sha("new")
            .build();
        assert!(require_pushed_head(&current, "new").is_ok());
    }
    #[tokio::test]
    async fn wait_continues_after_snapshot_window_without_an_observation() {
        for outcome in [PrChecksOutcome::Pass, PrChecksOutcome::Timeout] {
            let mut requests = Vec::new();
            let response = fetch_pr_checks("run", true, Some(60), Some("new"), async |request| {
                requests.push(request);
                let checks = if requests.len() == 1 {
                    // Model a first probe that outlives the engine's five-second snapshot window.
                    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                    PrChecksView::builder().outcome(PrChecksOutcome::NoData).build()
                } else {
                    PrChecksView::builder().outcome(outcome).head_sha("new").build()
                };
                Ok(FrontendEvent::PrChecksResult { checks })
            })
            .await
            .unwrap();
            assert!(matches!(
                &requests[..],
                [
                    FrontendRequest::GetPrChecks {
                        wait: false,
                        timeout_secs: None,
                        ..
                    },
                    FrontendRequest::GetPrChecks {
                        wait: true,
                        timeout_secs: Some(60),
                        ..
                    }
                ]
            ));
            let FrontendEvent::PrChecksResult { checks } = response else {
                panic!("checks response")
            };
            assert_eq!(checks.outcome, outcome);
            require_pushed_head(&checks, "new").unwrap();
        }
    }

    #[tokio::test]
    async fn different_announced_head_is_rejected_before_waiting() {
        let mut calls = 0;
        let result = fetch_pr_checks("run", true, Some(60), Some("new"), async |_| {
            calls += 1;
            Ok(FrontendEvent::PrChecksResult {
                checks: PrChecksView::builder()
                    .outcome(PrChecksOutcome::Pending)
                    .head_sha("old")
                    .build(),
            })
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn published_workspace_head_waits_for_matching_ci() {
        // Cube imports the pushed Git refs before returning. The workspace
        // head therefore matches the announcement even if CI is still pending.
        let mut waited = false;
        let response = fetch_pr_checks("run", true, Some(60), Some("published"), async |request| {
            let FrontendRequest::GetPrChecks { wait, pushed_head, .. } = request else {
                panic!("checks request")
            };
            assert_eq!(pushed_head.as_deref(), Some("published"));
            waited = wait;
            Ok(FrontendEvent::PrChecksResult {
                checks: PrChecksView::builder()
                    .outcome(if wait {
                        PrChecksOutcome::Pass
                    } else {
                        PrChecksOutcome::Pending
                    })
                    .head_sha("published")
                    .build(),
            })
        })
        .await
        .unwrap();
        assert!(waited);
        let FrontendEvent::PrChecksResult { checks } = response else {
            panic!("checks response")
        };
        assert_eq!(checks.outcome, PrChecksOutcome::Pass);
        require_pushed_head(&checks, "published").unwrap();
    }

    #[tokio::test]
    async fn external_move_is_rejected_before_waiting() {
        let error = fetch_pr_checks("run", true, Some(60), Some("published"), async |request| {
            assert!(matches!(request, FrontendRequest::GetPrChecks { wait: false, .. }));
            Ok(FrontendEvent::PrChecksResult {
                checks: PrChecksView::builder()
                    .outcome(PrChecksOutcome::Pass)
                    .head_sha("external")
                    .build(),
            })
        })
        .await
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("external"));
        assert!(message.contains("published"));
        assert!(message.contains("fetch and move"));
    }

    #[tokio::test]
    async fn headless_diagnostics_survive_the_command_flow() {
        for outcome in [
            PrChecksOutcome::NoPr,
            PrChecksOutcome::Timeout,
            PrChecksOutcome::Cancelled,
            PrChecksOutcome::Error,
            PrChecksOutcome::NoData,
        ] {
            let expected = PrChecksView::builder()
                .outcome(outcome)
                .error("publish with cube")
                .build();
            let response = fetch_pr_checks("run", false, None, Some("new"), async |_| {
                Ok(FrontendEvent::PrChecksResult {
                    checks: expected.clone(),
                })
            })
            .await
            .unwrap();
            let FrontendEvent::PrChecksResult { checks } = response else {
                panic!("checks response")
            };
            assert_eq!(checks, expected);
            require_pushed_head(&checks, "new").unwrap();
        }
        for outcome in [PrChecksOutcome::Pass, PrChecksOutcome::Fail] {
            assert!(require_pushed_head(&PrChecksView::builder().outcome(outcome).build(), "new").is_err());
        }
    }

    #[test]
    fn external_head_mismatch_names_heads_and_recovery() {
        let checks = PrChecksView::builder()
            .outcome(PrChecksOutcome::Pass)
            .head_sha("external")
            .build();
        let error = require_pushed_head(&checks, "workspace").unwrap_err();
        let message = format!("{error}");
        assert!(message.contains("external"));
        assert!(message.contains("workspace"));
        assert!(message.contains("fetch and move"));
    }
}
