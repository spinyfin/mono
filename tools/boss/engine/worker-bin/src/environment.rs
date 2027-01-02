//! Worker-owned repository tools and shell environment, applied after pane startup.
//!
//! The initial login shell discovers host tools. Only the worker-owned prefix
//! has priority in tool shells; project toolchains can still precede host tools.
//! A DEBUG trap repeats the restore before later commands, so a driver that
//! sources an `export PATH=...` snapshot after startup (Claude Code's Bash tool)
//! cannot demote the launcher directory.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::{sh_quote, write_launcher};

const REPOBIN_CONFIG_NAME: &str = "REPOBIN.toml";

/// Restore snippet shared by bash-env and .zshenv. Drivers may add private
/// helper directories after spawn (e.g. Codex's arg0 directory); those stay
/// reachable behind the worker-owned tools.
const PATH_RESTORE: &str = "case \"$PATH\" in\n\
    \"$BOSS_WORKER_TOOL_PATH\"|\"$BOSS_WORKER_TOOL_PATH\":*) ;;\n\
    *) export PATH=\"$BOSS_WORKER_TOOL_PATH:$PATH\" ;;\n\
    esac\n";

/// Bash DEBUG fires before each simple command. zsh fires per sublist, so
/// use its after-command mode to restore PATH immediately after a snapshot
/// assignment, before returning from `source snapshot && tool`.
/// Single-quoted so `$PATH` expands when the trap fires, not when it is set.
const PATH_DEBUG_TRAP: &str = "trap 'case \"$PATH\" in\n\
    \"$BOSS_WORKER_TOOL_PATH\"|\"$BOSS_WORKER_TOOL_PATH\":*) ;;\n\
    *) export PATH=\"$BOSS_WORKER_TOOL_PATH:$PATH\" ;;\n\
    esac' DEBUG\n";

/// Install a repository tool using the engine's repobin dispatcher. Unlike the
/// Boss CLIs, repository tools must track the leased checkout, not the engine
/// release. repobin already implements config discovery, Bazel builds and caching.
/// Missing dispatchers fail closed instead of falling through to a host binary.
pub fn write_repo_tool_launcher(dir: &Path, name: &str, repobin: Option<&Path>) -> io::Result<PathBuf> {
    validate_repo_tool_name(name)?;
    let script = match repobin {
        Some(binary) => format!(
            "#!/bin/sh\nexec {} exec {} \"$@\"\n",
            sh_quote(&binary.to_string_lossy()),
            sh_quote(name),
        ),
        None => format!(
            "#!/bin/sh\nprintf '%s\\n' {} >&2\nexit 127\n",
            sh_quote(&format!(
                "{name}: engine-owned repobin unavailable; refusing a host PATH fallback"
            )),
        ),
    };
    write_launcher(dir, name, &script)
}

/// Drop a previously written repository-tool launcher. Missing files are fine:
/// a workspace that never declared the tool must not fail spawn.
pub fn remove_repo_tool_launcher(dir: &Path, name: &str) -> io::Result<()> {
    validate_repo_tool_name(name)?;
    match std::fs::remove_file(dir.join(name)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Write `checkleft` only when the workspace root's `REPOBIN.toml` declares it
/// as a tool or pin. Otherwise remove a leftover launcher so host lookup
/// remains available in repos that have no checkleft entry (or no config).
pub fn sync_checkleft_launcher(dir: &Path, workspace: &Path, repobin: Option<&Path>) -> io::Result<()> {
    if workspace_declares_repo_tool(workspace, "checkleft") {
        write_repo_tool_launcher(dir, "checkleft", repobin).map(|_| ())
    } else {
        remove_repo_tool_launcher(dir, "checkleft")
    }
}

/// For a workspace whose `REPOBIN.toml` does NOT declare `checkleft`, write a
/// default-mode `checkleft` launcher into `<dir>.defaults` when the engine has
/// a bundled `repobin` and the host user environment resolves `checkleft` to a
/// `repobin` default-mode shim (e.g. `~/bin/checkleft -> repobin` beside
/// `~/bin/repobin.yaml`).
///
/// Keeping this out of `dir` (`$BOSS_WORKER_BIN_DIR`) preserves the invariant
/// that `$BOSS_WORKER_BIN_DIR/checkleft` and `CHECKLEFT_BIN` exist iff
/// `REPOBIN.toml` declares `checkleft`, while ensuring bare `checkleft` in
/// other repositories dispatches through the engine-bundled `repobin` instead
/// of a stale `~/bin/repobin` binary.
pub fn sync_default_checkleft_launcher(
    dir: &Path,
    workspace: &Path,
    repobin: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    home_dir: Option<&Path>,
) -> io::Result<()> {
    let defaults_dir = defaults_bin_dir(dir);
    if !workspace_declares_repo_tool(workspace, "checkleft")
        && let Some(repobin_bin) = repobin
        && host_has_repobin_default_shim(repobin_bin, "checkleft", path_var, home_dir)
    {
        write_repo_tool_launcher(&defaults_dir, "checkleft", Some(repobin_bin)).map(|_| ())
    } else {
        remove_repo_tool_launcher(&defaults_dir, "checkleft")?;
        let _ = std::fs::remove_dir(&defaults_dir);
        Ok(())
    }
}

/// Ask `repobin-defaults` which `repobin.yaml` the bundled `repobin` would
/// actually load, and verify that it configures `name` (and, when loaded from
/// a peer install directory, that `name` is a repobin multiplexer shim there).
/// Sharing discovery with `repobin` prevents worker-bin from writing a
/// `.defaults/<name>` launcher for a later directory when an earlier PATH
/// directory's `repobin.yaml` shadows it without configuring `name`.
fn host_has_repobin_default_shim(
    repobin_bin: &Path,
    name: &str,
    path_var: Option<&std::ffi::OsStr>,
    home_dir: Option<&Path>,
) -> bool {
    let Ok(Some(loaded)) = repobin_defaults::load_defaults_for_exe_or_env(repobin_bin, path_var, home_dir) else {
        return false;
    };
    if !loaded.config.tools.contains_key(name) {
        return false;
    }
    match loaded.peer_dir {
        Some(peer_dir) => {
            let candidate = peer_dir.join(name);
            candidate.is_file() && crate::is_build_from_source_shim(&candidate)
        }
        None => true,
    }
}

/// Refresh a stale host-installed `repobin` (e.g. `~/bin/repobin` beside
/// `~/bin/repobin.yaml`) from the Boss-bundled `repobin` binary so non-Boss
/// shells also run the current build.
///
/// Safety invariants:
/// - Only touches the peer install directory selected by
///   `repobin_defaults::load_defaults_for_exe_or_env`.
/// - Only replaces a regular file (never overwrites or replaces a symlink,
///   which may point at a developer checkout or `repobin-shim.sh`).
/// - Equal bytes are left alone. Different bytes replace the peer only when
///   its mtime is strictly older than the bundle's, so a newer local regular-file
///   build is never downgraded. Unreadable mtimes are not eligible for refresh.
/// - The copy preserves the bundled binary's mtime so later releases can
///   refresh it using build time rather than install time.
/// - Uses copy-to-temp + `rename` in the peer directory so concurrent readers
///   never observe a truncated binary.
pub fn refresh_stale_host_repobin(
    bundled_repobin: &Path,
    path_var: Option<&std::ffi::OsStr>,
    home_dir: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    let Ok(Some(loaded)) = repobin_defaults::load_defaults_for_exe_or_env(bundled_repobin, path_var, home_dir) else {
        return Ok(None);
    };
    let Some(peer_dir) = loaded.peer_dir else {
        return Ok(None);
    };
    let peer = peer_dir.join("repobin");
    let peer_symlink_meta = match std::fs::symlink_metadata(&peer) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !peer_symlink_meta.file_type().is_file() {
        return Ok(None);
    }
    let bundled_canon = std::fs::canonicalize(bundled_repobin)?;
    let peer_canon = std::fs::canonicalize(&peer)?;
    if bundled_canon == peer_canon {
        return Ok(None);
    }
    let bundled_meta = std::fs::metadata(&bundled_canon)?;
    if !bundled_meta.is_file() {
        return Ok(None);
    }
    if files_have_identical_contents(&peer_canon, &bundled_canon)? {
        return Ok(None);
    }

    let (Ok(peer_mtime), Ok(bundled_mtime)) = (peer_symlink_meta.modified(), bundled_meta.modified()) else {
        return Ok(None);
    };
    if peer_mtime >= bundled_mtime {
        return Ok(None);
    }

    let tmp_path = peer_dir.join(format!(".repobin.boss-refresh.{}", std::process::id()));
    std::fs::copy(&bundled_canon, &tmp_path)?;
    let copy_result = (|| {
        std::fs::set_permissions(&tmp_path, bundled_meta.permissions())?;
        std::fs::File::options()
            .write(true)
            .open(&tmp_path)?
            .set_modified(bundled_mtime)?;
        std::fs::rename(&tmp_path, &peer)?;
        Ok(())
    })();
    if let Err(err) = copy_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(Some(peer))
}

fn files_have_identical_contents(left: &Path, right: &Path) -> io::Result<bool> {
    let mut left_file = std::fs::File::open(left)?;
    let mut right_file = std::fs::File::open(right)?;
    if left_file.metadata()?.len() != right_file.metadata()?.len() {
        return Ok(false);
    }
    let mut left_buf = [0u8; 8192];
    let mut right_buf = [0u8; 8192];
    loop {
        let n = left_file.read(&mut left_buf)?;
        let m = right_file.read(&mut right_buf)?;
        if n != m || left_buf[..n] != right_buf[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

/// True when `<workspace>/REPOBIN.toml` declares `name` under `[tools]` or
/// `[pins]`. The search is the workspace root only: cube leases a checkout
/// root, and walking ancestors would pick up an unrelated config from a
/// Bazel execroot during tests.
pub fn workspace_declares_repo_tool(workspace: &Path, name: &str) -> bool {
    let path = workspace.join(REPOBIN_CONFIG_NAME);
    std::fs::read_to_string(path)
        .ok()
        .is_some_and(|text| toml_declares_tool(&text, name))
}

fn validate_repo_tool_name(name: &str) -> io::Result<()> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid repository tool name",
        ));
    }
    Ok(())
}

fn toml_declares_tool(text: &str, name: &str) -> bool {
    if validate_repo_tool_name(name).is_err() {
        return false;
    }
    #[derive(serde::Deserialize)]
    struct ToolDeclarations {
        #[serde(default)]
        tools: std::collections::BTreeMap<String, toml::Value>,
        #[serde(default)]
        pins: std::collections::BTreeMap<String, toml::Value>,
    }
    toml::from_str::<ToolDeclarations>(text)
        .is_ok_and(|config| config.tools.contains_key(name) || config.pins.contains_key(name))
}

/// Materialize shell startup files next to (not inside) the executable directory.
/// Bash reads BASH_ENV for noninteractive commands, including `bash -lc`;
/// zsh reads .zshenv even for noninteractive commands. Disabling further zsh
/// startup files prevents path_helper and user profiles from undoing the seal.
/// The DEBUG trap repeats the PATH restore after a later snapshot `export PATH`.
pub fn write_shell_environment(bin_dir: &Path) -> io::Result<PathBuf> {
    write_shell_environment_with_options(bin_dir, true)
}

/// Like [`write_shell_environment`], controlled by whether nested shells
/// suppress repeated Python registration and write a shell-only ownership stamp
/// (`worker_shell_single_registration`).
pub fn write_shell_environment_with_options(bin_dir: &Path, single_registration: bool) -> io::Result<PathBuf> {
    let dir = environment_dir(bin_dir);
    std::fs::create_dir_all(&dir)?;
    let registration = if single_registration {
        let shell_stamp = r#"{ [ -z "${BOSS_RUN_ID:-}" ] || printf 'BOSS_RUN_ID=%s\n' "$BOSS_RUN_ID"; [ -z "${BOSS_SPAWN_TOKEN:-}" ] || printf 'BOSS_SPAWN_TOKEN=%s\n' "$BOSS_SPAWN_TOKEN"; } 2>/dev/null > "${BOSS_PROCESS_ROOT:-${TEST_TMPDIR:-/tmp}/boss-worker-processes-${EUID}}/$$.shell" || :; "#;
        format!(
            "if [ -n \"${{BOSS_RUN_ID:-}}${{BOSS_SPAWN_TOKEN:-}}\" ]; then \
               if [ -z \"${{BOSS_WORKER_PROCESS_REGISTERED:-}}\" ]; then \
                 export BOSS_WORKER_PROCESS_REGISTERED=1; \
                 python3 -c {} --register \"$$\" || echo \"boss: worker process registration failed; continuing unregistered\" >&2; \
               else {shell_stamp} fi; \
             fi\n",
            sh_quote(boss_worker_processes::SCRIPT),
            shell_stamp = shell_stamp,
        )
    } else {
        format!(
            "if [ -n \"${{BOSS_RUN_ID:-}}${{BOSS_SPAWN_TOKEN:-}}\" ]; then \
               python3 -c {} --register \"$$\" || echo \"boss: worker process registration failed; continuing unregistered\" >&2; \
             fi\n",
            sh_quote(boss_worker_processes::SCRIPT),
        )
    };
    write_launcher(
        &dir,
        "bash-env",
        &format!("{PATH_RESTORE}{registration}{PATH_DEBUG_TRAP}"),
    )?;
    write_launcher(
        &dir,
        ".zshenv",
        &format!("{PATH_RESTORE}{registration}unsetopt RCS GLOBAL_RCS DEBUG_BEFORE_CMD\n{PATH_DEBUG_TRAP}"),
    )?;
    Ok(dir)
}

/// Seal only the worker launcher and optional bundle directories for every driver.
/// Host PATH entries remain behind project toolchain prepends.
/// Existing driver auth/environment directives must be applied before this seal.
///
/// Always prepends `$BOSS_WORKER_TOOL_PATH` onto `PATH` in this clause. The
/// clause is eval'd in the launch shell before BASH_ENV / .zshenv run, so
/// children that are not bash/zsh (and the first command of the launch
/// script itself) see the sealed PATH without waiting for PATH_RESTORE.
/// BASH_ENV / .zshenv still re-apply PATH_RESTORE after a later snapshot
/// `export PATH`. The prepend does not depend on whether
/// `<bin>.defaults/checkleft` exists; that directory is only appended onto
/// `BOSS_WORKER_TOOL_PATH` when the default-mode launcher is present.
/// Also clears Bazel's `BUILD_WORKING_DIRECTORY` and `BUILD_WORKSPACE_DIRECTORY`
/// variables inherited from a `bazel run`-launched engine so tools like
/// `checkleft` resolve the worker's own leased checkout instead of the engine's
/// Bazel checkout across every driver's worker panes.
pub fn shell_environment_clause(bin_dir: &Path) -> String {
    let dir = environment_dir(bin_dir);
    let defaults = defaults_bin_dir(bin_dir);
    let tool_path = if defaults.join("checkleft").is_file() {
        format!(
            "{}\"${{BOSS_BIN_DIR:+:$BOSS_BIN_DIR}}\":{}",
            sh_quote(&bin_dir.to_string_lossy()),
            sh_quote(&defaults.to_string_lossy()),
        )
    } else {
        format!(
            "{}\"${{BOSS_BIN_DIR:+:$BOSS_BIN_DIR}}\"",
            sh_quote(&bin_dir.to_string_lossy()),
        )
    };
    format!(
        "unset BUILD_WORKING_DIRECTORY BUILD_WORKSPACE_DIRECTORY; export BOSS_WORKER_TOOL_PATH={tool_path}; export PATH=\"$BOSS_WORKER_TOOL_PATH:$PATH\"; export BASH_ENV={}; export ZDOTDIR={}; ",
        sh_quote(&dir.join("bash-env").to_string_lossy()),
        sh_quote(&dir.to_string_lossy()),
    )
}

fn environment_dir(bin_dir: &Path) -> PathBuf {
    let mut name = bin_dir.as_os_str().to_os_string();
    name.push(".environment");
    PathBuf::from(name)
}

fn defaults_bin_dir(bin_dir: &Path) -> PathBuf {
    let mut name = bin_dir.as_os_str().to_os_string();
    name.push(".defaults");
    PathBuf::from(name)
}

#[cfg(test)]
#[path = "environment_regression_tests.rs"]
mod regression_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn tool_shells_restore_the_composed_path_and_propagate_failures() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker bin's");
        let stale = root.path().join("cargo/bin");
        let helpers = root.path().join("driver-helpers");
        write_launcher(&helpers, "driver-helper", "#!/bin/sh\nexit 0\n").unwrap();
        let dispatcher = write_launcher(
            root.path(),
            "repobin",
            "#!/bin/sh\n[ \"$1/$2/$3\" = exec/checkleft/run ] || exit 91\nexit 37\n",
        )
        .unwrap();
        write_launcher(&stale, "checkleft", "#!/bin/sh\nexit 92\n").unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let profile = format!("export PATH={}:\"$PATH\"\n", sh_quote(&stale.to_string_lossy()));
        std::fs::write(home.join(".bash_profile"), &profile).unwrap();
        std::fs::write(home.join(".zprofile"), &profile).unwrap();
        write_repo_tool_launcher(&bin, "checkleft", Some(&dispatcher)).unwrap();
        write_shell_environment(&bin).unwrap();
        #[cfg(target_os = "macos")]
        let shells = ["/bin/bash", "/bin/zsh"];
        #[cfg(not(target_os = "macos"))]
        let shells = ["/bin/bash"];
        for shell in shells {
            // Model a driver demoting our launcher before starting its tool
            // shell. The shell must recover the composed PATH before lookup.
            let script = format!(
                "export PATH={}:{}:/usr/bin:/bin; {} export PATH={}:{}:\"$PATH\"; {} -lc 'driver-helper || exit 93; command -v checkleft; checkleft run'",
                sh_quote(&bin.to_string_lossy()),
                sh_quote(&stale.to_string_lossy()),
                shell_environment_clause(&bin),
                sh_quote(&stale.to_string_lossy()),
                sh_quote(&helpers.to_string_lossy()),
                shell,
            );
            let result = Command::new("/bin/sh")
                .env("HOME", &home)
                .args(["-c", &script])
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(37), "{shell}: {result:?}");
            assert_eq!(
                String::from_utf8(result.stdout).unwrap().trim(),
                bin.join("checkleft").display().to_string(),
                "{shell} must run the workspace launcher",
            );
        }
    }

    #[test]
    fn missing_dispatcher_never_runs_a_host_checkleft() {
        let root = tempfile::tempdir().unwrap();
        let launcher = write_repo_tool_launcher(root.path(), "checkleft", None).unwrap();
        let result = Command::new(launcher).arg("run").output().unwrap();
        assert_eq!(result.status.code(), Some(127));
        assert!(
            String::from_utf8(result.stderr)
                .unwrap()
                .contains("refusing a host PATH fallback")
        );
        assert!(write_repo_tool_launcher(root.path(), "../escape", None).is_err());
    }

    #[test]
    fn tool_shells_restore_path_after_a_snapshot_export() {
        // Claude Code's Bash tool sources a snapshot that re-exports PATH
        // after BASH_ENV / .zshenv have already run:
        //   zsh -c "source <snapshot> 2>/dev/null || true && eval '<cmd>'"
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker bin's");
        let stale = root.path().join("cargo/bin");
        let helpers = root.path().join("driver-helpers");
        write_launcher(&helpers, "driver-helper", "#!/bin/sh\nexit 0\n").unwrap();
        let dispatcher = write_launcher(
            root.path(),
            "repobin",
            "#!/bin/sh\n[ \"$1/$2/$3\" = exec/checkleft/run ] || exit 91\nexit 37\n",
        )
        .unwrap();
        write_launcher(&stale, "checkleft", "#!/bin/sh\nexit 92\n").unwrap();
        write_repo_tool_launcher(&bin, "checkleft", Some(&dispatcher)).unwrap();
        write_shell_environment(&bin).unwrap();
        let snapshot = root.path().join("snapshot.sh");
        std::fs::write(
            &snapshot,
            format!(
                "export PATH={}:{}\n",
                sh_quote(&stale.to_string_lossy()),
                sh_quote(&helpers.to_string_lossy()),
            ),
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        let shells = ["/bin/bash", "/bin/zsh"];
        #[cfg(not(target_os = "macos"))]
        let shells = ["/bin/bash"];
        for shell in shells {
            let script = format!(
                "export PATH={}:{}:/usr/bin:/bin; {} {} -c {}",
                sh_quote(&bin.to_string_lossy()),
                sh_quote(&stale.to_string_lossy()),
                shell_environment_clause(&bin),
                shell,
                sh_quote(&format!(
                    "source {} 2>/dev/null || true && eval 'driver-helper || exit 93; command -v checkleft; checkleft run'",
                    sh_quote(&snapshot.to_string_lossy()),
                )),
            );
            let result = Command::new("/bin/sh").args(["-c", &script]).output().unwrap();
            assert_eq!(result.status.code(), Some(37), "{shell}: {result:?}");
            assert_eq!(
                String::from_utf8(result.stdout).unwrap().trim(),
                bin.join("checkleft").display().to_string(),
                "{shell} must run the workspace launcher after a snapshot PATH export",
            );
        }
    }

    #[test]
    fn workspace_declares_checkleft_from_tools_or_pins_tables() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path();
        assert!(!workspace_declares_repo_tool(workspace, "checkleft"));

        std::fs::write(
            workspace.join("REPOBIN.toml"),
            "version = 1\n[tools.buildifier]\ntarget = \"//:buildifier\"\n",
        )
        .unwrap();
        assert!(!workspace_declares_repo_tool(workspace, "checkleft"));

        std::fs::write(
            workspace.join("REPOBIN.toml"),
            "version = 1\n[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft\"\n",
        )
        .unwrap();
        assert!(workspace_declares_repo_tool(workspace, "checkleft"));

        std::fs::write(
            workspace.join("REPOBIN.toml"),
            "version = 1\n[pins.checkleft]\nrepo = \"https://example.invalid/mono.git\"\ntag = \"v1\"\n",
        )
        .unwrap();
        assert!(workspace_declares_repo_tool(workspace, "checkleft"));

        std::fs::write(
            workspace.join("REPOBIN.toml"),
            "version = 1\n[tools]\ncheckleft = { target = \"//tools/checkleft:checkleft\" }\n",
        )
        .unwrap();
        assert!(workspace_declares_repo_tool(workspace, "checkleft"));

        std::fs::write(workspace.join("REPOBIN.toml"), "# [tools.checkleft]\nversion = 1\n").unwrap();
        assert!(!workspace_declares_repo_tool(workspace, "checkleft"));

        sync_checkleft_launcher(workspace, workspace, None).unwrap();
        assert!(
            !workspace.join("checkleft").exists(),
            "a leftover launcher must be removed when the workspace does not declare checkleft"
        );
        std::fs::write(
            workspace.join("REPOBIN.toml"),
            "version = 1\n[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft\"\n",
        )
        .unwrap();
        sync_checkleft_launcher(workspace, workspace, None).unwrap();
        assert!(workspace.join("checkleft").is_file());
    }

    #[test]
    fn shell_environment_clause_always_prepends_the_worker_tool_path() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker-bin");
        write_shell_environment(&bin).unwrap();
        let without_defaults = shell_environment_clause(&bin);
        assert!(
            without_defaults.contains("export PATH=\"$BOSS_WORKER_TOOL_PATH:$PATH\""),
            "PATH must be prepended even when <bin>.defaults/checkleft is absent: {without_defaults}"
        );

        let defaults = {
            let mut name = bin.as_os_str().to_os_string();
            name.push(".defaults");
            std::path::PathBuf::from(name)
        };
        write_repo_tool_launcher(&defaults, "checkleft", None).unwrap();
        let with_defaults = shell_environment_clause(&bin);
        assert!(
            with_defaults.contains("export PATH=\"$BOSS_WORKER_TOOL_PATH:$PATH\""),
            "PATH must stay prepended when the default-mode launcher exists: {with_defaults}"
        );
        assert!(
            with_defaults.contains(&sh_quote(&defaults.to_string_lossy())),
            "defaults dir must still join BOSS_WORKER_TOOL_PATH: {with_defaults}"
        );
    }

    #[test]
    fn shell_environment_clause_clears_inherited_bazel_run_directory_vars() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker-bin");
        write_shell_environment(&bin).unwrap();
        let script = format!(
            "{}printf '%s|%s' \"${{BUILD_WORKING_DIRECTORY:-unset}}\" \"${{BUILD_WORKSPACE_DIRECTORY:-unset}}\"",
            shell_environment_clause(&bin),
        );
        let result = Command::new("/bin/sh")
            .env("BUILD_WORKING_DIRECTORY", "/outer/mono")
            .env("BUILD_WORKSPACE_DIRECTORY", "/outer/mono")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(String::from_utf8(result.stdout).unwrap(), "unset|unset");
    }

    #[test]
    fn shell_startup_registration_silently_ignores_denied_write() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker-bin");
        let env_dir = write_shell_environment(&bin).unwrap();
        let readonly_parent = root.path().join("readonly");
        std::fs::create_dir_all(&readonly_parent).unwrap();
        std::fs::set_permissions(&readonly_parent, std::fs::Permissions::from_mode(0o555)).unwrap();

        let result = Command::new("bash")
            .env("BASH_ENV", env_dir.join("bash-env"))
            .env("BOSS_RUN_ID", "run-123")
            .env("BOSS_PROCESS_ROOT", readonly_parent.join("registry"))
            .args(["-c", "bash -c true"])
            .output()
            .unwrap();

        std::fs::set_permissions(&readonly_parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(
            result.stderr.is_empty(),
            "expected no stderr on denied write (including nested shell stamp), got: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn nested_shell_stamp_does_not_overwrite_exported_root_variable() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker-bin");
        let env_dir = write_shell_environment(&bin).unwrap();
        let registry = root.path().join("registry");
        std::fs::create_dir_all(&registry).unwrap();
        let result = Command::new("/bin/bash")
            .env("BASH_ENV", env_dir.join("bash-env"))
            .env("BOSS_RUN_ID", "run-123")
            .env("BOSS_PROCESS_ROOT", &registry)
            .env("root", "/sentinel/user/root")
            .args(["-c", "bash -c 'printf \"%s\" \"$root\"'"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(String::from_utf8(result.stdout).unwrap(), "/sentinel/user/root");
    }

    #[test]
    fn disabling_single_registration_restores_per_shell_python_registration() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker-bin");
        let env_dir = write_shell_environment_with_options(&bin, false).unwrap();
        let fake_bin = root.path().join("fake-bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        let log = root.path().join("registrations.log");
        write_launcher(
            &fake_bin,
            "python3",
            "#!/bin/sh\nprintf 'registered\\n' >> \"$REGISTRATION_LOG\"\n",
        )
        .unwrap();
        let path = format!("{}:/usr/bin:/bin", fake_bin.display());
        let result = Command::new("/bin/bash")
            .env("BASH_ENV", env_dir.join("bash-env"))
            .env("BOSS_RUN_ID", "run-123")
            .env("REGISTRATION_LOG", &log)
            .env("PATH", path)
            .args(["-c", "bash -c 'bash -c true'"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let registrations = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(
            registrations.lines().count(),
            3,
            "with single registration disabled, every nested shell must register: {registrations:?}"
        );
    }

    #[test]
    fn shell_startup_registers_once_per_worker_command_not_each_nested_shell() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker-bin");
        let env_dir = write_shell_environment(&bin).unwrap();
        let fake_bin = root.path().join("fake-bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        let log = root.path().join("registrations.log");
        write_launcher(
            &fake_bin,
            "python3",
            "#!/bin/sh\nprintf 'registered\\n' >> \"$REGISTRATION_LOG\"\n",
        )
        .unwrap();
        let path = format!("{}:/usr/bin:/bin", fake_bin.display());
        let result = Command::new("/bin/bash")
            .env("BASH_ENV", env_dir.join("bash-env"))
            .env("BOSS_RUN_ID", "run-123")
            .env("REGISTRATION_LOG", &log)
            .env("PATH", path)
            .args(["-c", "bash -c 'bash -c true'"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let registrations = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(
            registrations.lines().count(),
            1,
            "only the first shell in a worker command may register: {registrations:?}"
        );
    }

    #[test]
    fn nested_shell_leaves_an_ownership_stamp_without_a_second_registration() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker-bin");
        let env_dir = write_shell_environment(&bin).unwrap();
        let registry = root.path().join("registry");
        std::fs::create_dir_all(&registry).unwrap();
        let pid_file = root.path().join("nested.pid");
        let result = Command::new("/bin/bash")
            .env("BASH_ENV", env_dir.join("bash-env"))
            .env("BOSS_RUN_ID", "run-123")
            .env("BOSS_PROCESS_ROOT", &registry)
            .env("NESTED_PID_FILE", &pid_file)
            .args(["-c", "bash -c 'echo $$ > \"$NESTED_PID_FILE\"; sleep 0.2'"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let pid = pid.trim();
        assert!(!pid.is_empty(), "nested shell must record its pid");
        assert!(
            !registry.join(format!("{pid}.json")).exists(),
            "nested shell must not run the Python registrar"
        );
        assert!(
            registry.join(format!("{pid}.shell")).is_file(),
            "nested shell must leave the shell-only ownership stamp"
        );
    }
}
