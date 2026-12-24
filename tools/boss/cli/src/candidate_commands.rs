//! Product candidate inspection and owner decisions.
use crate::*;
use boss_protocol::{CandidateDetails, CandidateRejectReason};

/// Candidates have no task/project short selector: only the canonical value
/// returned by candidate list can name one.
#[derive(Debug, Clone)]
pub(crate) struct CandidateRef(String);

impl std::str::FromStr for CandidateRef {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let valid = value
            .strip_prefix("cand_")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if !valid {
            return Err("expected a canonical cand_… value from boss candidate list".into());
        }
        Ok(Self(value.to_owned()))
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum CandidateCommand {
    /// List open and closed candidates with their origins and rationale.
    List {
        #[arg(long)]
        product: Option<String>,
    },
    /// Create a task in Backlog; repeated acceptance returns the same task.
    Accept {
        #[arg(value_name = "CANDIDATE")]
        candidate: CandidateRef,
        /// Create the task in this project instead of the origin's project.
        #[arg(long = "project-id", value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME, conflicts_with = "no_project")]
        project_id: Option<String>,
        /// Create a standalone chore outside any project.
        #[arg(long = "no-project", conflicts_with = "project_id")]
        no_project: bool,
    },
    /// Reject a candidate without creating work.
    Reject {
        #[arg(value_name = "CANDIDATE")]
        candidate: CandidateRef,
        #[arg(long)]
        reason: Option<CandidateRejectReason>,
    },
    /// Reopen a rejected or lapsed candidate.
    Restore {
        #[arg(value_name = "CANDIDATE")]
        candidate: CandidateRef,
    },
}

fn format_candidate(details: &CandidateDetails) -> String {
    let candidate = &details.candidate;
    let mut text = format!(
        "{}  {}\n  State: {}{}\n  Effort: {}  Age: {} days\n  Rationale: {}\n",
        candidate.id,
        candidate.name,
        candidate.state,
        candidate
            .closure_reason
            .as_ref()
            .map(|reason| format!(" (closed: {reason})"))
            .unwrap_or_default(),
        candidate.effort.as_deref().unwrap_or("unspecified"),
        details.age_seconds / 86400,
        candidate.rationale,
    );
    if let Some(reason) = &candidate.rejection_reason {
        text.push_str(&format!("  Rejection: {reason}\n"));
    }
    if let Some(task) = &candidate.accepted_task_id {
        text.push_str(&format!("  Task: {task}\n"));
    }
    for origin in &details.origins {
        text.push_str(&format!(
            "  Origin: {} (chain {}){}\n    {}\n",
            origin.work_item_id,
            origin.chain_root_id,
            origin.pr_url.as_ref().map(|url| format!(" {url}")).unwrap_or_default(),
            origin.rationale,
        ));
    }
    text
}

pub(crate) async fn run(command: CandidateCommand, ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    match command {
        CandidateCommand::List { product } => {
            let product = resolve_product(&mut client, product, ctx).await?;
            let candidates = rpc_call!(
                client, FrontendRequest::ListCandidates { product_id: product.id }, "candidate list",
                FrontendEvent::CandidatesList { candidates, .. } => candidates,
            )?;
            print_entity(ctx, &serde_json::json!({ "candidates": candidates }), || {
                if candidates.is_empty() {
                    println!("No candidates.");
                }
                for candidate in &candidates {
                    print!("{}", format_candidate(candidate));
                }
            })
        }
        CandidateCommand::Accept {
            candidate,
            project_id,
            no_project,
        } => {
            let project_id = match project_id {
                Some(id) => Some(resolve_selector_to_primary_id(&mut client, ctx, &id, None).await?),
                None => None,
            };
            let request = FrontendRequest::AcceptCandidate {
                id: candidate.0,
                no_project,
                project_id,
            };
            let item = rpc_call!(
                client, request, "candidate accept",
                FrontendEvent::WorkItemCreated { item } => item,
            )?;
            print_entity(ctx, &serde_json::json!({ "item": item }), || {
                println!("Accepted candidate: task {}", item.primary_id())
            })
        }
        command => {
            let request = match command {
                CandidateCommand::Reject { candidate, reason } => FrontendRequest::RejectCandidate {
                    id: candidate.0,
                    reason,
                },
                CandidateCommand::Restore { candidate } => FrontendRequest::RestoreCandidate { id: candidate.0 },
                _ => unreachable!(),
            };
            let candidate = rpc_call!(
                client, request, "candidate decision",
                FrontendEvent::CandidateUpdated { candidate } => candidate,
            )?;
            print_entity(ctx, &serde_json::json!({ "candidate": candidate }), || {
                print!("{}", format_candidate(&candidate))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_commands_parse_owner_actions_and_closed_reasons() {
        let cli = Cli::try_parse_from(["boss", "candidate", "list", "--product", "parser", "--json"]).unwrap();
        assert!(cli.global.json);
        assert!(
            matches!(cli.command, Commands::Candidate { command: CandidateCommand::List { product: Some(p) } } if p == "parser")
        );
        let cli = Cli::try_parse_from(["boss", "candidate", "reject", "cand_one", "--reason", "already_done"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Candidate {
                command: CandidateCommand::Reject {
                    reason: Some(CandidateRejectReason::AlreadyDone),
                    ..
                }
            }
        ));
        assert!(Cli::try_parse_from(["boss", "candidate", "reject", "cand_one", "--reason", "arbitrary"]).is_err());
        for action in ["accept", "reject", "restore"] {
            assert!(Cli::try_parse_from(["boss", "candidate", action, "cand_one", "--json"]).is_ok());
            for invalid in ["task_one", "project_one", "42", "cand_", "cand_ space"] {
                assert!(Cli::try_parse_from(["boss", "candidate", action, invalid]).is_err());
            }
        }
    }

    #[test]
    fn candidate_accept_takes_one_placement_choice() {
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(["boss", "candidate", "accept", "cand_one"].iter().chain(extra)).map(|cli| cli.command)
        };
        assert!(matches!(
            parse(&["--project-id", "proj_one"]),
            Ok(Commands::Candidate {
                command: CandidateCommand::Accept { project_id: Some(p), no_project: false, .. }
            }) if p == "proj_one"
        ));
        assert!(matches!(
            parse(&["--no-project"]),
            Ok(Commands::Candidate {
                command: CandidateCommand::Accept {
                    project_id: None,
                    no_project: true,
                    ..
                }
            })
        ));
        assert!(parse(&["--no-project", "--project-id", "proj_one"]).is_err());
    }

    #[test]
    fn candidate_text_and_json_show_origins_and_decision_context() {
        let details = CandidateDetails {
            candidate: boss_protocol::CandidateTask::builder()
                .id("cand_one")
                .product_id("prod_one")
                .name("Parser repair")
                .description("Preserve final record")
                .rationale("Reproduced data loss")
                .effort("small")
                .state("rejected")
                .rejection_reason("too_small")
                .created_at("100")
                .updated_at("200")
                .build(),
            age_seconds: 172800,
            origins: vec![
                boss_protocol::CandidateOrigin::builder()
                    .source_key("proposal_one")
                    .work_item_id("task_one")
                    .chain_root_id("task_root")
                    .pr_url("https://github.com/example/repo/pull/1")
                    .rationale("Final record dropped")
                    .created_at("100")
                    .build(),
            ],
        };
        let text = format_candidate(&details);
        for expected in [
            "Parser repair",
            "Reproduced data loss",
            "small",
            "2 days",
            "rejected",
            "too_small",
            "task_one",
            "task_root",
            "https://github.com/example/repo/pull/1",
            "Final record dropped",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        let json = serde_json::to_value(&details).unwrap();
        assert_eq!(json["state"], "rejected");
        assert_eq!(json["age_seconds"], 172800);
        assert_eq!(json["origins"][0]["work_item_id"], "task_one");
    }
}
