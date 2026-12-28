//! Exercise the process boundary with isolated state and no engine.
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn binary(name: &str) -> PathBuf {
    std::fs::canonicalize(std::env::var(name).unwrap()).unwrap()
}

fn command(binary: &Path, root: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env("HOME", root)
        .env("BOSS_ENGINE_AUTOSTART", "0")
        .env("BOSS_SOCKET_PATH", root.join("absent.sock"))
        .env_remove("BOSS_DB_PATH")
        .env_remove("BOSS_EVENTS_SOCKET");
    command
}

/// Copy an executable in a child process. A write descriptor opened by this
/// process is inherited by any other test thread's fork, and executing the file
/// before that child execs fails with "Text file busy".
fn install(source: &Path, destination: &Path) {
    let status = Command::new("cp")
        .arg("-p")
        .arg(source)
        .arg(destination)
        .status()
        .unwrap();
    assert!(status.success(), "cp {source:?} {destination:?}: {status}");
}

fn script(root: &Path, text: &str) -> PathBuf {
    let source = root.join("helper.source");
    std::fs::write(&source, format!("#!/bin/sh\n{text}\n")).unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.join("helper");
    install(&source, &path);
    path
}

fn assert_same(actual: Output, expected: Output) {
    assert_eq!(actual.status.code(), expected.status.code());
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
}

#[test]
fn forwards_original_arguments_and_preserves_helper_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let helper = script(root.path(), "printf '%s\\n' \"$@\"; printf 'diagnostic\\n' >&2; exit 3");
    for args in [
        vec!["logs", "--json", "--grep", "a space"],
        vec!["--json", "dispatch", "tail"],
        vec!["dispatch", "stats"],
        vec!["dispatch", "diagnose", "exec_example"],
        vec!["dispatch", "ghost-active"],
        vec!["dispatch", "state", "--history"],
        vec!["doctor", "tmux"],
        vec!["enrollment", "list"],
    ] {
        let output = command(&binary("BOSSCTL_TEST_BINARY"), root.path())
            .env("BOSSCTL_OFFLINE_BIN", &helper)
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{args:?}: {output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), args.join("\n") + "\n");
        assert_eq!(output.stderr, b"diagnostic\n");
    }
}

#[test]
fn exec_preserves_the_process_id_and_signal_status() {
    let root = tempfile::tempdir().unwrap();
    let helper = script(root.path(), "printf '%s\\n' \"$$\"; kill -TERM \"$$\"");
    let child = command(&binary("BOSSCTL_TEST_BINARY"), root.path())
        .env("BOSSCTL_OFFLINE_BIN", helper)
        .args(["logs"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), pid.to_string());
    assert_eq!(output.status.signal(), Some(15));
}

#[test]
fn sibling_discovery_and_missing_helper_name_the_actual_location() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("bossctl");
    install(&binary("BOSSCTL_TEST_BINARY"), &cli);
    let missing = root.path().join("bossctl-offline");
    let output = command(&cli, root.path())
        .env_remove("BOSSCTL_OFFLINE_BIN")
        .arg("logs")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains(missing.to_str().unwrap())
    );

    symlink(script(root.path(), "printf 'sibling\\n'; exit 3"), &missing).unwrap();
    let output = command(&cli, root.path())
        .env_remove("BOSSCTL_OFFLINE_BIN")
        .arg("logs")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stdout, b"sibling\n");

    let override_path = root.path().join("missing-override");
    let output = command(&cli, root.path())
        .env("BOSSCTL_OFFLINE_BIN", &override_path)
        .arg("logs")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains(override_path.to_str().unwrap())
    );
}

#[test]
fn falls_back_to_the_helper_in_runfiles_and_names_every_attempt() {
    let root = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(root.path()).unwrap();
    let cli = base.join("bossctl");
    install(&binary("BOSSCTL_TEST_BINARY"), &cli);
    let in_runfiles = base.join("bossctl.runfiles/_main/tools/boss/bossctl-offline/bossctl-offline");
    let run = || {
        command(&cli, &base)
            .env_remove("BOSSCTL_OFFLINE_BIN")
            .arg("logs")
            .output()
            .unwrap()
    };

    let output = run();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    for path in [base.join("bossctl-offline"), in_runfiles.clone()] {
        assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
    }

    std::fs::create_dir_all(in_runfiles.parent().unwrap()).unwrap();
    symlink(script(&base, "printf 'runfiles\\n'; exit 3"), &in_runfiles).unwrap();
    let output = run();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(output.stdout, b"runfiles\n");
}

#[test]
fn a_symlinked_bossctl_finds_the_helper_beside_its_target() {
    let root = tempfile::tempdir().unwrap();
    let installed = root.path().join("installed");
    let links = root.path().join("links");
    std::fs::create_dir_all(&installed).unwrap();
    std::fs::create_dir_all(&links).unwrap();
    install(&binary("BOSSCTL_TEST_BINARY"), &installed.join("bossctl"));
    symlink(
        script(root.path(), "printf 'beside target\\n'; exit 3"),
        installed.join("bossctl-offline"),
    )
    .unwrap();
    symlink(installed.join("bossctl"), links.join("bossctl")).unwrap();
    let output = command(&links.join("bossctl"), root.path())
        .env_remove("BOSSCTL_OFFLINE_BIN")
        .arg("logs")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(output.stdout, b"beside target\n");
}

#[test]
fn real_helper_preserves_text_json_errors_and_damaged_stream_status() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    std::fs::create_dir_all(state.join("dispatch-events")).unwrap();
    std::fs::write(state.join("engine-audit.log"), "first\nsecond\n").unwrap();
    let helper = binary("BOSSCTL_OFFLINE_TEST_BINARY");
    let cli = binary("BOSSCTL_TEST_BINARY");
    for contents in ["", "not a JSON record\n"] {
        std::fs::write(state.join("dispatch-events/current.jsonl"), contents).unwrap();
        for args in [
            vec!["dispatch", "tail"],
            vec!["dispatch", "tail", "--json"],
            vec!["dispatch", "state", "--history"],
            vec!["dispatch", "state", "--history", "--json"],
            vec!["logs", "audit"],
            vec!["logs", "audit", "--json"],
        ] {
            let run = |bin: &Path| {
                command(bin, root.path())
                    .env("BOSSCTL_OFFLINE_BIN", &helper)
                    .args(&args)
                    .arg("--state-root")
                    .arg(&state)
                    .output()
                    .unwrap()
            };
            let output = run(&cli);
            let expected_code = if args[0] == "dispatch" && !contents.is_empty() {
                3
            } else {
                0
            };
            assert_eq!(output.status.code(), Some(expected_code), "{args:?}: {output:?}");
            assert_same(output, run(&helper));
        }
    }
    let args = ["enrollment", "list", "--credentials-dir"];
    let run = |bin: &Path| {
        command(bin, root.path())
            .env("BOSSCTL_OFFLINE_BIN", &helper)
            .args(args)
            .arg(root.path().join("missing"))
            .output()
            .unwrap()
    };
    let output = run(&cli);
    assert_eq!(output.status.code(), Some(1));
    assert_same(output, run(&helper));
}

#[test]
fn help_and_parse_errors_do_not_require_an_installed_helper() {
    let root = tempfile::tempdir().unwrap();
    for (args, status) in [
        (vec!["dispatch", "tail", "--help"], 0),
        (vec!["dispatch", "tail", "--n", "invalid"], 2),
    ] {
        let run = |bin: &Path| {
            command(bin, root.path())
                .env("BOSSCTL_OFFLINE_BIN", root.path().join("missing"))
                .args(&args)
                .output()
                .unwrap()
        };
        let output = run(&binary("BOSSCTL_TEST_BINARY"));
        assert_eq!(output.status.code(), Some(status));
        assert_same(output, run(&binary("BOSSCTL_OFFLINE_TEST_BINARY")));
    }
}
