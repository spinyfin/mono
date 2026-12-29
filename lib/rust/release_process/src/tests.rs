use super::*;
use std::time::Instant;

#[test]
fn process_runner_enforces_subprocess_timeout() {
    let runner = ProcessCommandRunner;
    let cmd = Command::new("sleep", ["5"]);
    let err = runner
        .run_with_timeouts(&cmd, Duration::from_millis(80), None)
        .expect_err("sleep 5 must time out");
    assert!(
        err.to_string().contains("timed out") || err.to_string().contains("exceeded"),
        "{err}"
    );
}

#[test]
fn process_runner_returns_output_before_timeout() {
    let runner = ProcessCommandRunner;
    let cmd = Command::new("echo", ["ok"]);
    let out = runner
        .run_with_timeout(&cmd, Duration::from_secs(5))
        .expect("echo should succeed");
    assert!(out.success);
    assert_eq!(out.stdout.trim(), "ok");
}

#[test]
fn process_runner_returns_promptly_when_a_descendant_holds_the_pipe() {
    let runner = ProcessCommandRunner;
    let cmd = Command::new("sh", ["-c", "sleep 60 & sleep 60"]);
    let started = Instant::now();
    let err = runner
        .run_with_timeouts(&cmd, Duration::from_millis(200), None)
        .expect_err("orphaned sleep must time out");
    assert!(
        err.to_string().contains("timed out")
            || err.to_string().contains("exceeded")
            || err.to_string().contains("stalled"),
        "{err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "pipe drain hung: {:?}",
        started.elapsed()
    );
}

#[test]
fn process_runner_enforces_stall_timeout_before_overall_deadline() {
    let runner = ProcessCommandRunner;
    let cmd = Command::new("sleep", ["30"]);
    let started = Instant::now();
    let err = runner
        .run_with_timeouts(&cmd, Duration::from_secs(30), Some(Duration::from_millis(200)))
        .expect_err("silent sleep must stall");
    assert!(err.to_string().contains("stalled"), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "stall waited for overall timeout: {:?}",
        started.elapsed()
    );
}

#[test]
fn git_network_commands_get_http_and_ssh_timeouts() {
    let args = effective_args(&Command::new("git", ["fetch", "--unshallow", "origin"]));
    assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "http.lowSpeedLimit=1"));
    assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "http.lowSpeedTime=30"));
    assert!(
        args.windows(2)
            .any(|w| w[0] == "-c" && w[1].starts_with("core.sshCommand=") && w[1].contains("ConnectTimeout=30")),
        "{args:?}"
    );
    assert_eq!(
        &args[args.len() - 4..],
        ["fetch", "--progress", "--unshallow", "origin"]
    );
}

#[test]
fn silent_child_succeeds_when_stall_is_disabled() {
    let runner = ProcessCommandRunner;
    let cmd = Command::new("sleep", ["0.4"]);
    let out = runner
        .run_with_timeouts(&cmd, Duration::from_secs(5), None)
        .expect("silent sleep must succeed when stall is disabled");
    assert!(out.success);
}

#[test]
fn gh_release_upload_does_not_use_output_inactivity_stall() {
    let upload = Command::new("gh", ["release", "upload", "tag", "asset", "--clobber"]);
    assert_eq!(stall_timeout_for(&upload), None);
    let api_upload = Command::new(
        "gh",
        [
            "api",
            "-X",
            "POST",
            "https://uploads.github.com/repos/o/r/releases/7/assets?name=a",
            "--input",
            "asset",
        ],
    );
    assert_eq!(stall_timeout_for(&api_upload), None);
    let api_read = Command::new("gh", ["api", "repos/o/r/releases/7"]);
    assert_eq!(stall_timeout_for(&api_read), Some(STALL_TIMEOUT));
    let view = Command::new("gh", ["release", "view", "tag"]);
    assert_eq!(stall_timeout_for(&view), Some(STALL_TIMEOUT));
    let fetch = Command::new("git", ["fetch", "--tags", "origin"]);
    assert_eq!(stall_timeout_for(&fetch), Some(STALL_TIMEOUT));
}

#[test]
fn git_ssh_command_appends_keepalives_to_existing_value() {
    let merged = merge_git_ssh_command(
        Some("ssh -i /tmp/deploy-key -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes"),
        None,
    );
    assert!(merged.starts_with("ssh -i /tmp/deploy-key"), "{merged}");
    assert!(merged.contains("IdentitiesOnly=yes"), "{merged}");
    assert!(merged.contains("StrictHostKeyChecking=yes"), "{merged}");
    assert!(merged.contains("ServerAliveInterval=15"), "{merged}");
    assert!(merged.contains("ConnectTimeout=30"), "{merged}");
    assert!(merged.contains("BatchMode=yes"), "{merged}");
    assert!(merged.contains("ServerAliveCountMax=2"), "{merged}");
}

#[test]
fn git_ssh_command_does_not_duplicate_existing_options() {
    let merged = merge_git_ssh_command(Some("ssh -o ConnectTimeout=10 -o ServerAliveInterval=5"), None);
    assert_eq!(merged.matches("ConnectTimeout=").count(), 1, "{merged}");
    assert!(merged.contains("ConnectTimeout=10"), "{merged}");
    assert_eq!(merged.matches("ServerAliveInterval=").count(), 1, "{merged}");
}

#[test]
fn git_ssh_command_uses_core_when_env_is_unset() {
    let merged = merge_git_ssh_command(None, Some("ssh -i /tmp/from-config"));
    assert!(merged.starts_with("ssh -i /tmp/from-config"), "{merged}");
    assert!(merged.contains("ServerAliveInterval=15"), "{merged}");
}

#[test]
fn git_ls_remote_omits_progress_and_keeps_transport_timeouts() {
    let cmd = Command::new("git", ["ls-remote", "--tags", "origin", "refs/tags/boss-v*"]);
    let args = effective_args(&cmd);
    assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "http.lowSpeedLimit=1"));
    assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "http.lowSpeedTime=30"));
    assert!(
        args.windows(2)
            .any(|w| w[0] == "-c" && w[1].starts_with("core.sshCommand=") && w[1].contains("ConnectTimeout=30")),
        "{args:?}"
    );
    assert!(!args.iter().any(|arg| arg == "--progress"), "{args:?}");
    assert_eq!(
        &args[args.len() - 4..],
        ["ls-remote", "--tags", "origin", "refs/tags/boss-v*"]
    );
    assert_eq!(stall_timeout_for(&cmd), None);
}

#[test]
fn process_runner_runs_real_git_ls_remote_against_local_bare_repo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bare = dir.path().join("remote.git");
    let work = dir.path().join("work");
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed with {status}");
    };
    let bare_str = bare.to_str().expect("utf8 path");
    let work_str = work.to_str().expect("utf8 path");
    run_git(&["init", "--bare", bare_str]);
    run_git(&["init", work_str]);
    run_git(&["-C", work_str, "config", "user.email", "test@example.com"]);
    run_git(&["-C", work_str, "config", "user.name", "Test"]);
    run_git(&["-C", work_str, "commit", "--allow-empty", "-m", "initial"]);
    run_git(&["-C", work_str, "tag", "boss-v0.1.0"]);
    run_git(&["-C", work_str, "push", bare_str, "refs/tags/boss-v0.1.0"]);

    let runner = ProcessCommandRunner;
    let cmd = Command::new("git", ["ls-remote", "--tags", bare_str, "refs/tags/boss-v*"]);
    let out = runner
        .run_with_timeout(&cmd, Duration::from_secs(10))
        .expect("git ls-remote should succeed");
    assert!(out.success, "stderr: {}", out.stderr);
    assert!(out.stdout.contains("refs/tags/boss-v0.1.0"), "stdout: {}", out.stdout);
}

#[test]
fn git_network_child_environment_includes_merged_ssh_command() {
    let cmd = std_command(&Command::new("git", ["fetch", "origin"]));
    let ssh = cmd
        .get_envs()
        .find(|(name, _)| *name == "GIT_SSH_COMMAND")
        .and_then(|(_, value)| value)
        .expect("GIT_SSH_COMMAND must be set on git fetch");
    let ssh = ssh.to_string_lossy();
    assert!(ssh.contains("ServerAliveInterval=15"), "{ssh}");
    assert!(ssh.contains("ConnectTimeout=30"), "{ssh}");
}

#[test]
fn scoped_git_fetch_gets_the_same_transport_guards() {
    let command = Command::new("git", ["-C", "/checkout", "fetch", "--unshallow", "origin"]);
    let args = effective_args(&command);
    assert_eq!(
        &args[args.len() - 6..],
        ["-C", "/checkout", "fetch", "--progress", "--unshallow", "origin"]
    );
    assert!(
        std_command(&command)
            .get_envs()
            .any(|(key, value)| key == "GIT_SSH_COMMAND" && value.is_some())
    );
}

#[test]
fn scoped_fetch_reads_ssh_configuration_from_its_repository() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["init"],
        vec!["config", "core.sshCommand", "ssh -i /tmp/scoped-key"],
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let command = Command::new("git", ["-C", dir.path().to_str().unwrap(), "fetch", "origin"]);
    assert_eq!(core_ssh_command(&command).as_deref(), Some("ssh -i /tmp/scoped-key"));
}
