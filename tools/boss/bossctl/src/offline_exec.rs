//! Replace the CLI with the installed offline diagnostic helper.

use std::io::ErrorKind;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use super::{Command as ControlCommand, DispatchAction};

pub(crate) fn is_offline(command: &ControlCommand) -> bool {
    match command {
        ControlCommand::Offline(_) => true,
        ControlCommand::Dispatch {
            action: DispatchAction::Offline(action),
        } => action.is_offline(),
        _ => false,
    }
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
        assert!(is_offline(&parse(&["bossctl", "doctor", "tmux"])));
        assert!(is_offline(&parse(&["bossctl", "enrollment", "list"])));
        assert!(is_offline(&parse(&["bossctl", "logs"])));
    }

    #[test]
    fn offline_help_matches_bossctl_for_shared_nodes() {
        use clap::CommandFactory;
        let mut bossctl = super::super::Cli::command();
        let mut offline = bossctl_offline_args::OfflineCli::command();
        bossctl.build();
        offline.build();
        compare_shared_help(&bossctl, &offline, &[]);
    }

    fn compare_shared_help(bossctl: &clap::Command, offline: &clap::Command, path: &[&str]) {
        let child_names = |cmd: &clap::Command| -> Vec<String> {
            cmd.get_subcommands()
                .map(|sub| sub.get_name().to_string())
                .filter(|name| name != "help")
                .collect()
        };
        let bossctl_children = child_names(bossctl);
        let offline_children = child_names(offline);
        let same_children = offline_children.iter().all(|name| bossctl_children.contains(name))
            && bossctl_children.iter().all(|name| offline_children.contains(name));
        if same_children && !path.is_empty() {
            assert_eq!(
                bossctl.clone().render_long_help().to_string(),
                offline.clone().render_long_help().to_string(),
                "{path:?}",
            );
        }
        for child in offline.get_subcommands().filter(|cmd| cmd.get_name() != "help") {
            let name = child.get_name();
            let bossctl_child = bossctl
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("bossctl is missing offline command {path:?} {name}"));
            let mut next = path.to_vec();
            next.push(name);
            compare_shared_help(bossctl_child, child, &next);
        }
    }

    #[test]
    fn bossctl_help_keeps_offline_commands_in_place() {
        use clap::CommandFactory;
        let mut cmd = super::super::Cli::command();
        cmd.build();
        let names = ordered_subcommand_names(&cmd);
        assert_eq!(
            names[names.iter().position(|n| *n == "doctor").unwrap() + 1],
            "pause",
            "{names:?}"
        );
        assert_eq!(
            names[names.iter().position(|n| *n == "enrollment").unwrap() + 1],
            "executions"
        );
        assert_eq!(
            names[names.iter().position(|n| *n == "merge-clicks").unwrap() + 1],
            "logs"
        );
        let mut dispatch = cmd.find_subcommand("dispatch").unwrap().clone();
        dispatch.build();
        let dispatch_names = ordered_subcommand_names(&dispatch);
        assert_eq!(
            dispatch_names[dispatch_names.iter().position(|n| *n == "ghost-active").unwrap() + 1],
            "pause"
        );
        assert_eq!(
            dispatch_names[dispatch_names.iter().position(|n| *n == "resume").unwrap() + 1],
            "state"
        );
        assert_eq!(
            dispatch_names[dispatch_names.iter().position(|n| *n == "stats").unwrap() + 1],
            "focus"
        );
    }

    fn ordered_subcommand_names(cmd: &clap::Command) -> Vec<&str> {
        let mut names: Vec<_> = cmd
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            .map(|sub| (sub.get_display_order(), sub.get_name()))
            .collect();
        names.sort_unstable();
        names.into_iter().map(|(_, name)| name).collect()
    }
}
