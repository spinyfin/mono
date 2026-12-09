use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use crate::command::{CommandRunner, RealCommandRunner};
use crate::lockfile::regenerate_lockfile;
use crate::{ConflictClass, ConflictedFile, DeterministicResolver, ResolveOutcome};

/// Regenerates `Cargo.lock` from the (already merged) sibling
/// `Cargo.toml` via `cargo update --workspace`. Both sides' manifest edits
/// are represented in the regenerated lockfile because it resolves
/// against the merged manifest, not either parent's lockfile.
///
/// `cargo update --workspace` is used rather than `cargo generate-lockfile`
/// because the former keeps every locked third-party version (it only
/// reconciles workspace members and newly added dependencies), while the
/// latter rebuilds the lockfile at the latest available version of every
/// package and would turn a lockfile conflict into an unrelated dependency
/// upgrade.
///
/// See rung 0 in
/// `docs/designs/merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.md`.
pub struct CargoLockResolver {
    runner: Arc<dyn CommandRunner>,
    base_revision: Option<String>,
}

impl CargoLockResolver {
    pub fn new() -> Self {
        Self {
            runner: Arc::new(RealCommandRunner),
            base_revision: None,
        }
    }

    /// Seed regeneration from the PR base's lockfile, so `cargo update
    /// --workspace` keeps its pinned dependencies.
    pub fn with_base_revision(mut self, revision: String) -> Self {
        self.base_revision = Some(revision);
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_runner(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            base_revision: None,
        }
    }
}

impl Default for CargoLockResolver {
    fn default() -> Self {
        Self::new()
    }
}

const BAZEL_CARGO_ARGS: &[&str] = &[
    "run",
    "@rules_rust//tools/upstream_wrapper:cargo",
    "--",
    "update",
    "--workspace",
];
const PLAIN_CARGO_ARGS: &[&str] = &["update", "--workspace"];

fn uses_bazel_rules_rust(workspace_path: &Path, lock_path: &Path) -> bool {
    let mut current = lock_path.parent();
    while let Some(dir) = current {
        for marker in ["MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE"] {
            if let Ok(contents) = std::fs::read_to_string(dir.join(marker))
                && contents.contains("rules_rust")
            {
                return true;
            }
        }
        if dir == workspace_path {
            break;
        }
        current = dir.parent();
    }
    false
}

#[async_trait]
impl DeterministicResolver for CargoLockResolver {
    fn class(&self) -> ConflictClass {
        ConflictClass::CargoLock
    }

    fn applies_to(&self, file: &ConflictedFile) -> bool {
        Path::new(&file.path).file_name().and_then(|name| name.to_str()) == Some("Cargo.lock")
    }

    async fn resolve(&self, workspace_path: &Path, file: &ConflictedFile) -> ResolveOutcome {
        let lock_path = workspace_path.join(&file.path);
        let (program, args) = if uses_bazel_rules_rust(workspace_path, &lock_path) {
            ("bazel", BAZEL_CARGO_ARGS)
        } else {
            ("cargo", PLAIN_CARGO_ARGS)
        };
        regenerate_lockfile(
            self.runner.as_ref(),
            workspace_path,
            file,
            "Cargo.toml",
            program,
            args,
            self.base_revision.as_deref(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, FakeCommandRunner};

    fn file(path: &str) -> ConflictedFile {
        ConflictedFile {
            path: path.to_owned(),
            marker_count: Some(1),
            shape: "content".to_owned(),
        }
    }

    #[test]
    fn applies_to_matches_cargo_lock_by_basename() {
        let resolver = CargoLockResolver::new();
        assert!(resolver.applies_to(&file("Cargo.lock")));
        assert!(resolver.applies_to(&file("tools/boss/protocol/Cargo.lock")));
        assert!(!resolver.applies_to(&file("Cargo.toml")));
        assert!(!resolver.applies_to(&file("Cargo.lock.bak")));
        assert!(!resolver.applies_to(&file("MODULE.bazel.lock")));
    }

    #[tokio::test]
    async fn resolve_delegates_to_shared_lockfile_regeneration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

        let runner = Arc::new(FakeCommandRunner::success_writing_file("Cargo.lock", "[[package]]\n"));
        let resolver = CargoLockResolver::with_runner(runner.clone());

        let outcome = resolver.resolve(dir.path(), &file("Cargo.lock")).await;

        assert!(matches!(outcome, ResolveOutcome::Resolved { .. }));
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "cargo");
        assert_eq!(calls[0].1, vec!["update".to_owned(), "--workspace".to_owned()]);
    }

    #[tokio::test]
    async fn resolve_uses_bazel_hermetic_cargo_when_workspace_declares_rules_rust() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("MODULE.bazel"),
            "rules_rust = use_extension(\"@rules_rs//rs:rules_rust.bzl\", \"rules_rust\")\nuse_repo(rules_rust, \"rules_rust\")\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

        let runner = Arc::new(FakeCommandRunner::success_writing_file("Cargo.lock", "[[package]]\n"));
        let resolver = CargoLockResolver::with_runner(runner.clone());

        let outcome = resolver.resolve(dir.path(), &file("Cargo.lock")).await;

        assert!(matches!(outcome, ResolveOutcome::Resolved { .. }));
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "bazel");
        assert_eq!(
            calls[0].1,
            vec![
                "run".to_owned(),
                "@rules_rust//tools/upstream_wrapper:cargo".to_owned(),
                "--".to_owned(),
                "update".to_owned(),
                "--workspace".to_owned(),
            ]
        );
    }

    /// The command must honour the lockfile seeded from the PR base:
    /// `generate-lockfile` would re-resolve every package to its latest
    /// version, so a pinned third-party dependency would be bumped.
    #[tokio::test]
    async fn resolve_uses_a_lock_preserving_command_that_keeps_pinned_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let pinned = "[[package]]\nname = \"serde\"\nversion = \"1.0.100\"\n";
        let runner = Arc::new(
            FakeCommandRunner::sequence(vec![
                Ok(CommandOutput {
                    success: true,
                    code: Some(0),
                    stdout: pinned.to_owned(),
                    stderr: String::new(),
                }),
                Ok(CommandOutput {
                    success: true,
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                }),
            ])
            .capture_file("Cargo.lock"),
        );
        let resolver = CargoLockResolver::with_runner(runner.clone()).with_base_revision("main@origin".into());

        let outcome = resolver.resolve(dir.path(), &file("Cargo.lock")).await;

        assert!(matches!(outcome, ResolveOutcome::Resolved { .. }));
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "base seed then lock-preserving update: {calls:?}");
        assert!(
            calls[0].1.iter().any(|arg| arg == "file") && calls[0].1.iter().any(|arg| arg == "show"),
            "first call must seed the lockfile from the PR base: {:?}",
            calls[0].1
        );
        assert_eq!(calls[1].0, "cargo");
        assert_eq!(calls[1].1, vec!["update".to_owned(), "--workspace".to_owned()]);
        assert!(
            !calls[1].1.iter().any(|arg| arg == "generate-lockfile"),
            "must not rebuild the lockfile from scratch: {:?}",
            calls[1].1
        );
        assert_eq!(
            runner.captured_file.lock().unwrap().as_deref(),
            Some(pinned),
            "cargo must see the seeded base lockfile, unchanged, when it runs"
        );
        assert_eq!(std::fs::read_to_string(dir.path().join("Cargo.lock")).unwrap(), pinned);
    }

    #[tokio::test]
    async fn declines_when_cargo_succeeds_but_lockfile_not_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

        let runner = Arc::new(FakeCommandRunner::success());
        let resolver = CargoLockResolver::with_runner(runner);

        let outcome = resolver.resolve(dir.path(), &file("Cargo.lock")).await;

        match outcome {
            ResolveOutcome::Declined { reason } => assert!(reason.contains("did not regenerate")),
            other => panic!("expected Declined, got {other:?}"),
        }
    }

    /// End-to-end against the real `cargo` binary: a zero-dependency
    /// fixture package needs no network access to regenerate its
    /// lockfile, so this stays hermetic. Skipped if `cargo` isn't on
    /// PATH (mirrors `boss_conflict_diagnosis`'s `which_git` guard).
    #[tokio::test]
    async fn real_cargo_regenerates_a_conflicted_lockfile() {
        if which("cargo").is_none() {
            eprintln!("skipping: cargo not on PATH");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src").join("lib.rs"), "").unwrap();
        std::fs::write(
            dir.path().join("Cargo.lock"),
            "<<<<<<< ours\ngarbage\n=======\n>>>>>>> theirs\n",
        )
        .unwrap();

        let resolver = CargoLockResolver::new();
        let outcome = resolver.resolve(dir.path(), &file("Cargo.lock")).await;

        match outcome {
            ResolveOutcome::Resolved { .. } => {
                let regenerated = std::fs::read_to_string(dir.path().join("Cargo.lock")).unwrap();
                assert!(
                    regenerated.contains("fixture"),
                    "regenerated lockfile should reference the package"
                );
                assert!(!regenerated.contains("<<<<<<<"), "conflict markers must be gone");
            }
            ResolveOutcome::Declined { reason } => panic!("expected cargo to regenerate cleanly, declined: {reason}"),
            ResolveOutcome::Failed { reason } => panic!("expected cargo to regenerate cleanly, failed: {reason}"),
        }
    }

    fn which(program: &str) -> Option<std::path::PathBuf> {
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }
}
