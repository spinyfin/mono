use std::path::PathBuf;

use tempfile::TempDir;

use super::support::ENV_MUTEX;
use crate::app::checkleft_gate::{
    SKIP_CHECKLEFT_GATE_ENV, SKIP_CHECKLEFT_GATE_VALUE, resolve_checkleft_bin, resolve_checkleft_bin_with_boss_dir,
    run_checkleft_gate, run_checkleft_gate_impl, run_checkleft_gate_with_mode, should_skip_checkleft_gate_from_env,
};
use crate::app::errors::CubeError;

/// Run a freshly written script through `/bin/sh`.
///
/// A parallel test's `fork` can inherit the write descriptor of a script this
/// process just created; Linux then fails `execve` of that file with ETXTBSY
/// and the gate fail-opens. `/bin/sh` reads the script instead of mapping it
/// as the executable image, so that race cannot skip the gate.
fn through_sh(resolved: Option<Vec<PathBuf>>) -> Option<Vec<PathBuf>> {
    resolved.map(|argv| {
        let mut cmd = vec![PathBuf::from("/bin/sh")];
        cmd.extend(argv);
        cmd
    })
}

/// Write an executable fake `checkleft` at `<root>/bin/checkleft` that
/// prints `stdout` and exits with `exit_code`.
pub(super) fn write_fake_checkleft(root: &std::path::Path, exit_code: i32, stdout: &str) {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = bin.join("checkleft");
    let stdout_escaped = stdout.replace('\'', "'\\''");
    let script = format!("#!/bin/sh\nprintf '%s\\n' '{stdout_escaped}'\nexit {exit_code}\n");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
}

/// Write an executable fake `checkleft` into `<root>/bin/checkleft` that
/// produces nothing on stdout and `stderr_msg` on stderr, then exits with
/// `exit_code`. Models a parser/internal crash where checkleft emits an
/// error to stderr without printing any findings to stdout.
fn write_fake_checkleft_stderr_only(root: &std::path::Path, exit_code: i32, stderr_msg: &str) {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = bin.join("checkleft");
    let script = format!("#!/bin/sh\necho '{stderr_msg}' >&2\nexit {exit_code}\n");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
}

/// Write an executable fake `checkleft` directly inside `dir` (not in a `bin/`
/// subdirectory) so it can be placed on PATH without being the `bin/checkleft`
/// repobin-artifact path.
fn write_fake_checkleft_to_dir(dir: &std::path::Path, exit_code: i32, stdout: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("checkleft");
    let stdout_escaped = stdout.replace('\'', "'\\''");
    let script = format!("#!/bin/sh\nprintf '%s\\n' '{stdout_escaped}'\nexit {exit_code}\n");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
}

/// Write an executable fake `repobin` under `bin_dir` that records the argv
/// it was called with (one arg per line, overwriting on each call) into
/// `argv_out`, then exits 0 with no output — modelling a clean
/// `repobin exec checkleft ...`. The gate's own resolution probes with
/// `--version` before dispatching the real `run`, so overwriting (rather
/// than appending) means `argv_out` always reflects the *last* call, i.e.
/// the real dispatch.
fn write_fake_repobin_recording_argv(bin_dir: &std::path::Path, argv_out: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin_dir).unwrap();
    let path = bin_dir.join("repobin");
    let script = format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n", argv_out.display());
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
}

/// Write an executable fake `repobin` under `bin_dir` that always exits
/// non-zero, modelling a broken bazel dispatch (e.g. an unrelated crate
/// failing to build) for every subcommand, including the `--version` probe.
fn write_fake_repobin_failing(bin_dir: &std::path::Path) {
    write_fake_repobin_exiting(bin_dir, 1, "repobin: bazel build failed");
}

/// Write an executable fake `repobin` that prints `stderr_msg` and exits
/// with `exit_code` for every subcommand, including the `--version` probe.
fn write_fake_repobin_exiting(bin_dir: &std::path::Path, exit_code: i32, stderr_msg: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin_dir).unwrap();
    let path = bin_dir.join("repobin");
    let script = format!("#!/bin/sh\necho '{stderr_msg}' >&2\nexit {exit_code}\n");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
}

/// RAII guard that saves CUBE_CHECKLEFT_BIN on construction and
/// restores it on drop. Always acquire `ENV_MUTEX` first.
pub(super) struct CheckleftEnvGuard {
    pub(super) orig_cube_bin: Option<std::ffi::OsString>,
}

impl CheckleftEnvGuard {
    // Sets CUBE_CHECKLEFT_BIN to a nonexistent path so resolve_checkleft_bin
    // returns None (gate is a no-op) without modifying PATH. Use in tests that
    // call ensure_pr / run_with_dependencies but don't want to test the gate
    // itself. Always hold ENV_MUTEX before calling this.
    pub(super) fn with_gate_disabled() -> Self {
        let orig_cube_bin = std::env::var_os("CUBE_CHECKLEFT_BIN");
        unsafe {
            std::env::set_var("CUBE_CHECKLEFT_BIN", "");
        }
        CheckleftEnvGuard { orig_cube_bin }
    }
}

impl Drop for CheckleftEnvGuard {
    fn drop(&mut self) {
        unsafe {
            // Restore CUBE_CHECKLEFT_BIN to its original state, including
            // removing it if it was absent before (e.g. after with_gate_disabled).
            match &self.orig_cube_bin {
                Some(v) => std::env::set_var("CUBE_CHECKLEFT_BIN", v),
                None => std::env::remove_var("CUBE_CHECKLEFT_BIN"),
            }
        }
    }
}

#[test]
fn checkleft_gate_is_skipped_when_no_checkleft_anywhere() {
    // When there is no bin/checkleft, no CUBE_CHECKLEFT_BIN, and no
    // checkleft on PATH, the gate must emit a warning and proceed fail-open.
    let dir = TempDir::new().unwrap();
    assert!(
        run_checkleft_gate_impl(
            dir.path(),
            resolve_checkleft_bin_with_boss_dir(dir.path(), None, None, Some("".into())),
            None
        )
        .is_ok(),
        "gate must be a no-op when no checkleft binary is present anywhere",
    );
}

#[test]
fn checkleft_gate_proceeds_when_checkleft_clean() {
    let dir = TempDir::new().unwrap();
    write_fake_checkleft(dir.path(), 0, "checks: no findings");
    let checkleft = through_sh(Some(vec![dir.path().join("bin").join("checkleft")]));
    assert!(
        run_checkleft_gate_impl(dir.path(), checkleft, None).is_ok(),
        "gate must proceed when checkleft exits 0",
    );
}

#[test]
fn checkleft_gate_refuses_with_findings_when_checkleft_fails() {
    let dir = TempDir::new().unwrap();
    write_fake_checkleft(dir.path(), 1, "error[rustfmt]: file needs formatting");
    let checkleft = through_sh(Some(vec![dir.path().join("bin").join("checkleft")]));
    let err = run_checkleft_gate_impl(dir.path(), checkleft, None)
        .expect_err("gate must refuse when checkleft exits non-zero");
    let CubeError::InvalidArgument(msg) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(msg.contains("error[rustfmt]"), "refusal must echo the findings: {msg}");
    assert!(msg.contains("BYPASS_"), "refusal must include bypass guidance: {msg}");
}

#[test]
fn checkleft_gate_uses_path_fallback_and_blocks_on_errors() {
    // Regression test: when bin/checkleft is absent and CUBE_CHECKLEFT_BIN is
    // not set, the gate must find checkleft on PATH and block when that binary
    // reports errors. This covers the cube workspace case where repobin-install
    // has not run but checkleft is globally available (e.g. via ~/bin).
    let workspace = TempDir::new().unwrap();
    let path_dir = TempDir::new().unwrap();
    write_fake_checkleft_to_dir(path_dir.path(), 1, "error[rustfmt]: file needs formatting");

    let resolved = resolve_checkleft_bin_with_boss_dir(
        workspace.path(),
        None,
        None,
        Some(path_dir.path().as_os_str().to_owned()),
    );

    assert_eq!(
        resolved,
        Some(vec![path_dir.path().join("checkleft")]),
        "PATH fallback must resolve the fake checkleft from the prepended dir",
    );

    // Gate execution is independent of PATH; inject the resolved binary
    // through `/bin/sh` so a parallel fork cannot ETXTBSY-skip the gate.
    let err = run_checkleft_gate_impl(workspace.path(), through_sh(resolved), None)
        .expect_err("gate must block when PATH checkleft reports errors");
    let CubeError::InvalidArgument(msg) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(
        msg.contains("error[rustfmt]"),
        "refusal must echo the PATH-checkleft findings: {msg}",
    );
}

#[test]
fn checkleft_gate_reports_internal_error_when_only_stderr() {
    // When checkleft exits non-zero with nothing on stdout but an error on
    // stderr (a parser/internal crash), the gate must use the "internal
    // error" message rather than "found errors that must be fixed". This
    // prevents users from thinking they have policy violations to fix.
    let dir = TempDir::new().unwrap();
    write_fake_checkleft_stderr_only(dir.path(), 1, "error: unsupported jj diff summary line: X some/file.rs");
    let checkleft = through_sh(Some(vec![dir.path().join("bin").join("checkleft")]));
    let err = run_checkleft_gate_impl(dir.path(), checkleft, None)
        .expect_err("gate must block when checkleft exits non-zero");
    let CubeError::InvalidArgument(msg) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(
        msg.contains("internal error"),
        "message must say 'internal error', not 'errors that must be fixed': {msg}",
    );
    assert!(
        !msg.contains("BYPASS_"),
        "internal error message must NOT include bypass guidance: {msg}",
    );
    assert!(
        msg.contains("unsupported jj diff summary line"),
        "message must include the stderr detail: {msg}",
    );
}

/// Write an executable fake `checkleft` that echoes `CHECKS_PR_DESCRIPTION`
/// (or "UNSET" when absent) to stdout, then exits 1 so the value shows up in
/// the gate's refusal message.
fn write_fake_checkleft_env_echo(root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = bin.join("checkleft");
    let script = "#!/bin/sh\nprintf 'CHECKS_PR_DESCRIPTION=%s\\n' \"${CHECKS_PR_DESCRIPTION-UNSET}\"\nexit 1\n";
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
}

#[test]
fn checkleft_gate_exports_pr_description_to_checkleft_subprocess() {
    // The bug this closes: `cube pr create` runs the gate before the PR
    // exists, so checkleft's own env/branch-lookup resolution can't find a
    // description on its own. The gate must hand it the exact body cube is
    // about to submit via CHECKS_PR_DESCRIPTION — checkleft already honours
    // that env var at its highest precedence.
    let dir = TempDir::new().unwrap();
    write_fake_checkleft_env_echo(dir.path());
    let checkleft = through_sh(Some(vec![dir.path().join("bin").join("checkleft")]));
    let err = run_checkleft_gate_impl(dir.path(), checkleft, Some("PR body mentioning T1234"))
        .expect_err("fake checkleft always exits 1");
    let CubeError::InvalidArgument(msg) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(
        msg.contains("CHECKS_PR_DESCRIPTION=PR body mentioning T1234"),
        "checkleft subprocess must see the resolved PR body via CHECKS_PR_DESCRIPTION: {msg}",
    );
}

#[test]
fn checkleft_gate_leaves_pr_description_unset_when_none() {
    // Callers with no PR body to check (cube pr update / pr push) must not
    // fabricate one — checkleft falls through to its own branch/PR-number
    // resolution in that case. Deliberately set an ambient
    // CHECKS_PR_DESCRIPTION in cube's own process env first: `None` must
    // actively clear it for the subprocess, not merely skip setting it —
    // otherwise the subprocess would inherit this stale ambient value.
    let _lock = ENV_MUTEX.lock().unwrap();
    let prior = std::env::var("CHECKS_PR_DESCRIPTION").ok();
    // SAFETY: ENV_MUTEX is held for the duration of this mutation and its
    // restoration below, serializing this against every other test that
    // touches process env.
    unsafe {
        std::env::set_var("CHECKS_PR_DESCRIPTION", "stale ambient value that must not leak");
    }

    let dir = TempDir::new().unwrap();
    write_fake_checkleft_env_echo(dir.path());
    let checkleft = through_sh(Some(vec![dir.path().join("bin").join("checkleft")]));
    let result = run_checkleft_gate_impl(dir.path(), checkleft, None);

    // SAFETY: see above.
    unsafe {
        match prior {
            Some(v) => std::env::set_var("CHECKS_PR_DESCRIPTION", v),
            None => std::env::remove_var("CHECKS_PR_DESCRIPTION"),
        }
    }

    let err = result.expect_err("fake checkleft always exits 1");
    let CubeError::InvalidArgument(msg) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(
        msg.contains("CHECKS_PR_DESCRIPTION=UNSET"),
        "gate must clear an ambient CHECKS_PR_DESCRIPTION when no PR body was given, not \
         inherit it: {msg}",
    );
}

#[test]
fn checkleft_gate_prefers_repobin_exec_when_repobin_is_installed() {
    // <cwd>/bin/repobin must be preferred over a direct bin/checkleft or PATH
    // checkleft lookup, mirroring the Claude Code PreToolUse push-guard's
    // resolution order. This is the fix for rung-0 ladder pushes, which go
    // through this gate (cube workspace push), never the PreToolUse hook.
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let argv_out = dir.path().join("argv.txt");
    write_fake_repobin_recording_argv(&bin_dir, &argv_out);
    // Also plant a bin/checkleft that would report clean findings, to prove
    // it is never reached while a working repobin is present.
    write_fake_checkleft(
        dir.path(),
        0,
        "checks: no findings (from bin/checkleft, must not be used)",
    );

    let resolved = resolve_checkleft_bin_with_boss_dir(dir.path(), None, None, Some("".into()));
    assert_eq!(
        resolved,
        Some(vec![bin_dir.join("repobin"), "exec".into(), "checkleft".into()]),
        "must resolve to `repobin exec checkleft` when a working repobin is installed",
    );

    let result = run_checkleft_gate_impl(dir.path(), through_sh(resolved), None);
    assert!(
        result.is_ok(),
        "a clean repobin-dispatched checkleft must allow the push: {result:?}"
    );

    let argv = std::fs::read_to_string(&argv_out).expect("fake repobin must have recorded its argv");
    assert_eq!(
        argv.lines().collect::<Vec<_>>(),
        vec!["exec", "checkleft", "run"],
        "gate must dispatch via `repobin exec checkleft run`: {argv:?}"
    );
}

#[test]
fn checkleft_gate_falls_back_when_repobin_dispatch_probe_fails() {
    // A repobin whose underlying bazel dispatch is broken must not hard-block
    // every push as a checkleft "internal error" with no BYPASS_ escape --
    // the gate must probe the dispatch first and fall back to the legacy
    // <cwd>/bin/checkleft resolution when the probe fails.
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    write_fake_repobin_failing(&bin_dir);
    write_fake_checkleft(dir.path(), 1, "error[rustfmt]: file needs formatting");

    let resolved = resolve_checkleft_bin_with_boss_dir(dir.path(), None, None, Some("".into()));
    assert_eq!(
        resolved,
        Some(vec![bin_dir.join("checkleft")]),
        "must fall back to <cwd>/bin/checkleft when the repobin dispatch probe fails",
    );

    let err = run_checkleft_gate_impl(dir.path(), through_sh(resolved), None)
        .expect_err("gate must block using the fallback checkleft's findings");
    let CubeError::InvalidArgument(msg) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(
        msg.contains("error[rustfmt]"),
        "block reason must come from the fallback checkleft, not a repobin dispatch error: {msg}",
    );
}

#[test]
fn checkleft_gate_finds_repobin_on_path_when_no_bin_dir_exists() {
    // The realistic cube-workspace case: nothing installs a <cwd>/bin
    // directory, so repobin must still be found via a plain PATH search.
    let workspace = TempDir::new().unwrap();
    let path_dir = TempDir::new().unwrap();
    let argv_out = workspace.path().join("argv.txt");
    write_fake_repobin_recording_argv(path_dir.path(), &argv_out);

    let resolved = resolve_checkleft_bin_with_boss_dir(
        workspace.path(),
        None,
        None,
        Some(path_dir.path().as_os_str().to_owned()),
    );

    assert_eq!(
        resolved,
        Some(vec![path_dir.path().join("repobin"), "exec".into(), "checkleft".into()]),
        "must resolve repobin found only on PATH, not just <cwd>/bin/repobin",
    );
}

#[test]
fn checkleft_gate_env_override_wins_over_a_present_repobin() {
    // CUBE_CHECKLEFT_BIN must beat repobin even when a repobin binary is
    // installed at <cwd>/bin/repobin -- the override must not be silently
    // shadowed by the repobin-preferred resolution step.
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let argv_out = dir.path().join("argv.txt");
    write_fake_repobin_recording_argv(&bin_dir, &argv_out);
    let override_checkleft = dir.path().join("override-checkleft");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&override_checkleft, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&override_checkleft).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&override_checkleft, perms).unwrap();
    }

    let resolved = {
        let _lock = ENV_MUTEX.lock().unwrap();
        let orig = std::env::var_os("CUBE_CHECKLEFT_BIN");
        unsafe {
            std::env::set_var("CUBE_CHECKLEFT_BIN", &override_checkleft);
        }
        let resolved = resolve_checkleft_bin(dir.path());
        unsafe {
            match &orig {
                Some(v) => std::env::set_var("CUBE_CHECKLEFT_BIN", v),
                None => std::env::remove_var("CUBE_CHECKLEFT_BIN"),
            }
        }
        resolved
    };

    assert_eq!(
        resolved,
        Some(vec![override_checkleft]),
        "CUBE_CHECKLEFT_BIN override must win over a present repobin",
    );
    assert!(
        !argv_out.exists(),
        "repobin must never be invoked once CUBE_CHECKLEFT_BIN is set",
    );
}

#[test]
fn checkleft_gate_enforced_by_default_and_fails_closed_on_invalid_skip_mode() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    // Absent, empty, truthy-looking, case-mismatched, padded, and non-UTF-8
    // values must all fail closed (never skip the gate).
    assert!(!should_skip_checkleft_gate_from_env(None));
    for bogus in [
        "",
        "0",
        "1",
        "true",
        "yes",
        "skip",
        "CI_AS_CHECKLEFT",
        "ci_as_checkleft ",
        " ci_as_checkleft",
    ] {
        assert!(
            !should_skip_checkleft_gate_from_env(Some(OsStr::new(bogus))),
            "bogus value {bogus:?} must fail closed",
        );
    }
    let non_utf8 = OsStr::from_bytes(b"ci_as_checkleft\xff");
    assert!(
        !should_skip_checkleft_gate_from_env(Some(non_utf8)),
        "non-UTF-8 value must fail closed",
    );
    assert!(should_skip_checkleft_gate_from_env(Some(OsStr::new(
        SKIP_CHECKLEFT_GATE_VALUE
    ))));

    // Verify end-to-end enforcement when mode is absent or bogus.
    let dir = TempDir::new().unwrap();
    write_fake_checkleft(dir.path(), 1, "error[lint]: must block");
    let checkleft = through_sh(Some(vec![dir.path().join("bin").join("checkleft")]));

    for mode in [None, Some(OsStr::new("")), Some(OsStr::new("1")), Some(non_utf8)] {
        let err = run_checkleft_gate_with_mode(dir.path(), mode, None, |_| checkleft.clone())
            .expect_err("gate must fail closed and block when treatment mode is absent or invalid");
        let CubeError::InvalidArgument(msg) = err else {
            panic!("expected InvalidArgument, got {err:?}");
        };
        assert!(msg.contains("error[lint]"), "expected checkleft findings: {msg}");
    }
}

#[test]
fn checkleft_gate_skipped_only_with_exact_treatment_mode_without_resolving_binary() {
    use std::ffi::OsStr;

    let dir = TempDir::new().unwrap();
    let result = run_checkleft_gate_with_mode(dir.path(), Some(OsStr::new(SKIP_CHECKLEFT_GATE_VALUE)), None, |_| {
        panic!("skipping the gate must not probe or resolve a checkleft binary")
    });
    assert!(
        result.is_ok(),
        "gate must skip cleanly when exact treatment mode is passed: {result:?}",
    );
}

#[test]
fn checkleft_gate_reads_process_env_var_fail_closed() {
    let dir = TempDir::new().unwrap();
    write_fake_checkleft(dir.path(), 1, "error[lint]: blocked from env");
    let checkleft_bin = dir.path().join("bin").join("checkleft");

    let _lock = ENV_MUTEX.lock().unwrap();
    let orig_bin = std::env::var_os("CUBE_CHECKLEFT_BIN");
    let orig_skip = std::env::var_os(SKIP_CHECKLEFT_GATE_ENV);

    unsafe {
        std::env::set_var("CUBE_CHECKLEFT_BIN", &checkleft_bin);
        std::env::remove_var(SKIP_CHECKLEFT_GATE_ENV);
    }
    let default_res = run_checkleft_gate(dir.path(), None);

    unsafe {
        std::env::set_var(SKIP_CHECKLEFT_GATE_ENV, "1");
    }
    let bogus_res = run_checkleft_gate(dir.path(), None);

    unsafe {
        std::env::set_var(SKIP_CHECKLEFT_GATE_ENV, SKIP_CHECKLEFT_GATE_VALUE);
    }
    let treated_res = run_checkleft_gate(dir.path(), None);

    unsafe {
        match &orig_bin {
            Some(v) => std::env::set_var("CUBE_CHECKLEFT_BIN", v),
            None => std::env::remove_var("CUBE_CHECKLEFT_BIN"),
        }
        match &orig_skip {
            Some(v) => std::env::set_var(SKIP_CHECKLEFT_GATE_ENV, v),
            None => std::env::remove_var(SKIP_CHECKLEFT_GATE_ENV),
        }
    }

    assert!(default_res.is_err(), "unset env var must enforce gate");
    assert!(bogus_res.is_err(), "invalid env var must fail closed and enforce gate");
    assert!(
        treated_res.is_ok(),
        "exact treatment env var must skip gate: {treated_res:?}",
    );
}

#[test]
fn checkleft_gate_prefers_bundled_boss_repobin_and_never_falls_back_to_stale_path_repobin_shim() {
    use std::os::unix::fs::symlink;

    let workspace = TempDir::new().unwrap();
    let bundle_dir = TempDir::new().unwrap();
    let stale_home_bin = TempDir::new().unwrap();
    let bundled_argv = workspace.path().join("bundled-argv.txt");
    let stale_marker = workspace.path().join("stale-ran.txt");

    write_fake_repobin_recording_argv(bundle_dir.path(), &bundled_argv);
    write_fake_repobin_recording_argv(stale_home_bin.path(), &stale_marker);
    symlink("repobin", stale_home_bin.path().join("checkleft")).unwrap();

    // Even when `stale_home_bin` comes FIRST on PATH, `BOSS_BIN_DIR` wins.
    let resolved = resolve_checkleft_bin_with_boss_dir(
        workspace.path(),
        None,
        Some(bundle_dir.path()),
        Some(stale_home_bin.path().as_os_str().to_owned()),
    );
    assert_eq!(
        resolved,
        Some(vec![
            bundle_dir.path().join("repobin"),
            "exec".into(),
            "checkleft".into()
        ]),
        "BOSS_BIN_DIR/repobin must win over ~/bin/repobin on PATH"
    );
    assert!(!stale_marker.exists(), "stale ~/bin/repobin must never be probed");

    // When bundled repobin fails its build/materialization probe (exit 1), the
    // gate must NOT fall back to `~/bin/checkleft -> repobin`; it must keep the
    // bundled repobin so `run` surfaces the real failure instead of running an
    // outdated `~/bin/repobin`.
    write_fake_repobin_failing(bundle_dir.path());
    let resolved_on_failure = resolve_checkleft_bin_with_boss_dir(
        workspace.path(),
        None,
        Some(bundle_dir.path()),
        Some(stale_home_bin.path().as_os_str().to_owned()),
    );
    assert_eq!(
        resolved_on_failure,
        Some(vec![
            bundle_dir.path().join("repobin"),
            "exec".into(),
            "checkleft".into()
        ]),
        "must keep authoritative repobin on build failure instead of falling back to ~/bin/checkleft -> repobin"
    );
    assert!(
        !stale_marker.exists(),
        "stale ~/bin/checkleft -> repobin must never run"
    );
}

#[test]
fn checkleft_gate_blocks_when_repobin_exits_2_on_a_config_error() {
    use std::os::unix::fs::symlink;

    let workspace = TempDir::new().unwrap();
    let bundle_dir = TempDir::new().unwrap();
    let stale_home_bin = TempDir::new().unwrap();
    write_fake_repobin_exiting(bundle_dir.path(), 2, "failed to parse defaults file: invalid yaml");
    write_fake_repobin_recording_argv(stale_home_bin.path(), &workspace.path().join("stale-ran.txt"));
    symlink("repobin", stale_home_bin.path().join("checkleft")).unwrap();

    let resolved = resolve_checkleft_bin_with_boss_dir(
        workspace.path(),
        None,
        Some(bundle_dir.path()),
        Some(stale_home_bin.path().as_os_str().to_owned()),
    );
    assert_eq!(
        resolved,
        Some(vec![
            bundle_dir.path().join("repobin"),
            "exec".into(),
            "checkleft".into()
        ]),
        "a parse/pin error (exit 2) must keep the authoritative repobin, not skip as not-configured"
    );

    let err = run_checkleft_gate_impl(workspace.path(), through_sh(resolved), None)
        .expect_err("push must block on a repobin config-parse error");
    let CubeError::InvalidArgument(msg) = err else {
        panic!("expected InvalidArgument, got {err:?}");
    };
    assert!(
        msg.contains("failed to parse defaults file"),
        "block reason must surface the parse error, not skip the gate: {msg}"
    );
}

#[test]
fn checkleft_gate_skips_path_multiplexer_when_repobin_is_genuinely_unconfigured() {
    use std::os::unix::fs::symlink;

    let workspace = TempDir::new().unwrap();
    let bundle_dir = TempDir::new().unwrap();
    let stale_home_bin = TempDir::new().unwrap();
    write_fake_repobin_exiting(bundle_dir.path(), 3, "tool `checkleft` is not configured");
    write_fake_repobin_recording_argv(stale_home_bin.path(), &workspace.path().join("stale-ran.txt"));
    symlink("repobin", stale_home_bin.path().join("checkleft")).unwrap();

    let resolved = resolve_checkleft_bin_with_boss_dir(
        workspace.path(),
        None,
        Some(bundle_dir.path()),
        Some(stale_home_bin.path().as_os_str().to_owned()),
    );
    assert_eq!(
        resolved, None,
        "exit 3 (not configured) with a PATH multiplexer must skip, not run the stale shim"
    );
}

#[test]
fn checkleft_gate_prefers_boss_bin_dir_repobin_over_workspace_bin_repobin() {
    let workspace = TempDir::new().unwrap();
    let bundle_dir = TempDir::new().unwrap();
    let workspace_bin = workspace.path().join("bin");
    let bundled_argv = workspace.path().join("bundled-argv.txt");
    let workspace_argv = workspace.path().join("workspace-argv.txt");
    write_fake_repobin_recording_argv(bundle_dir.path(), &bundled_argv);
    write_fake_repobin_recording_argv(&workspace_bin, &workspace_argv);

    let resolved =
        resolve_checkleft_bin_with_boss_dir(workspace.path(), None, Some(bundle_dir.path()), Some("".into()));
    assert_eq!(
        resolved,
        Some(vec![
            bundle_dir.path().join("repobin"),
            "exec".into(),
            "checkleft".into()
        ]),
        "$BOSS_BIN_DIR/repobin must win over <cwd>/bin/repobin"
    );
    assert!(
        !workspace_argv.exists(),
        "<cwd>/bin/repobin must not be probed when $BOSS_BIN_DIR/repobin exists"
    );
}

#[test]
fn checkleft_gate_clears_inherited_bazel_run_directory_vars() {
    use std::os::unix::fs::PermissionsExt;

    let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let workspace = TempDir::new().unwrap();
    let other_checkout = TempDir::new().unwrap();
    let observed = workspace.path().join("bazel-vars.txt");
    let bin_dir = workspace.path().join("bin");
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
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();

    let prev_bwd = std::env::var_os("BUILD_WORKING_DIRECTORY");
    let prev_bwsd = std::env::var_os("BUILD_WORKSPACE_DIRECTORY");
    unsafe {
        std::env::set_var("BUILD_WORKING_DIRECTORY", other_checkout.path());
        std::env::set_var("BUILD_WORKSPACE_DIRECTORY", other_checkout.path());
    }
    let result = run_checkleft_gate_impl(workspace.path(), through_sh(Some(vec![script_path])), None);
    unsafe {
        match prev_bwd {
            Some(v) => std::env::set_var("BUILD_WORKING_DIRECTORY", v),
            None => std::env::remove_var("BUILD_WORKING_DIRECTORY"),
        }
        match prev_bwsd {
            Some(v) => std::env::set_var("BUILD_WORKSPACE_DIRECTORY", v),
            None => std::env::remove_var("BUILD_WORKSPACE_DIRECTORY"),
        }
    }
    result.expect("gate must pass");
    assert_eq!(
        std::fs::read_to_string(&observed).unwrap(),
        "BWD=\nBWSD=\n",
        "checkleft push-gate must clear BUILD_WORKING_DIRECTORY and BUILD_WORKSPACE_DIRECTORY"
    );
}
