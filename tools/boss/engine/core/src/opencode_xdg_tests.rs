use std::path::Path;

use boss_engine_driver::opencode::home;

fn run_jj(jj: &Path, args: &[&str], home: &Path, xdg: Option<&Path>) -> std::process::Output {
    let mut command = std::process::Command::new(jj);
    command
        .args(["--no-pager", "--color=never"])
        .args(args)
        .env("HOME", home)
        .env_remove("JJ_CONFIG");
    match xdg {
        Some(xdg) => {
            command.env("XDG_CONFIG_HOME", xdg);
        }
        None => {
            command.env_remove("XDG_CONFIG_HOME");
        }
    }
    command.output().unwrap()
}

/// Verify the opencode tool-shell environment against the jj under test.
/// jj 0.38+ keeps per-repository configuration beside the XDG user config,
/// so an isolated XDG_CONFIG_HOME must carry both delegates.
#[test]
fn opencode_xdg_delegate_resolves_repo_config_on_modern_jj() {
    let Some(jj) = std::env::var_os("BOSS_JJ_BIN")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
    else {
        return;
    };
    let version = std::process::Command::new(&jj).arg("--version").output().unwrap();
    let version = String::from_utf8_lossy(&version.stdout);
    let mut parts = version.split_whitespace().nth(1).unwrap_or_default().split('.');
    let major = parts.next().and_then(|part| part.parse::<u64>().ok());
    let minor = parts.next().and_then(|part| part.parse::<u64>().ok());
    let modern_repo_config =
        major.is_some_and(|major| major > 0) || matches!((major, minor), (Some(0), Some(minor)) if minor >= 38);
    eprintln!("jj version={version:?} modern_repo_config={modern_repo_config}");

    let tmp = tempfile::tempdir().unwrap();
    let host_home = tmp.path().join("host");
    let host_jj = host_home.join(".config/jj");
    std::fs::create_dir_all(&host_jj).unwrap();
    std::fs::write(
        host_jj.join("config.toml"),
        "[user]\nname = \"Host User\"\nemail = \"host@example.test\"\n",
    )
    .unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_arg = workspace.display().to_string();
    let output = run_jj(&jj, &["git", "init", &workspace_arg], &host_home, None);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let output = run_jj(
        &jj,
        &[
            "-R",
            &workspace_arg,
            "config",
            "set",
            "--repo",
            "boss.verify",
            "\"repo-value\"",
        ],
        &host_home,
        None,
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    // provision() reads the Bedrock token from the host HOME. The test
    // sandbox's hermetic wrapper already keeps this away from real state.
    let token_dir = host_home.join("Library/Application Support/Boss");
    std::fs::create_dir_all(&token_dir).unwrap();
    std::fs::write(token_dir.join("bedrock-bearer-token"), "FAKE_TEST_TOKEN\n").unwrap();
    let _host = boss_engine_driver::test_support::home_override(&host_home);
    let _homes = boss_engine_driver::test_support::opencode_homes_override(&tmp.path().join("homes"));
    let _store = boss_engine_driver::test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let state = home::provision(&workspace, "xdg-jj-run").unwrap();

    // Resolve config exactly as an opencode tool shell does. Modern jj keeps
    // repository config beside the XDG user config, so this must go through
    // the delegate; JJ_CONFIG alone does not relocate repository config.
    let output = std::process::Command::new(&jj)
        .args(["--no-pager", "--color=never"])
        .args(["-R", &workspace_arg, "config", "list", "--repo"])
        .env("HOME", state.opencode_home.join("home"))
        .env("XDG_CONFIG_HOME", state.opencode_home.join("xdg/config"))
        .env("JJ_CONFIG", host_jj.join("config.toml"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    if modern_repo_config {
        assert!(stdout.contains("boss.verify"), "{stdout}");
        assert!(stdout.contains("repo-value"), "{stdout}");
    }
    let output = std::process::Command::new(&jj)
        .args(["--no-pager", "--color=never"])
        .args(["-R", &workspace_arg, "config", "list", "--user"])
        .env("HOME", state.opencode_home.join("home"))
        .env("XDG_CONFIG_HOME", state.opencode_home.join("xdg/config"))
        .env_remove("JJ_CONFIG")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(stdout.contains("Host User"), "{stdout}");
}
