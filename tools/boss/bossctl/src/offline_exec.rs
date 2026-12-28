//! Replace the CLI with the installed offline diagnostic helper.

use std::io::ErrorKind;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use super::{Command as ControlCommand, DispatchAction, StateArgs};

pub(crate) fn is_offline(command: &ControlCommand) -> bool {
    matches!(
        command,
        ControlCommand::Logs(_)
            | ControlCommand::Doctor { .. }
            | ControlCommand::Enrollment { .. }
            | ControlCommand::Dispatch {
                action: DispatchAction::Tail(_)
                    | DispatchAction::Stats(_)
                    | DispatchAction::Diagnose(_)
                    | DispatchAction::GhostActive(_)
                    | DispatchAction::State(StateArgs { history: true, .. }),
            }
    )
}

pub(crate) fn replace() -> ExitCode {
    let candidates = match std::env::var_os("BOSSCTL_OFFLINE_BIN") {
        Some(path) => vec![PathBuf::from(path)],
        None => match std::env::current_exe() {
            Ok(exe) => helper_candidates(exe),
            Err(error) => {
                eprintln!("bossctl: cannot locate bossctl-offline beside this executable: {error}");
                return ExitCode::FAILURE;
            }
        },
    };
    let mut attempts = Vec::new();
    for helper in candidates {
        // `exec` only returns on failure; try the next location only when
        // nothing is there.
        let error = Command::new(&helper).args(std::env::args_os().skip(1)).exec();
        let absent = error.kind() == ErrorKind::NotFound;
        attempts.push(format!("{}: {error}", helper.display()));
        if !absent {
            break;
        }
    }
    eprintln!(
        "bossctl: could not execute offline helper ({}); install bossctl-offline beside bossctl or set BOSSCTL_OFFLINE_BIN",
        attempts.join("; "),
    );
    ExitCode::FAILURE
}

/// Installed layouts put the helper beside `bossctl`, possibly reached through
/// a symlink. Bazel outputs and repobin's cache instead carry it as runfiles.
fn helper_candidates(exe: PathBuf) -> Vec<PathBuf> {
    let resolved = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
    let mut candidates = vec![resolved.with_file_name("bossctl-offline")];
    for exe in [&exe, &resolved] {
        let mut runfiles = exe.clone().into_os_string();
        runfiles.push(".runfiles");
        let helper = PathBuf::from(runfiles).join("_main/tools/boss/bossctl-offline/bossctl-offline");
        if !candidates.contains(&helper) {
            candidates.push(helper);
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn history_is_offline_and_current_state_is_online() {
        let parse = |args: &[&str]| super::super::Cli::try_parse_from(args).unwrap().command;
        assert!(is_offline(&parse(&["bossctl", "dispatch", "state", "--history"])));
        assert!(!is_offline(&parse(&["bossctl", "dispatch", "state"])));
        assert!(!is_offline(&parse(&["bossctl", "dispatch", "stuck"])));
    }

    #[test]
    fn offline_leaf_help_matches_the_helper() {
        use clap::CommandFactory;
        fn help(mut command: clap::Command, path: &[&str]) -> String {
            command.build();
            let mut leaf = &mut command;
            for part in path {
                leaf = leaf.find_subcommand_mut(part).unwrap();
            }
            leaf.render_long_help().to_string()
        }
        for path in [
            vec!["logs"],
            vec!["doctor", "tmux"],
            vec!["enrollment", "token"],
            vec!["enrollment", "list"],
            vec!["enrollment", "revoke"],
            vec!["dispatch", "tail"],
            vec!["dispatch", "stats"],
            vec!["dispatch", "diagnose"],
            vec!["dispatch", "ghost-active"],
            vec!["dispatch", "state"],
        ] {
            assert_eq!(
                help(super::super::Cli::command(), &path),
                help(bossctl_offline_args::OfflineCli::command(), &path),
                "{path:?}",
            );
        }
    }
}
