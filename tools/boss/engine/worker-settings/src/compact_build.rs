//! Materialize an explicit build command only for an eligible treated launch.
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Install in private, ignored per-execution scratch space. Retries retain logs.
pub fn prepare(workspace: &Path, execution: &str) -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    if execution.is_empty() || !execution.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid execution name"));
    }
    let mut directory = workspace.to_path_buf();
    for part in [".boss-compact-build", execution] {
        directory.push(part);
        match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&directory)?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err(io::Error::other("compact build directory is not a real directory"));
                }
            }
            Err(error) => return Err(error),
        }
        if part == ".boss-compact-build" {
            let ignore = directory.join(".gitignore");
            if ignore
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                return Err(io::Error::other("compact build ignore file is a symlink"));
            }
            std::fs::write(ignore, "*\n")?;
        }
    }
    let script = directory.join("compact_build.py");
    if script
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(io::Error::other("compact build script is a symlink"));
    }
    let source = include_str!("compact_build.py");
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&script) {
        Ok(mut file) => file.write_all(source.as_bytes())?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if std::fs::read_to_string(&script)? != source {
                return Err(io::Error::other("existing compact build script differs; preserving it"));
            }
        }
        Err(error) => return Err(error),
    }
    Ok(script)
}

/// Explicit opt-in; the normal build, test and publication gates still apply.
pub fn directive(script: &Path) -> String {
    let quoted = format!("'{}'", script.to_string_lossy().replace('\'', "'\\''"));
    format!(
        "\n## Compact build and test output\n\n\
         For local Bazel builds and tests, invoke `python3 {quoted} bazel build <arguments>` or \
         `python3 {quoted} bazel test <arguments>` through your ordinary shell tool. Keep every required \
         target, flag, check and test; do not change caches or use shell timeouts. Commands with Bazel \
         startup options before build/test stay on the original invocation. This explicit command \
         saves separate, byte-complete stdout and stderr logs, prints their location immediately, and \
         returns the child's exit status (or signal). Wait for the real exit status. Unknown output \
         falls back to original output. Read complete diagnostics at any point with \
         `python3 {quoted} logs <invocation id>` or read the printed absolute stdout/stderr paths. \
         Reads and retries count toward this run's costs. Keep logs throughout the run; after all \
         validation and diagnostic reads, immediately before declaring completion, run \
         `python3 {quoted} cleanup`. Receipts remain separate from launch assignment. \
         Control builds, pre-push checkleft, and shared CI are unchanged.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_build_fresh_claude_workspace_keeps_scratch_out_of_jj() {
        let workspace = tempfile::tempdir().unwrap();
        let jj = std::fs::canonicalize(std::env::var("BOSS_JJ_BIN").unwrap()).unwrap();
        let invoke = |args: &[&str]| {
            let output = std::process::Command::new(&jj)
                .current_dir(workspace.path())
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap()
        };
        invoke(&["git", "init"]);
        // Claude provisioning does not create Codex's ignore file.
        std::fs::create_dir(workspace.path().join(".claude")).unwrap();
        std::fs::write(workspace.path().join(".claude/.gitignore"), "*\n").unwrap();
        let script = prepare(workspace.path(), "exec_test").unwrap();
        let root = script.parent().unwrap();
        std::fs::write(root.join("receipts.jsonl"), "receipt").unwrap();
        std::fs::write(root.join(".active.lock"), "").unwrap();
        let logs = root.join("0123456789abcdef0123456789abcdef");
        std::fs::create_dir(&logs).unwrap();
        std::fs::write(logs.join("stdout"), "diagnostic").unwrap();
        std::fs::write(logs.join("stderr"), "diagnostic").unwrap();
        assert!(invoke(&["status"]).contains("The working copy is clean"));
        assert!(invoke(&["file", "list"]).is_empty());
        std::fs::remove_dir_all(logs).unwrap();
        assert!(invoke(&["status"]).contains("The working copy is clean"));
        assert!(invoke(&["file", "list"]).is_empty());
    }

    #[test]
    fn compact_build_retries_preserve_logs_and_refuse_redirected_paths() {
        let workspace = tempfile::tempdir().unwrap();
        let script = prepare(workspace.path(), "exec_test").unwrap();
        let log = script.parent().unwrap().join("diagnostic");
        std::fs::write(&log, "retained").unwrap();
        assert_eq!(prepare(workspace.path(), "exec_test").unwrap(), script);
        assert_eq!(std::fs::read_to_string(log).unwrap(), "retained");
        assert!(prepare(workspace.path(), "../escape").is_err());
        let redirected = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(workspace.path(), redirected.path().join(".boss-compact-build")).unwrap();
        assert!(prepare(redirected.path(), "exec_test").is_err());
    }
}
