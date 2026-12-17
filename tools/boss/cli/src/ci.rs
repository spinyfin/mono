//! `boss ci log --pr N` — the bounded excerpt of a PR's failing CI job, read
//! by the engine with its own Buildkite access. It is the worker-facing twin
//! of `bossctl ci log`: same request, same engine handler, same rendering.
//!
//! The engine confines a worker to its own PR (the one its task implements,
//! reviews or fixes) and identifies it from the socket peer; `BOSS_RUN_ID` is
//! passed along when set, and is absent outside a worker session.

use boss_protocol::{CiJobLogExcerpt, FrontendEvent, FrontendRequest};

use crate::{CiCommand, CiLogArgs, CliError, RunContext, connect_for_work, print_entity, unexpected_event};

pub(crate) async fn run_ci_command(command: CiCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        CiCommand::Log(args) => run_ci_log_command(ctx, args).await,
    }
}

async fn run_ci_log_command(ctx: &RunContext, args: CiLogArgs) -> Result<(), CliError> {
    let request = log_request(std::env::var("BOSS_RUN_ID").ok(), args);
    let mut client = connect_for_work(ctx).await?;
    let response = client.send_request(&request).await.map_err(|err| {
        CliError::engine_unavailable(format!("boss ci log lost the engine connection mid-request: {err}"))
    })?;

    match response {
        FrontendEvent::CiJobLog { log } => print_ci_log(ctx, &log),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("ci log", &other)),
    }
}

fn log_request(run_id: Option<String>, args: CiLogArgs) -> FrontendRequest {
    FrontendRequest::ReadCiJobLog {
        run_id: run_id.filter(|id| !id.trim().is_empty()),
        pr: args.pr,
        job: args.job,
    }
}

fn print_ci_log(ctx: &RunContext, log: &CiJobLogExcerpt) -> Result<(), CliError> {
    print_entity(ctx, log, || print!("{}", log.render_text()))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Commands};

    fn parse(argv: &[&str]) -> CiLogArgs {
        match Cli::try_parse_from(argv).unwrap().command {
            Commands::Ci {
                command: CiCommand::Log(args),
            } => args,
            other => panic!("expected `ci log`, got {other:?}"),
        }
    }

    #[test]
    fn worker_request_carries_the_run_id_pr_and_job() {
        let request = log_request(
            Some("exec_1".into()),
            parse(&["boss", "ci", "log", "--pr", "42", "--job", "job-test"]),
        );
        let FrontendRequest::ReadCiJobLog { run_id, pr, job } = request else {
            panic!("expected ReadCiJobLog");
        };
        assert_eq!(run_id.as_deref(), Some("exec_1"));
        assert_eq!(pr, "42");
        assert_eq!(job.as_deref(), Some("job-test"));
    }

    #[test]
    fn blank_run_id_is_not_sent() {
        let request = log_request(Some("  ".into()), parse(&["boss", "ci", "log", "--pr", "42"]));
        assert!(matches!(
            request,
            FrontendRequest::ReadCiJobLog {
                run_id: None,
                job: None,
                ..
            }
        ));
    }

    #[test]
    fn pr_is_required() {
        assert!(Cli::try_parse_from(["boss", "ci", "log"]).is_err());
    }
}
