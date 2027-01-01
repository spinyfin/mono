use anyhow::{Context, Result, bail};
use boss_client::RpcCallError;
use boss_protocol::{FrontendEvent, ResearchWorkspaceOperation, ResearchWorkspaceOutcome, WorkspacePoolEntry, rpc};
use clap::Subcommand;

use crate::connect;

#[derive(Subcommand, Debug)]
pub(crate) enum WorkspaceAction {
    /// List cube workspaces and their current leases. Workspaces are
    /// provisioned on demand — there is no fixed pool, and a fully-leased
    /// listing is not a capacity limit.
    Summary,
    /// Acquire and position a read-only cube workspace lease through the engine
    /// for an interactive coordinator research subagent.
    Lease {
        /// Repository identifier (`mono`), `owner/repo` slug (`spinyfin/mono`),
        /// or the git remote URL of a repository already registered with Cube.
        /// Unregistered repositories are refused.
        repo: String,
        /// Short task summary recorded on the cube lease.
        #[arg(long = "task", value_name = "SUMMARY")]
        task_summary: String,
        /// Position the leased workspace on open pull request N.
        #[arg(long, conflicts_with = "revision")]
        pr: Option<u64>,
        /// Position the leased workspace on a commit SHA or revision.
        #[arg(long)]
        revision: Option<String>,
    },
    /// Release an engine-issued coordinator research workspace lease.
    Release {
        /// Lease UUID returned by `bossctl workspace lease`.
        #[arg(long)]
        lease: String,
    },
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, action: WorkspaceAction) -> Result<()> {
    match action {
        WorkspaceAction::Summary => workspace_summary(socket_path, json).await,
        WorkspaceAction::Lease {
            repo,
            task_summary,
            pr,
            revision,
        } => workspace_lease(socket_path, json, repo, task_summary, pr, revision).await,
        WorkspaceAction::Release { lease } => workspace_release(socket_path, json, lease).await,
    }
}

async fn workspace_summary(socket_path: &Option<String>, json: bool) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let reply = super::typed_rpc_reply(
        client.call(rpc::WorkspacePoolSummary).await,
        "sending WorkspacePoolSummary",
        "workspace summary",
    )?;
    let workspaces = reply.workspaces;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "workspaces": workspaces,
            })
        );
    } else if workspaces.is_empty() {
        println!("no cube workspaces exist yet (they are created on demand)");
    } else {
        for ws in &workspaces {
            print_workspace_entry_short(ws);
        }
    }
    Ok(())
}

async fn workspace_lease(
    socket_path: &Option<String>,
    json: bool,
    repo: String,
    task: String,
    pr: Option<u64>,
    revision: Option<String>,
) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let reply = match client
        .call(rpc::ResearchWorkspace {
            operation: ResearchWorkspaceOperation::Lease {
                repo,
                task,
                pr,
                revision,
            },
        })
        .await
    {
        Ok(reply) => reply,
        Err(RpcCallError::Transport(error)) => {
            return Err(error).context("sending ResearchWorkspace::Lease");
        }
        Err(RpcCallError::Reply(event)) => match *event {
            FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                bail!("engine rejected workspace lease: {message}")
            }
            FrontendEvent::WorkerTierDenied { denial } => {
                bail!("engine denied workspace lease ({}): {}", denial.verb, denial.message)
            }
            other => bail!("engine returned unexpected response: {other:?}"),
        },
    };
    match reply.outcome {
        ResearchWorkspaceOutcome::Leased {
            lease_id,
            repo_id,
            workspace_id,
            workspace_path,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "lease_id": lease_id,
                        "repo_id": repo_id,
                        "workspace_id": workspace_id,
                        "workspace_path": workspace_path,
                        "workspace": {
                            "lease_id": lease_id,
                            "repo_id": repo_id,
                            "workspace_id": workspace_id,
                            "workspace_path": workspace_path,
                        }
                    })
                );
            } else {
                println!("{workspace_id}  repo={repo_id}  lease={lease_id}  path={workspace_path}");
            }
            Ok(())
        }
        outcome => {
            let event = FrontendEvent::from(rpc::replies::ResearchWorkspaceResult { outcome });
            bail!("engine returned unexpected response: {event:?}")
        }
    }
}

async fn workspace_release(socket_path: &Option<String>, json: bool, lease_id: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let reply = match client
        .call(rpc::ResearchWorkspace {
            operation: ResearchWorkspaceOperation::Release { lease_id },
        })
        .await
    {
        Ok(reply) => reply,
        Err(RpcCallError::Transport(error)) => {
            return Err(error).context("sending ResearchWorkspace::Release");
        }
        Err(RpcCallError::Reply(event)) => match *event {
            FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                bail!("engine rejected workspace release: {message}")
            }
            FrontendEvent::WorkerTierDenied { denial } => {
                bail!("engine denied workspace release ({}): {}", denial.verb, denial.message)
            }
            other => bail!("engine returned unexpected response: {other:?}"),
        },
    };
    match reply.outcome {
        ResearchWorkspaceOutcome::Released { lease_id } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "released": true,
                        "lease_id": lease_id,
                    })
                );
            } else {
                println!("released lease {lease_id}");
            }
            Ok(())
        }
        outcome => {
            let event = FrontendEvent::from(rpc::replies::ResearchWorkspaceResult { outcome });
            bail!("engine returned unexpected response: {event:?}")
        }
    }
}

fn print_workspace_entry_short(entry: &WorkspacePoolEntry) {
    let lease = entry.lease_id.as_deref().unwrap_or("-");
    let exec = entry.execution_id.as_deref().unwrap_or("-");
    let task = entry.task.as_deref().unwrap_or("-");
    println!(
        "{}  state={}  lease={}  execution={}  task=\"{}\"  path={}",
        entry.workspace_id, entry.state, lease, exec, task, entry.workspace_path,
    );
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Command};

    #[test]
    fn cli_parses_workspace_lease_and_release_variants() {
        let cli = Cli::try_parse_from([
            "bossctl",
            "workspace",
            "lease",
            "--json",
            "--task",
            "Linux worker capacity metrics",
            "spinyfin/mono",
        ])
        .expect("parse workspace lease");
        assert!(cli.global.json);
        let Command::Workspace {
            action:
                WorkspaceAction::Lease {
                    repo,
                    task_summary,
                    pr,
                    revision,
                },
        } = cli.command
        else {
            panic!("expected Workspace::Lease");
        };
        assert_eq!(repo, "spinyfin/mono");
        assert_eq!(task_summary, "Linux worker capacity metrics");
        assert_eq!(pr, None);
        assert_eq!(revision, None);

        let pr_cli = Cli::try_parse_from([
            "bossctl",
            "workspace",
            "lease",
            "--task",
            "Inspect PR",
            "--pr",
            "5216",
            "mono",
        ])
        .expect("parse workspace lease with --pr");
        assert!(matches!(
            pr_cli.command,
            Command::Workspace {
                action: WorkspaceAction::Lease { pr: Some(5216), .. }
            }
        ));

        assert!(
            Cli::try_parse_from([
                "bossctl",
                "workspace",
                "lease",
                "--task",
                "Conflict",
                "--pr",
                "1",
                "--revision",
                "abc",
                "mono",
            ])
            .is_err(),
            "--pr and --revision must conflict"
        );

        let rel_cli = Cli::try_parse_from([
            "bossctl",
            "workspace",
            "release",
            "--json",
            "--lease",
            "81e3a486-e931-47ef-8e57-4c5c8b36a553",
        ])
        .expect("parse workspace release");
        assert!(rel_cli.global.json);
        assert!(matches!(
            rel_cli.command,
            Command::Workspace {
                action: WorkspaceAction::Release { ref lease }
            } if lease == "81e3a486-e931-47ef-8e57-4c5c8b36a553"
        ));
    }
}
