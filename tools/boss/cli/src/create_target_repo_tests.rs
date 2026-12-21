//! Parse tests for `--target-repo` on chore/task create. Kept out of
//! `tests.rs` so that file stays under the monorepo `max_lines` budget.

use clap::Parser;

use super::{ChoreCommand, Cli, Commands, TaskCommand};

#[test]
fn parses_chore_create_with_target_repo() {
    let cli = Cli::parse_from([
        "boss",
        "chore",
        "create",
        "--product",
        "work",
        "--name",
        "port the patch",
        "--target-repo",
        "spinyfin/nativelink",
    ]);
    match cli.command {
        Commands::Chore {
            command: ChoreCommand::Create(args),
        } => {
            assert_eq!(args.target_repo.as_deref(), Some("spinyfin/nativelink"));
            assert!(args.repo_remote_url.is_none());
        }
        _ => panic!("expected chore create command"),
    }
}

#[test]
fn parses_task_create_with_target_repo() {
    let cli = Cli::parse_from([
        "boss",
        "task",
        "create",
        "--product",
        "work",
        "--project",
        "plan",
        "--name",
        "port the patch",
        "--target-repo",
        "spinyfin/nativelink",
    ]);
    match cli.command {
        Commands::Task {
            command: TaskCommand::Create(args),
        } => {
            assert_eq!(args.target_repo.as_deref(), Some("spinyfin/nativelink"));
            assert!(args.repo_remote_url.is_none());
        }
        _ => panic!("expected task create command"),
    }
}

#[test]
fn chore_create_rejects_repo_together_with_target_repo() {
    let err = Cli::try_parse_from([
        "boss",
        "chore",
        "create",
        "--product",
        "work",
        "--name",
        "x",
        "--repo",
        "git@github.com:myorg/nimbus.git",
        "--target-repo",
        "spinyfin/nativelink",
    ])
    .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("cannot be used with") || text.contains("conflict"),
        "{text}"
    );
}

#[test]
fn parses_task_and_chore_update_with_target_repo() {
    for verb in ["task", "chore"] {
        let cli = Cli::parse_from([
            "boss",
            verb,
            "update",
            "task_fixture",
            "--target-repo",
            "spinyfin/nativelink",
        ]);
        let args = match cli.command {
            Commands::Task {
                command: TaskCommand::Update(args),
            }
            | Commands::Chore {
                command: ChoreCommand::Update(args),
            } => args,
            _ => panic!("expected update command"),
        };
        assert_eq!(args.target_repo.as_deref(), Some("spinyfin/nativelink"));
        assert!(args.repo_remote_url.is_none());
    }
}
