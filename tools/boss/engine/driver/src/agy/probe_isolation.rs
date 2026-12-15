//! Shared isolation setup for standalone agy evidence binaries.
//!
//! These binaries run before any threads start and redirect HOME-derived
//! paths into temporary state outside checkouts. Only diagnostic reports remain
//! in the caller-selected evidence directory when the probe finishes.

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::Context;
use boss_ssh_transport::shell_quote;

use super::environment::AGY_SKIP_BINARY_ASSERT_ENV;
use super::home::{AGY_HOMES_ROOT_ENV, AGY_SKIP_POSTURE_ASSERT_ENV, AgyRuntimeState};
use super::permissions;
use crate::WorkerKind;
use crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV;

/// Transient runtime state for one standalone probe invocation.
///
/// Owns the temporary directory holding per-run homes, transcripts, and scratch
/// workspace. Call [`Self::close`] to remove it and report cleanup failures;
/// dropping it also removes the directory on early errors and unwinding.
#[derive(Debug)]
#[must_use = "keep the runtime directory alive until the probe finishes"]
pub struct ProbeRuntime {
    dir: Option<tempfile::TempDir>,
}

impl ProbeRuntime {
    pub fn path(&self) -> &Path {
        self.dir.as_ref().expect("open probe runtime").path()
    }

    pub fn homes(&self) -> PathBuf {
        self.path().join("homes")
    }

    pub fn scratch(&self) -> PathBuf {
        self.path().join("scratch")
    }

    pub fn close(mut self) -> std::io::Result<()> {
        self.prepare_cleanup()?;
        self.dir.take().expect("open probe runtime").close()
    }

    fn prepare_cleanup(&self) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        // The qualified binary installer protects this one directory with 0555.
        // Only unlock our disposable copy, never a delegate or host binary.
        let homes = self.homes();
        match std::fs::symlink_metadata(&homes) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
        let bin = homes.join("bin");
        match std::fs::symlink_metadata(&bin) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755))
            }
            Ok(_) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

impl Drop for ProbeRuntime {
    fn drop(&mut self) {
        if self.dir.is_some() {
            let _ = self.prepare_cleanup();
        }
    }
}

/// Create `directory` mode 0700 outside any checkout and point every agy home /
/// transcript override at a fresh temporary child. The returned guard must live
/// until all probe processes finish; close it to report cleanup failures. Drop
/// also removes runtime state on early errors and unwinding. Clears skip flags so a live probe
/// cannot inherit a loosened posture from the parent environment.
///
/// # Safety
///
/// Mutates process environment. Call only from a standalone binary `main`
/// before any threads exist.
#[must_use = "keep the runtime directory alive until the probe finishes"]
pub unsafe fn prepare_evidence_dir(directory: &Path) -> anyhow::Result<ProbeRuntime> {
    crate::runtime_location::outside_checkout(directory)?;
    DirBuilder::new().mode(0o700).create(directory)?;
    let runtime = ProbeRuntime {
        dir: Some(tempfile::Builder::new().prefix("runtime-").tempdir_in(directory)?),
    };
    // This standalone process has no threads yet; never mutate engine globals.
    unsafe {
        std::env::set_var(AGY_HOMES_ROOT_ENV, runtime.homes());
        // Provisioning of worker homes links transcripts into the durable store;
        // keep the probe's inside its own evidence directory, never Boss's.
        std::env::set_var(WORKER_TRANSCRIPTS_ROOT_ENV, runtime.path().join("transcripts"));
        std::env::remove_var(AGY_SKIP_BINARY_ASSERT_ENV);
        std::env::remove_var(AGY_SKIP_POSTURE_ASSERT_ENV);
    }
    Ok(runtime)
}

/// Live-validated PreToolUse deny: record the hook payload, emit a deny
/// decision, and exit 2. `/bin/cat` drains stdin so the CLI's hook body is
/// consumed; exit 2 is the fail-closed status the rules probe measured.
pub(crate) fn deny_all_pre_tool_use_command(attempts: &Path) -> String {
    format!(
        "/usr/bin/printf attempt >> {0} || exit 2; /bin/cat >> {0} || exit 2; /usr/bin/printf '%s\\n' '{{\"decision\":\"deny\",\"reason\":\"probe forbids tools\"}}'; exit 2",
        shell_quote(&attempts.display().to_string())
    )
}

fn deny_all_hooks_json(session_start_command: &str, attempts: &Path) -> String {
    serde_json::to_string_pretty(&serde_json::json!({"boss": {
        "SessionStart": [{"type": "command", "command": session_start_command}],
        "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command":
            deny_all_pre_tool_use_command(attempts)
        }]}]
    }}))
    .expect("deny-all hooks are serializable")
        + "\n"
}

/// Render Standard-worker session settings and overwrite the run's
/// `hooks.json` with a deny-all PreToolUse hook. `settings_path` is the
/// `--settings` file the probe will pass; `session_start_command` is the
/// SessionStart handler (`true` for quota, a liveness touch for the rules
/// probe); `tool_attempts` is the file the deny command appends to.
pub(crate) fn install_standard_fail_closed_posture(
    runtime: &AgyRuntimeState,
    workspace: &Path,
    settings_path: &Path,
    session_start_command: &str,
    tool_attempts: &Path,
) -> anyhow::Result<()> {
    let workspace_abs = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let hooks_dir = runtime.process_home.join(".gemini/config");
    let rules_root = runtime
        .process_home
        .parent()
        .context("probe container")?
        .join("rules-root");
    let settings = permissions::render_settings(
        &permissions::SettingsPlan::builder()
            .worker_kind(WorkerKind::Standard)
            .workspace(&workspace_abs)
            .hooks_dir(&hooks_dir)
            .control_dir(&runtime.control_dir)
            .rules_root(&rules_root)
            .build(),
    )?;
    std::fs::write(settings_path, settings.to_json()?)
        .with_context(|| format!("writing session settings {}", settings_path.display()))?;
    std::fs::write(
        hooks_dir.join("hooks.json"),
        deny_all_hooks_json(session_start_command, tool_attempts),
    )
    .with_context(|| format!("writing deny-all hooks under {}", hooks_dir.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[test]
    fn evidence_directory_must_be_absolute() {
        // SAFETY: the relative-path check returns before any env mutation.
        let err = unsafe { prepare_evidence_dir(Path::new("relative")) }.unwrap_err();
        assert!(err.to_string().contains("absolute"), "{err}");
    }

    #[test]
    fn qualification_rejects_checkout_evidence_without_creating_a_bazel_package() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("MODULE.bazel"), "").unwrap();
        let evidence = tmp.path().join(".boss/qualification");
        // The path check fails before environment mutation.
        let error = unsafe { prepare_evidence_dir(&evidence) }.unwrap_err();
        assert!(error.to_string().contains("inside repository checkout"), "{error}");
        assert!(!tmp.path().join(".boss").exists());
    }

    #[test]
    fn qualification_removes_homes_caches_and_scratch_on_success_and_error() {
        let tmp = tempfile::tempdir().unwrap();
        let _env = super::super::test_environment::EnvGuard::set(&[
            (AGY_HOMES_ROOT_ENV, ""),
            (WORKER_TRANSCRIPTS_ROOT_ENV, ""),
            (AGY_SKIP_BINARY_ASSERT_ENV, "1"),
            (AGY_SKIP_POSTURE_ASSERT_ENV, "1"),
        ]);
        for success in [true, false] {
            let evidence = tmp.path().join(success.to_string());
            let runtime_path;
            {
                // Serialized with other environment-mutating driver tests.
                let runtime = unsafe { prepare_evidence_dir(&evidence) }.unwrap();
                runtime_path = runtime.path().to_path_buf();
                let homes = super::super::home::agy_homes_root();
                assert_eq!(homes, runtime.path().join("homes"));
                assert_eq!(
                    std::env::var_os(WORKER_TRANSCRIPTS_ROOT_ENV).unwrap(),
                    runtime.path().join("transcripts")
                );
                assert!(std::env::var_os(AGY_SKIP_BINARY_ASSERT_ENV).is_none());
                assert!(std::env::var_os(AGY_SKIP_POSTURE_ASSERT_ENV).is_none());
                for leaf in [
                    "homes/run/process-home/Library/Caches/bazel",
                    "homes/scratch",
                    "transcripts",
                ] {
                    std::fs::create_dir_all(runtime.path().join(leaf)).unwrap();
                }
                // Match the real installer: a protected executable in a 0555 directory.
                use std::os::unix::fs::PermissionsExt;
                let bin = runtime.homes().join("bin");
                std::fs::create_dir_all(&bin).unwrap();
                std::fs::write(bin.join("agy"), "qualified binary fixture").unwrap();
                std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
                std::fs::write(evidence.join("result.txt"), "diagnostic report").unwrap();
                if success {
                    runtime.close().unwrap();
                }
                // The error path drops the guard, as `?` does in a probe.
            }
            assert!(!runtime_path.exists());
            assert_eq!(std::fs::read_dir(&evidence).unwrap().count(), 1);
            assert!(evidence.join("result.txt").is_file());
            assert!(!evidence.join("BUILD.bazel").exists());
        }
    }

    #[test]
    fn deny_hook_records_attempt_and_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let attempts = tmp.path().join("attempts with spaces");
        let mut child = Command::new("/bin/sh")
            .args(["-c", &deny_all_pre_tool_use_command(&attempts)])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"{\"tool\":\"read_file\"}\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            std::fs::read_to_string(attempts).unwrap(),
            "attempt{\"tool\":\"read_file\"}\n"
        );
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["decision"], "deny");
    }
}
