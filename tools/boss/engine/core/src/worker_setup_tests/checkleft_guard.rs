use super::super::*;
use super::helpers::*;

// ── checkleft pre-push guard ──────────────────────────────────────────

/// Locate the checkleft pre-push guard PreToolUse hook command (the
/// entry that invokes the push-guard script by its filename).
fn checkleft_push_guard_command(parsed: &serde_json::Value) -> Option<String> {
    parsed["hooks"]["PreToolUse"]
        .as_array()?
        .iter()
        .filter_map(|e| e["hooks"][0]["command"].as_str())
        .find(|c| c.contains(CHECKLEFT_PUSH_GUARD_SCRIPT_NAME))
        .map(str::to_owned)
}

#[test]
fn standard_worker_gets_checkleft_push_guard() {
    // A standard (implementation) worker must carry the deterministic
    // pre-push checkleft gate as a Bash-matched PreToolUse hook.
    let input = sample_input(); // Standard chore worker
    let parsed: serde_json::Value = serde_json::from_str(&render_settings_json(&input, &ClaudeDriver)).unwrap();
    let cmd = checkleft_push_guard_command(&parsed)
        .expect("standard worker PreToolUse must include the checkleft push guard");
    assert!(cmd.contains("python3"), "guard must run via python3: {cmd}");
    let script = checkleft_push_guard_script_path();
    assert!(
        cmd.contains(&shell_quote(&script.display().to_string())),
        "guard must invoke the absolute push-guard script path: {cmd}",
    );
    // The guard is Bash-matched (it inspects the command string).
    let entry = parsed["hooks"]["PreToolUse"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["hooks"][0]["command"]
                .as_str()
                .unwrap_or("")
                .contains(CHECKLEFT_PUSH_GUARD_SCRIPT_NAME)
        })
        .unwrap();
    assert_eq!(entry["matcher"], "Bash", "push guard must match the Bash tool");
}

#[test]
fn reviewer_and_triage_workers_omit_checkleft_push_guard() {
    // Reviewer / triage workers cannot push (their deny rules block it),
    // so the push guard would never fire — it must be omitted.
    for kind in [WorkerKind::Reviewer, WorkerKind::Triage] {
        let mut input = sample_input();
        input.worker_kind = kind.clone();
        let parsed: serde_json::Value = serde_json::from_str(&render_settings_json(&input, &ClaudeDriver)).unwrap();
        assert!(
            checkleft_push_guard_command(&parsed).is_none(),
            "{kind:?} worker must not carry the checkleft push guard",
        );
    }
}

#[test]
fn standard_worker_omits_checkleft_push_guard_only_when_skip_option_set() {
    let input = sample_input();
    let control: serde_json::Value = serde_json::from_str(&render_settings_json_with_options(
        &input,
        &ClaudeDriver,
        &crate::driver::LaunchOptions::default(),
    ))
    .unwrap();
    assert!(
        checkleft_push_guard_command(&control).is_some(),
        "default/control launch options must arm the checkleft push guard",
    );

    let treated: serde_json::Value = serde_json::from_str(&render_settings_json_with_options(
        &input,
        &ClaudeDriver,
        &crate::driver::LaunchOptions {
            skip_prepush_checkleft_gate: true,
            ..crate::driver::LaunchOptions::default()
        },
    ))
    .unwrap();
    assert!(
        checkleft_push_guard_command(&treated).is_none(),
        "skip_prepush_checkleft_gate must omit the checkleft push guard",
    );
    // Other PreToolUse safety guards (e.g. path guard) must remain armed.
    let pre_tool_use = treated["hooks"]["PreToolUse"].as_array().unwrap();
    assert!(
        pre_tool_use
            .iter()
            .filter_map(|e| e["hooks"][0]["command"].as_str())
            .any(|c| c.contains(PATH_GUARD_SCRIPT_NAME)),
        "omitting the checkleft push guard must leave the path guard armed",
    );
}

#[test]
fn remote_workers_omit_checkleft_push_guard() {
    // Remote SSH workers skip the push guard: the gate script is never
    // shipped to the remote host (same reason the path guard is dropped).
    let input = sample_input();
    let parsed: serde_json::Value = serde_json::from_str(&render_remote_settings_json(&input, &ClaudeDriver)).unwrap();
    assert!(
        checkleft_push_guard_command(&parsed).is_none(),
        "remote workers must not carry the checkleft push guard",
    );
}

#[test]
fn checkleft_push_guard_script_has_the_load_bearing_logic() {
    // Guard against an accidental edit that guts the script. The gate
    // hinges on: detecting a push command, resolving checkleft (env
    // override → repobin exec → bin/checkleft → PATH), running
    // `checkleft run`, gating on the exit code, and surfacing the
    // BYPASS_ guidance on a block.
    let s = CHECKLEFT_PUSH_GUARD_SCRIPT;
    assert!(s.contains("is_push_command"), "must detect push commands");
    assert!(s.contains("BOSS_CHECKLEFT_BIN"), "must honour the binary override");
    assert!(
        s.contains("repobin_declares_checkleft") && s.contains("tomllib"),
        "must detect a declared checkleft via the engine's TOML rules (tomllib) so the fail-closed path cannot be gutted"
    );
    assert!(
        s.contains("resolve_repobin") && s.contains("\"exec\""),
        "must prefer dispatching through `repobin exec checkleft` so the gate never \
         runs a stale checkleft resolved from a bare PATH lookup",
    );
    assert!(
        s.contains("probe_repobin_checkleft") && s.contains("--version"),
        "must probe the repobin dispatch before trusting it, so a broken bazel build \
         falls back instead of hard-blocking every push",
    );
    assert!(
        s.contains("bin") && s.contains("checkleft"),
        "must fall back to the repobin-installed checkleft path",
    );
    assert!(
        s.contains(&format!(
            "CHECKLEFT_TIMEOUT_SECONDS = {}",
            crate::driver::CHECKLEFT_GUARD_STEP_TIMEOUT_SECS
        )) && s.contains(&format!(
            "CHECKLEFT_PROBE_TIMEOUT_SECONDS = {}",
            crate::driver::CHECKLEFT_GUARD_STEP_TIMEOUT_SECS
        )),
        "checkleft Bazel-driving invocations must get a two-hour wall-clock cap, not a short kill"
    );
    assert!(s.contains("returncode"), "must gate on checkleft's exit code");
    assert!(
        s.contains("\"decision\"") && s.contains("\"block\"") || s.contains("'block'"),
        "must be able to emit a block decision",
    );
    assert!(
        s.contains("propose blocked --reason"),
        "block message must point at propose blocked for internal errors and false positives"
    );
}

#[test]
fn write_workspace_files_writes_checkleft_push_guard_script_outside_workspace() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        run_id: "run-clguard".into(),
        lease_id: "lease-clguard".into(),
        workspace_path: dir.path().to_path_buf(),
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        boss_event_path: PathBuf::from("/tmp/boss-event"),
        ..sample_input()
    };
    write_workspace_files(&input, &ClaudeDriver).unwrap();

    let script = checkleft_push_guard_script_path();
    assert!(
        script.exists(),
        "push-guard script must be written: {}",
        script.display()
    );
    assert!(
        !script.starts_with(dir.path()),
        "push-guard script must live outside the workspace: {}",
        script.display(),
    );
    let body = std::fs::read_to_string(&script).unwrap();
    assert_eq!(
        body, CHECKLEFT_PUSH_GUARD_SCRIPT,
        "written script must match the source"
    );
    assert!(
        !dir.path()
            .join(".claude")
            .join(CHECKLEFT_PUSH_GUARD_SCRIPT_NAME)
            .exists(),
        "push-guard script must not be written into the workspace .claude/ dir",
    );
}

#[test]
fn heal_worker_settings_json_refreshes_checkleft_push_guard_script() {
    let settings_dir = TempDir::new().unwrap();
    std::fs::write(settings_dir.path().join("ws.json"), "{}").unwrap();

    heal_worker_settings_json(settings_dir.path(), &PathBuf::from("/stable/boss-event"));

    let script = checkleft_push_guard_script_path_in(settings_dir.path());
    assert!(script.exists(), "heal must refresh the push-guard script");
    assert_eq!(std::fs::read_to_string(&script).unwrap(), CHECKLEFT_PUSH_GUARD_SCRIPT);
    assert!(
        !settings_dir.path().join(CHECKLEFT_PUSH_GUARD_SCRIPT_NAME).exists(),
        "heal must not write the unversioned shared path that Codex attests"
    );
}

// ── checkleft pre-push guard execution tests ──────────────────────────
//
// These run the actual guard script (via python3) against a simulated
// Bash tool_input payload, using a fake checkleft binary so the gate's
// block/approve behaviour is verified end-to-end and deterministically.

/// Write an executable fake `checkleft` that records it ran into `marker`
/// and exits 0. Used as a PATH decoy: the marker must not exist after a
/// declared-repo push.
fn write_decoy_checkleft(dir: &Path, marker: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("checkleft");
    let script = format!(
        "#!/bin/sh\nprintf 'decoy ran\\n' >> {}\nexit 0\n",
        shell_quote(&marker.display().to_string())
    );
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

/// Write a non-executable file that subprocess.run cannot exec (PermissionError).
fn write_nonexecutable_checkleft(dir: &Path, name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, b"not executable\n").unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn python3_has_tomllib() -> bool {
    std::process::Command::new("python3")
        .args(["-c", "import tomllib"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Write an executable fake `checkleft` that prints `stdout` and exits
/// with `exit_code`. Returns its path.
fn write_fake_checkleft(dir: &Path, name: &str, exit_code: i32, stdout: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    let script = format!("#!/bin/sh\ncat <<'CHECKLEFT_EOF'\n{stdout}\nCHECKLEFT_EOF\nexit {exit_code}\n");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

/// Write a fake checkleft that emits `stderr_msg` on stderr only (empty
/// stdout) and exits with `exit_code`. Models a parser/internal crash.
fn write_fake_checkleft_stderr_only(dir: &Path, name: &str, exit_code: i32, stderr_msg: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    let script = format!("#!/bin/sh\necho '{stderr_msg}' >&2\nexit {exit_code}\n");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

/// Run the checkleft push guard against a simulated Bash command and
/// return the decision JSON. `checkleft_bin` is passed via
/// `BOSS_CHECKLEFT_BIN` (a nonexistent path simulates "no checkleft").
fn run_push_guard(command: &str, cwd: &Path, checkleft_bin: &Path) -> serde_json::Value {
    use std::io::Write as _;
    let script_dir = TempDir::new().unwrap();
    let script_path = script_dir.path().join(CHECKLEFT_PUSH_GUARD_SCRIPT_NAME);
    std::fs::write(&script_path, CHECKLEFT_PUSH_GUARD_SCRIPT).unwrap();

    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {"command": command},
        "cwd": cwd.display().to_string(),
    })
    .to_string();

    let mut child = std::process::Command::new("python3")
        .arg(&script_path)
        .env_remove("BOSS_WORKER_BIN_DIR")
        .env_remove("BOSS_BIN_DIR")
        .env("BOSS_CHECKLEFT_BIN", checkleft_bin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("python3 must be available");
    child.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
    drop(child.stdin.take());

    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "push guard produced invalid JSON for {command:?}: {e}\nstdout={stdout}\nstderr={}",
            String::from_utf8_lossy(&out.stderr),
        )
    })
}

/// Directory containing the `python3` resolvable via the current process's
/// `PATH`. Overriding `PATH` for the guard subprocess (to control what
/// `shutil.which` sees) would otherwise also break Rust's own executable
/// lookup for `Command::new("python3")`, since that lookup is performed
/// against the *child's* env, not the test process's ambient one.
fn python3_dir() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH must be set for tests");
    std::env::split_paths(&path)
        .find(|dir| dir.join("python3").is_file())
        .expect("python3 must be resolvable on PATH")
}

/// Like [`run_push_guard`] but does not set `BOSS_CHECKLEFT_BIN`, exercising
/// the repobin/PATH-based resolution chain instead. `path_dirs` are
/// prepended (in order) to a `PATH` built for the guard subprocess, so
/// callers can plant fake `repobin`/`checkleft` binaries to observe which
/// one the guard picks.
fn run_push_guard_resolving(command: &str, cwd: &Path, path_dirs: &[&Path]) -> serde_json::Value {
    run_push_guard_resolving_with_env(command, cwd, path_dirs, &[])
}

/// [`run_push_guard_resolving`] with extra environment variables (for example
/// `BOSS_BIN_DIR`) set on the guard subprocess.
fn run_push_guard_resolving_with_env(
    command: &str,
    cwd: &Path,
    path_dirs: &[&Path],
    extra_env: &[(&str, &Path)],
) -> serde_json::Value {
    use std::io::Write as _;
    let script_dir = TempDir::new().unwrap();
    let script_path = script_dir.path().join(CHECKLEFT_PUSH_GUARD_SCRIPT_NAME);
    std::fs::write(&script_path, CHECKLEFT_PUSH_GUARD_SCRIPT).unwrap();

    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {"command": command},
        "cwd": cwd.display().to_string(),
    })
    .to_string();

    // Fake checkleft/repobin scripts are `#!/bin/sh` scripts that use basic
    // shell builtins/utilities (`cat`, `printf`) -- include the standard
    // system dirs so those resolve, alongside python3's own dir. Neither
    // `/bin` nor `/usr/bin` will ever contain a `checkleft` or `repobin`
    // binary, so this does not undermine what's being isolated.
    let mut dirs: Vec<PathBuf> = path_dirs.iter().map(|p| p.to_path_buf()).collect();
    dirs.push(python3_dir());
    dirs.push(PathBuf::from("/bin"));
    dirs.push(PathBuf::from("/usr/bin"));
    let path_var = std::env::join_paths(&dirs).unwrap();

    let mut guard = std::process::Command::new("python3");
    guard
        .arg(&script_path)
        .env_remove("BOSS_CHECKLEFT_BIN")
        .env_remove("BOSS_BIN_DIR")
        .env_remove("BOSS_WORKER_BIN_DIR")
        .env("PATH", &path_var);
    for (key, value) in extra_env {
        guard.env(key, value);
    }
    let mut child = guard
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("python3 must be available");
    child.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
    drop(child.stdin.take());

    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "push guard produced invalid JSON for {command:?}: {e}\nstdout={stdout}\nstderr={}",
            String::from_utf8_lossy(&out.stderr),
        )
    })
}

/// Write an executable fake `repobin` under `bin_dir` that records the argv
/// it was called with (one arg per line) into `argv_out`, then exits 0 with
/// no output — modelling a clean `repobin exec checkleft run`.
fn write_fake_repobin_recording_argv(bin_dir: &Path, argv_out: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin_dir).unwrap();
    let path = bin_dir.join("repobin");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 0\n",
        shell_quote(&argv_out.display().to_string())
    );
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

#[test]
fn push_guard_dispatches_through_repobin_exec_when_repobin_is_installed() {
    // A `repobin` binary at `<repo-root>/bin/repobin` must be preferred over
    // any direct `checkleft` lookup -- this is the fix for the fleet-wide
    // "unknown implementation" failures caused by a stale `checkleft`
    // resolved from a bare PATH search (e.g. an old `cargo install
    // checkleft`). Verify the guard actually shells out to
    // `repobin exec checkleft run`, not some other invocation shape.
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let argv_out = dir.path().join("argv.txt");
    write_fake_repobin_recording_argv(&bin_dir, &argv_out);

    let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[]);
    assert_eq!(
        decision["decision"], "approve",
        "a clean repobin-dispatched checkleft must allow the push: {decision}"
    );

    let argv = std::fs::read_to_string(&argv_out).expect("fake repobin must have recorded its argv");
    let args: Vec<&str> = argv.lines().collect();
    assert_eq!(
        args,
        vec!["exec", "checkleft", "run"],
        "guard must dispatch via `repobin exec checkleft run`: {argv:?}"
    );
}

#[test]
fn push_guard_prefers_the_bundled_repobin_over_a_decoy_earlier_on_path() {
    // A user-shell `repobin` ahead of the bundle on PATH (the shape of
    // `~/bin/repobin`) must not win: the guard dispatches through
    // `$BOSS_BIN_DIR/repobin` by absolute path.
    let dir = TempDir::new().unwrap();
    let bundle = TempDir::new().unwrap();
    let decoy = TempDir::new().unwrap();
    let bundled_argv = dir.path().join("bundled-argv.txt");
    let decoy_argv = dir.path().join("decoy-argv.txt");
    write_fake_repobin_recording_argv(bundle.path(), &bundled_argv);
    write_fake_repobin_recording_argv(decoy.path(), &decoy_argv);

    let decision = run_push_guard_resolving_with_env(
        "jj git push -b boss/foo --allow-new",
        dir.path(),
        &[decoy.path(), bundle.path()],
        &[("BOSS_BIN_DIR", bundle.path())],
    );
    assert_eq!(decision["decision"], "approve", "{decision}");
    let argv = std::fs::read_to_string(&bundled_argv).expect("the bundled repobin must have run");
    assert_eq!(argv.lines().collect::<Vec<_>>(), vec!["exec", "checkleft", "run"]);
    assert!(!decoy_argv.exists(), "the decoy repobin on PATH must never be executed");
}

#[test]
fn push_guard_blocks_when_repobin_exits_2_on_a_config_error() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new().unwrap();
    let bundle = TempDir::new().unwrap();
    let stale = TempDir::new().unwrap();
    let bundled_argv = dir.path().join("bundled-argv.txt");
    let stale_argv = dir.path().join("stale-argv.txt");
    write_fake_repobin_exiting(
        bundle.path(),
        &bundled_argv,
        2,
        "failed to parse defaults file: invalid yaml",
    );
    write_fake_repobin_recording_argv(stale.path(), &stale_argv);
    symlink("repobin", stale.path().join("checkleft")).unwrap();

    let decision = run_push_guard_resolving_with_env(
        "jj git push -b boss/foo --allow-new",
        dir.path(),
        &[stale.path()],
        &[("BOSS_BIN_DIR", bundle.path())],
    );
    assert_eq!(
        decision["decision"], "block",
        "a parse/pin error (exit 2) must block rather than skip as not-configured: {decision}"
    );
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("failed to parse defaults file"),
        "block reason must surface the parse error: {reason}"
    );
    assert!(
        !stale_argv.exists(),
        "PATH checkleft -> repobin multiplexer must never run"
    );
}

#[test]
fn push_guard_skips_when_repobin_is_genuinely_unconfigured() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new().unwrap();
    let bundle = TempDir::new().unwrap();
    let stale = TempDir::new().unwrap();
    let bundled_argv = dir.path().join("bundled-argv.txt");
    let stale_argv = dir.path().join("stale-argv.txt");
    write_fake_repobin_exiting(bundle.path(), &bundled_argv, 3, "tool `checkleft` is not configured");
    write_fake_repobin_recording_argv(stale.path(), &stale_argv);
    symlink("repobin", stale.path().join("checkleft")).unwrap();

    let decision = run_push_guard_resolving_with_env(
        "jj git push -b boss/foo --allow-new",
        dir.path(),
        &[stale.path()],
        &[("BOSS_BIN_DIR", bundle.path())],
    );
    assert_eq!(
        decision["decision"], "approve",
        "exit 3 (not configured) with a PATH multiplexer must skip: {decision}"
    );
    assert!(
        !stale_argv.exists(),
        "PATH checkleft -> repobin multiplexer must never run when not configured"
    );
}

/// Write an executable fake `repobin` that always exits non-zero and
/// records its argv (one arg per line) into `argv_out`, modelling a
/// dispatch/build failure (e.g. a broken bazel target) for every
/// subcommand, including the `--version` probe.
fn write_fake_repobin_failing(bin_dir: &Path, argv_out: &Path) -> PathBuf {
    write_fake_repobin_exiting(bin_dir, argv_out, 1, "repobin: bazel build failed")
}

fn write_fake_repobin_exiting(bin_dir: &Path, argv_out: &Path, exit_code: i32, stderr_msg: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin_dir).unwrap();
    let path = bin_dir.join("repobin");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\necho '{}' >&2\nexit {}\n",
        shell_quote(&argv_out.display().to_string()),
        stderr_msg.replace('\'', "'\\''"),
        exit_code
    );
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

#[test]
fn push_guard_env_override_wins_over_a_present_repobin() {
    // BOSS_CHECKLEFT_BIN must beat repobin even when a repobin binary is
    // installed at <repo-root>/bin/repobin -- the override is for tests and
    // exceptional cases and must not be silently shadowed by the new
    // repobin-preferred resolution step.
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let argv_out = dir.path().join("argv.txt");
    write_fake_repobin_recording_argv(&bin_dir, &argv_out);
    let override_checkleft =
        write_fake_checkleft(dir.path(), "override-checkleft", 1, "error[rustfmt]: needs formatting");

    let decision = run_push_guard("jj git push -b boss/foo --allow-new", dir.path(), &override_checkleft);
    assert_eq!(
        decision["decision"], "block",
        "decision must come from the override checkleft: {decision}"
    );
    assert!(
        decision["reason"].as_str().unwrap_or("").contains("error[rustfmt]"),
        "block reason must come from the override checkleft, not repobin: {decision}"
    );
    assert!(
        !argv_out.exists(),
        "repobin must never be invoked once BOSS_CHECKLEFT_BIN is set"
    );
}

#[test]
fn push_guard_uses_pinned_launcher_without_bundle_env() {
    let dir = TempDir::new().unwrap();
    let engine_bin = TempDir::new().unwrap();
    let worker_bin = TempDir::new().unwrap();
    let decoy = TempDir::new().unwrap();
    let engine_argv = dir.path().join("engine-argv.txt");
    let decoy_argv = dir.path().join("decoy-argv.txt");
    let repobin = write_fake_repobin_recording_argv(engine_bin.path(), &engine_argv);
    write_fake_repobin_recording_argv(decoy.path(), &decoy_argv);
    boss_engine_worker_bin::environment::write_repo_tool_launcher(worker_bin.path(), "checkleft", Some(&repobin))
        .unwrap();
    let decision = run_push_guard_resolving_with_env(
        "jj git push -b boss/foo",
        dir.path(),
        &[decoy.path()],
        &[("BOSS_WORKER_BIN_DIR", worker_bin.path())],
    );
    assert_eq!(decision["decision"], "approve", "{decision}");
    assert_eq!(
        std::fs::read_to_string(engine_argv)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec!["exec", "checkleft", "run"]
    );
    assert!(!decoy_argv.exists(), "host repobin must never run");
}

#[test]
fn push_guard_falls_back_when_repobin_dispatch_fails() {
    // A repobin whose underlying bazel dispatch is broken (e.g. an
    // unrelated crate failing to build) must not hard-block every push as
    // a checkleft "internal error" with no BYPASS_ escape -- the guard
    // must probe the dispatch first and fall back to the legacy
    // <repo-root>/bin/checkleft resolution when the probe fails.
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let argv_out = dir.path().join("argv.txt");
    write_fake_repobin_failing(&bin_dir, &argv_out);
    let checkleft = write_fake_checkleft(&bin_dir, "checkleft", 1, "error[rustfmt]: needs formatting");
    assert!(checkleft.starts_with(&bin_dir));

    let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[]);
    assert_eq!(
        decision["decision"], "block",
        "must fall back to <repo-root>/bin/checkleft when the repobin dispatch probe fails: {decision}"
    );
    assert!(
        decision["reason"].as_str().unwrap_or("").contains("error[rustfmt]"),
        "block reason must come from the repo-root checkleft, not a repobin dispatch error: {decision}"
    );
    let probed = std::fs::read_to_string(&argv_out).expect("fake repobin must have recorded its argv");
    assert!(
        probed.lines().eq(["exec", "checkleft", "--version"]),
        "guard must only have probed with --version, never attempted `run` on the broken repobin: {probed:?}"
    );
}

#[test]
fn push_guard_falls_back_to_repo_root_checkleft_when_no_repobin_found() {
    // Repos without repobin (or a repobin not yet installed in this
    // workspace) must still get the legacy `<repo-root>/bin/checkleft`
    // resolution -- this fix must not regress that path.
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let checkleft = write_fake_checkleft(&bin_dir, "checkleft", 1, "error[rustfmt]: needs formatting");
    assert!(checkleft.starts_with(&bin_dir));

    let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[]);
    assert_eq!(
        decision["decision"], "block",
        "must fall back to `<repo-root>/bin/checkleft` when no repobin is found: {decision}"
    );
    assert!(
        decision["reason"].as_str().unwrap_or("").contains("error[rustfmt]"),
        "block reason must come from the repo-root checkleft: {decision}"
    );
}

#[test]
fn push_guard_blocks_declared_repobin_checkleft_when_workspace_entry_is_missing() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("REPOBIN.toml"),
        "  [tools.checkleft]  \ntarget = \"//tools/checkleft:checkleft\"\n",
    )
    .unwrap();
    let path_dir = TempDir::new().unwrap();
    let decoy_marker = dir.path().join("decoy-invoked");
    write_decoy_checkleft(path_dir.path(), &decoy_marker);

    let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[path_dir.path()]);
    assert_eq!(
        decision["decision"], "block",
        "a declared repobin checkleft must not fall back to PATH: {decision}"
    );
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("bin/checkleft"),
        "must name the missing workspace entry: {reason}"
    );
    assert!(
        reason.contains("repobin install --bin-dir bin/"),
        "without the mono installer, must name the generic repair: {reason}"
    );
    assert!(
        !decoy_marker.exists(),
        "the PATH decoy must never have run: {}",
        decoy_marker.display()
    );
}

#[test]
fn push_guard_surfaces_repobin_probe_failure_when_declared_workspace_entry_is_missing() {
    // REPOBIN.toml declares checkleft, <root>/bin/checkleft is absent, and
    // the bundled/workspace repobin probe fails. Keep `repobin exec checkleft`
    // so the gate blocks with the underlying build error instead of a generic
    // "bin/checkleft missing" message.
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("REPOBIN.toml"),
        "[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft\"\n",
    )
    .unwrap();
    let bin_dir = dir.path().join("bin");
    let argv_out = dir.path().join("argv.txt");
    write_fake_repobin_failing(&bin_dir, &argv_out);

    let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[]);
    assert_eq!(
        decision["decision"], "block",
        "a failed repobin probe in a declaring repo must still block: {decision}"
    );
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("repobin: bazel build failed"),
        "block reason must surface the repobin build error: {reason}"
    );
    assert!(
        !reason.contains("bin/checkleft"),
        "must not hide the probe failure behind a missing-shim message: {reason}"
    );
    let argv = std::fs::read_to_string(&argv_out).expect("fake repobin must have recorded its argv");
    let args: Vec<&str> = argv.lines().collect();
    assert_eq!(
        args,
        vec!["exec", "checkleft", "--version", "exec", "checkleft", "run"],
        "guard must probe then run through the failing repobin: {argv:?}"
    );
}

#[test]
fn push_guard_blocks_jj_git_push_when_checkleft_fails() {
    let dir = TempDir::new().unwrap();
    let checkleft = write_fake_checkleft(dir.path(), "checkleft", 1, "error[rustfmt]: needs formatting");
    let decision = run_push_guard("jj git push -b boss/foo --allow-new", dir.path(), &checkleft);
    assert_eq!(
        decision["decision"], "block",
        "a failing checkleft must block the push: {decision}"
    );
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("error[rustfmt]"),
        "block reason must echo the findings: {reason}"
    );
    assert!(
        reason.contains("Fix the findings above and retry"),
        "block reason must keep root-cause retry guidance: {reason}"
    );
    assert!(
        reason.contains("propose blocked --reason"),
        "false-positive branch must escalate via propose blocked, not a BYPASS_ directive: {reason}"
    );
    assert!(
        reason.contains("Do not add a `BYPASS_"),
        "workers must be told not to add a BYPASS_ directive: {reason}"
    );
}

#[test]
fn push_guard_blocks_git_push_when_checkleft_fails() {
    let dir = TempDir::new().unwrap();
    let checkleft = write_fake_checkleft(dir.path(), "checkleft", 1, "error[clippy]: bad");
    let decision = run_push_guard("git push --force-with-lease github my-branch", dir.path(), &checkleft);
    assert_eq!(
        decision["decision"], "block",
        "git push with a failing checkleft must block: {decision}"
    );
}

#[test]
fn push_guard_allows_push_when_checkleft_passes() {
    let dir = TempDir::new().unwrap();
    let checkleft = write_fake_checkleft(dir.path(), "checkleft", 0, "checks: no findings");
    let decision = run_push_guard("jj git push -b boss/foo", dir.path(), &checkleft);
    assert_eq!(
        decision["decision"], "approve",
        "a clean checkleft must allow the push: {decision}"
    );
}

#[test]
fn push_guard_approves_non_push_command_without_running_checkleft() {
    let dir = TempDir::new().unwrap();
    // checkleft would fail if invoked — but a non-push command must never
    // invoke it, so the decision is approve.
    let checkleft = write_fake_checkleft(dir.path(), "checkleft", 1, "error: would block");
    let decision = run_push_guard("jj describe -m 'wip'", dir.path(), &checkleft);
    assert_eq!(
        decision["decision"], "approve",
        "non-push command must approve: {decision}"
    );
}

#[test]
fn push_guard_approves_describe_with_push_phrase_in_message() {
    let dir = TempDir::new().unwrap();
    let checkleft = write_fake_checkleft(dir.path(), "checkleft", 1, "error: would block");
    // "git push" is inside the quoted commit message — shlex keeps it as a
    // single token, so it must NOT be treated as a push.
    let decision = run_push_guard(r#"jj describe -m "git push the fix to prod""#, dir.path(), &checkleft);
    assert_eq!(
        decision["decision"], "approve",
        "push phrase in a commit message must not block: {decision}"
    );
}

#[test]
fn push_guard_approves_when_no_checkleft_binary() {
    let dir = TempDir::new().unwrap();
    // A nonexistent override path → resolve returns None → fail open.
    let missing = dir.path().join("does-not-exist-checkleft");
    let decision = run_push_guard("jj git push -b boss/foo --allow-new", dir.path(), &missing);
    assert_eq!(
        decision["decision"], "approve",
        "a repo without a checkleft binary must allow the push (fail open): {decision}",
    );
}

#[test]
fn push_guard_reports_internal_error_when_only_stderr() {
    // When checkleft exits non-zero with nothing on stdout but an error on
    // stderr (e.g. a parser crash on an unknown VCS status code), the guard
    // must use the "internal error" message rather than "errors that must be
    // fixed". This prevents workers from thinking they have policy violations
    // to fix or from reaching for BYPASS_ directives unnecessarily.
    let dir = TempDir::new().unwrap();
    let checkleft = write_fake_checkleft_stderr_only(
        dir.path(),
        "checkleft",
        1,
        "error: unsupported jj diff summary line: X some/file.rs",
    );
    let decision = run_push_guard("jj git push -b boss/foo --allow-new", dir.path(), &checkleft);
    assert_eq!(
        decision["decision"], "block",
        "a crashing checkleft must still block the push: {decision}",
    );
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("internal error"),
        "block reason must say 'internal error', not 'errors that must be fixed': {reason}",
    );
    assert!(
        !reason.contains("BYPASS_"),
        "internal error message must NOT include bypass guidance: {reason}",
    );
    assert!(
        reason.contains("propose blocked --reason"),
        "internal error must name propose blocked when the retry still fails: {reason}",
    );
    assert!(
        reason.contains("unsupported jj diff summary line"),
        "block reason must include the stderr detail: {reason}",
    );
}

#[test]
fn push_guard_blocks_declared_pins_checkleft_when_workspace_entry_is_missing() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("REPOBIN.toml"),
        "  [pins.checkleft]  \nrepo = \"https://example.invalid/mono.git\"\n",
    )
    .unwrap();
    let path_dir = TempDir::new().unwrap();
    let decoy_marker = dir.path().join("decoy-invoked");
    write_decoy_checkleft(path_dir.path(), &decoy_marker);

    let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[path_dir.path()]);
    assert_eq!(
        decision["decision"], "block",
        "a declared [pins.checkleft] must not fall back to PATH: {decision}"
    );
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("bin/checkleft"),
        "must name the missing workspace entry: {reason}"
    );
    assert!(
        !decoy_marker.exists(),
        "the PATH decoy must never have run: {}",
        decoy_marker.display()
    );
}

#[test]
fn push_guard_names_mono_installer_when_present() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("REPOBIN.toml"),
        "[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft\"\n",
    )
    .unwrap();
    let installer = dir.path().join("tools/repobin/shim/install-workspace-shims.sh");
    std::fs::create_dir_all(installer.parent().unwrap()).unwrap();
    std::fs::write(&installer, "#!/bin/sh\n").unwrap();

    let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[]);
    assert_eq!(decision["decision"], "block", "{decision}");
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("install-workspace-shims.sh"),
        "must name the installer when it exists: {reason}"
    );
    assert!(
        !reason.contains("repobin install --bin-dir bin/"),
        "must not name the generic repair when the installer exists: {reason}"
    );
}

#[test]
fn push_guard_blocks_when_declared_checkleft_raises() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("REPOBIN.toml"),
        "[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft\"\n",
    )
    .unwrap();
    let blocked = write_nonexecutable_checkleft(dir.path(), "not-executable-checkleft");
    let decision = run_push_guard("jj git push -b boss/foo --allow-new", dir.path(), &blocked);
    assert_eq!(
        decision["decision"], "block",
        "a declared checkleft that cannot exec must block: {decision}"
    );
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("did not complete"),
        "must name the fail-closed exception: {reason}"
    );
    assert!(
        reason.contains("repobin install --bin-dir bin/"),
        "non-timeout exception must name a repair: {reason}"
    );
}

#[test]
fn push_guard_approves_when_undeclared_checkleft_raises() {
    let dir = TempDir::new().unwrap();
    let blocked = write_nonexecutable_checkleft(dir.path(), "not-executable-checkleft");
    let decision = run_push_guard("jj git push -b boss/foo --allow-new", dir.path(), &blocked);
    assert_eq!(
        decision["decision"], "approve",
        "an undeclared repo with no bin/checkleft must fail open on exec error: {decision}"
    );
}

#[test]
fn push_guard_blames_unusable_checkleft_override_not_workspace_entry() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("REPOBIN.toml"),
        "[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft\"\n",
    )
    .unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    write_fake_checkleft(&bin_dir, "checkleft", 0, "workspace checkleft would have passed");
    let missing = dir.path().join("missing-override-checkleft");
    let decision = run_push_guard("jj git push -b boss/foo --allow-new", dir.path(), &missing);
    assert_eq!(
        decision["decision"], "block",
        "an unusable override in a declaring repo must block: {decision}"
    );
    let reason = decision["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("BOSS_CHECKLEFT_BIN"),
        "must blame the override: {reason}"
    );
    assert!(
        reason.contains("missing-override-checkleft"),
        "must name the override path: {reason}"
    );
    assert!(
        !reason.contains("is missing or not executable"),
        "must not blame bin/checkleft when the override is the cause: {reason}"
    );
}

#[test]
fn push_guard_toml_declaration_matches_engine_shapes() {
    // Same texts as declarations_use_toml_syntax_and_ignore_string_contents
    // in worker-bin. tomllib (Python 3.11+) matches the engine; the line-match
    // fallback on macOS 3.9 only agrees on canonical section headers and
    // commented-out lines.
    let has_tomllib = python3_has_tomllib();
    let canonical = [
        "[tools.checkleft]\ntarget = \"//:tool\"",
        "[pins.checkleft]\nrepo = \"https://example.invalid/mono.git\"",
    ];
    let extra_declared: &[&str] = &[
        "[tools.\"checkleft\"]\ntarget = '//:tool#name'",
        "[ tools.checkleft ]\ntarget = '//:tool'",
        "[tools]\n\"checkleft\" = { target = '//:tool' }",
        "tools.checkleft.target = '//:tool'",
        "tools = { checkleft = { target = '//:tool' } }",
        "[pins.\"checkleft\"]\nrepo = \"https://example.invalid/mono.git\"",
        "[ pins.checkleft ]\nrepo = \"https://example.invalid/mono.git\"",
        "[pins]\n\"checkleft\" = { repo = \"https://example.invalid/mono.git\" }",
        "pins.checkleft.repo = \"https://example.invalid/mono.git\"",
        "pins = { checkleft = { repo = \"https://example.invalid/mono.git\" } }",
    ];
    let extra_undeclared: &[&str] = &[
        "description = '''\n[tools.checkleft]\n'''",
        "description = \"\"\"\n[pins.checkleft]\n\"\"\"",
        "[tools.checkleft]\ntarget =",
    ];
    let always_undeclared = ["# [tools.checkleft]\nversion = 1"];

    let mut declared: Vec<&str> = canonical.to_vec();
    if has_tomllib {
        declared.extend_from_slice(extra_declared);
    }
    for text in declared {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("REPOBIN.toml"), text).unwrap();
        let path_dir = TempDir::new().unwrap();
        let decoy_marker = dir.path().join("decoy-invoked");
        write_decoy_checkleft(path_dir.path(), &decoy_marker);
        let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[path_dir.path()]);
        assert_eq!(
            decision["decision"], "block",
            "declared shape must not fall back to PATH: {text:?} {decision}"
        );
        assert!(!decoy_marker.exists(), "PATH decoy ran for declared shape: {text:?}");
    }

    let mut undeclared: Vec<&str> = always_undeclared.to_vec();
    if has_tomllib {
        undeclared.extend_from_slice(extra_undeclared);
    }
    for text in undeclared {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("REPOBIN.toml"), text).unwrap();
        let path_dir = TempDir::new().unwrap();
        let decoy_marker = dir.path().join("decoy-invoked");
        write_decoy_checkleft(path_dir.path(), &decoy_marker);
        let decision = run_push_guard_resolving("jj git push -b boss/foo --allow-new", dir.path(), &[path_dir.path()]);
        assert_eq!(
            decision["decision"], "approve",
            "undeclared shape must fail open (PATH decoy ok): {text:?} {decision}"
        );
    }
}

#[test]
fn push_guard_trusts_worker_bin_launcher_over_toml_fallback() {
    // Engine already decided: BOSS_WORKER_BIN_DIR set without a launcher
    // means the workspace does not declare checkleft, even if REPOBIN.toml
    // has a canonical [tools.checkleft] table.
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("REPOBIN.toml"),
        "[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft\"\n",
    )
    .unwrap();
    let worker_bin = TempDir::new().unwrap();
    let path_dir = TempDir::new().unwrap();
    let decoy_marker = dir.path().join("decoy-invoked");
    write_decoy_checkleft(path_dir.path(), &decoy_marker);
    let decision = run_push_guard_resolving_with_env(
        "jj git push -b boss/foo --allow-new",
        dir.path(),
        &[path_dir.path()],
        &[("BOSS_WORKER_BIN_DIR", worker_bin.path())],
    );
    assert_eq!(
        decision["decision"], "approve",
        "a pinned worker bin without a launcher must not treat TOML as required: {decision}"
    );
    assert!(
        decoy_marker.exists(),
        "PATH fallback is allowed when the engine did not pin a launcher"
    );

    // Launcher present (even a non-executable file) means required: PATH
    // decoy must not run, and the missing workspace entry blocks.
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("REPOBIN.toml"), "# [tools.checkleft]\nversion = 1\n").unwrap();
    let worker_bin = TempDir::new().unwrap();
    write_nonexecutable_checkleft(worker_bin.path(), "checkleft");
    let path_dir = TempDir::new().unwrap();
    let decoy_marker = dir.path().join("decoy-invoked");
    write_decoy_checkleft(path_dir.path(), &decoy_marker);
    let decision = run_push_guard_resolving_with_env(
        "jj git push -b boss/foo --allow-new",
        dir.path(),
        &[path_dir.path()],
        &[("BOSS_WORKER_BIN_DIR", worker_bin.path())],
    );
    assert_eq!(
        decision["decision"], "block",
        "a pinned launcher must require checkleft even when TOML does not declare it: {decision}"
    );
    assert!(!decoy_marker.exists(), "PATH decoy ran despite a pinned launcher");
}

#[test]
fn push_guard_never_falls_back_from_failing_bundled_repobin_to_stale_path_repobin_shim() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new().unwrap();
    let bundle = TempDir::new().unwrap();
    let stale_home_bin = TempDir::new().unwrap();
    let bundled_argv = dir.path().join("bundled-argv.txt");
    let stale_argv = dir.path().join("stale-argv.txt");

    write_fake_repobin_failing(bundle.path(), &bundled_argv);
    write_fake_repobin_recording_argv(stale_home_bin.path(), &stale_argv);
    symlink("repobin", stale_home_bin.path().join("checkleft")).unwrap();

    let decision = run_push_guard_resolving_with_env(
        "jj git push -b boss/foo --allow-new",
        dir.path(),
        &[stale_home_bin.path()],
        &[("BOSS_BIN_DIR", bundle.path())],
    );
    assert_eq!(
        decision["decision"], "block",
        "failing bundled repobin must block rather than running stale ~/bin/checkleft -> repobin: {decision}"
    );
    assert!(
        !stale_argv.exists(),
        "stale ~/bin/checkleft -> repobin must never be executed"
    );
}

#[test]
fn push_guard_clears_inherited_bazel_run_directory_vars() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let other_checkout = TempDir::new().unwrap();
    let observed = dir.path().join("observed-bazel-vars.txt");
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let script_path = bin_dir.join("checkleft");
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\nprintf 'BWD=%s\\nBWSD=%s\\n' \"${{BUILD_WORKING_DIRECTORY:-}}\" \"${{BUILD_WORKSPACE_DIRECTORY:-}}\" > '{}'\nexit 0\n",
            observed.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let decision = run_push_guard_resolving_with_env(
        "jj git push -b boss/foo --allow-new",
        dir.path(),
        &[],
        &[
            ("BOSS_CHECKLEFT_BIN", script_path.as_path()),
            ("BUILD_WORKING_DIRECTORY", other_checkout.path()),
            ("BUILD_WORKSPACE_DIRECTORY", other_checkout.path()),
        ],
    );
    assert_eq!(decision["decision"], "approve", "unexpected block: {decision}");
    assert_eq!(
        std::fs::read_to_string(&observed).unwrap(),
        "BWD=\nBWSD=\n",
        "checkleft push guard must clear BUILD_WORKING_DIRECTORY and BUILD_WORKSPACE_DIRECTORY"
    );
}
