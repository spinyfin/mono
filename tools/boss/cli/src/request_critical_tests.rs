use clap::Parser;

use crate::{ChoreCommand, Cli, Commands, TaskCommand};

#[test]
fn request_critical_accepts_exactly_one_of_ask_and_reason() {
    for noun in ["task", "chore"] {
        for (flag, value) in [("--ask", "please"), ("--reason", "main is failing")] {
            let cli = Cli::parse_from(["boss", noun, "request-critical", "task_1", flag, value]);
            let justification = match cli.command {
                Commands::Task {
                    command: TaskCommand::RequestCritical { ids, justification },
                } => {
                    assert_eq!(ids, vec!["task_1".to_owned()]);
                    justification
                }
                Commands::Chore {
                    command: ChoreCommand::RequestCritical { ids, justification },
                } => {
                    assert_eq!(ids, vec!["task_1".to_owned()]);
                    justification
                }
                other => panic!("expected {noun} request-critical, got {other:?}"),
            };
            if flag == "--ask" {
                assert_eq!(justification.ask.as_deref(), Some("please"));
                assert!(justification.reason.is_none());
            } else {
                assert_eq!(justification.reason.as_deref(), Some("main is failing"));
                assert!(justification.ask.is_none());
            }
        }
        assert!(
            Cli::try_parse_from(["boss", noun, "request-critical", "task_1"]).is_err(),
            "{noun}: neither flag must be rejected"
        );
        assert!(
            Cli::try_parse_from([
                "boss",
                noun,
                "request-critical",
                "task_1",
                "--ask",
                "please",
                "--reason",
                "main is failing",
            ])
            .is_err(),
            "{noun}: both flags must be rejected"
        );
    }
}
