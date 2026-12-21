use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use boss_command_runner::{CommandOutput, CommandRunner};
use boss_deterministic_resolvers::{ResolverRegistry, inject};
use serde_json::{Value, json};

use super::*;

pub(super) struct NoopReviewer {
    pub(super) calls: Mutex<Vec<String>>,
}

impl NoopReviewer {
    pub(super) fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl SemanticReviewer for NoopReviewer {
    async fn review(&self, prompt: String) -> StructuredCallOutcome<Reply> {
        self.calls.lock().unwrap().push(prompt);
        StructuredCallOutcome::InvalidOutput("model must not be called".into())
    }
}

pub(super) struct CannedReviewer {
    pub(super) reply: Reply,
    pub(super) prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl SemanticReviewer for CannedReviewer {
    async fn review(&self, prompt: String) -> StructuredCallOutcome<Reply> {
        self.prompts.lock().unwrap().push(prompt);
        StructuredCallOutcome::Success(self.reply.clone())
    }
}

pub(super) struct DualFetcher {
    pub(super) metadata: boss_github::pr_files::PrComparisonMetadata,
    pub(super) before: Value,
    pub(super) after: Value,
    pub(super) diffs: HashMap<(String, String), String>,
    pub(super) diff_requests: Mutex<Vec<(String, String, String)>>,
}

#[tokio::test]
async fn binary_inventory_does_not_block_mixed_or_binary_only_reviews() {
    // No image extension: classification comes from GitHub's binary marker.
    for with_text in [false, true] {
        for explicit_binary in [false, true] {
            for verification_enabled in [false, true] {
                let value = |base: &str| {
                    let mut files = vec![json!({
                        "filename": "assets/icon", "status": "modified", "sha": "same-blob",
                        "additions": 0, "deletions": 0, "size": 1234,
                        "binary": explicit_binary
                    })];
                    if with_text {
                        files.push(json!({
                            "filename": "src/lib.rs", "status": "modified",
                            "patch": "@@ -1 +1 @@\n-old\n+approved", "additions": 1, "deletions": 1
                        }));
                    }
                    json!({"merge_base_commit": {"sha": base}, "files": files})
                };
                let binary_diff =
                    "diff --git a/assets/icon b/assets/icon\nBinary files a/assets/icon and b/assets/icon differ\n";
                let fetcher = DualFetcher {
                    metadata: pr_metadata(if with_text { 2 } else { 1 }),
                    before: value("old-main"),
                    after: value("new-main"),
                    diffs: HashMap::from([
                        (("old-main".into(), "approved".into()), binary_diff.into()),
                        (("new-main".into(), "repaired".into()), binary_diff.into()),
                    ]),
                    diff_requests: Mutex::new(Vec::new()),
                };
                let model = NoopReviewer::new();
                let decision = run_gate(verification_enabled, &fetcher, None, &model).await.unwrap();
                let Decision::Equivalent(detail) = decision else {
                    panic!("binary inventory blocked review");
                };
                assert!(detail.contains("assets/icon"));
                assert!(detail.contains("Binary change (modified, 1234 bytes)"));
                assert!(model.calls.lock().unwrap().is_empty());

                // A different binary blob must not disappear in the authored-line shortcut.
                let mut changed = fetcher;
                changed.after["files"][0]["sha"] = json!("changed-blob");
                let comparison = LiveRepairReview::new()
                    .with_workspace_snapshots_enabled(|| false)
                    .comparison_with(
                        &changed,
                        "https://github.com/spinyfin/mono/pull/8",
                        "approved",
                        "repaired",
                    )
                    .await
                    .unwrap();
                assert_eq!(authored_file_changes(&comparison), vec!["assets/icon"]);
                let held = assess_comparison(&comparison, &model).await.unwrap();
                let Decision::StructuredNeedsReview(review) = held else {
                    panic!("expected model failure hold");
                };
                assert!(review.items.iter().any(|item| item.file == "assets/icon"));
                assert!(review.detail.contains("Binary change"));
            }
        }
    }
}

#[tokio::test]
async fn missing_text_patch_with_zero_counts_is_not_assumed_binary() {
    let value = |base: &str| {
        json!({
            "merge_base_commit": {"sha": base}, "files": [{
                "filename": "assets/icon.png", "status": "modified", "sha": "blob",
                "additions": 0, "deletions": 0
            }]
        })
    };
    let diff = "diff --git a/assets/icon.png b/assets/icon.png\nindex 1111111..2222222 100644\n";
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: value("old-main"),
        after: value("new-main"),
        diffs: HashMap::from([
            (("old-main".into(), "approved".into()), diff.into()),
            (("new-main".into(), "repaired".into()), diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    for enabled in [false, true] {
        assert_eq!(
            run_gate(enabled, &fetcher, None, &NoopReviewer::new()).await.unwrap(),
            Decision::NeedsReview("no complete text patch for assets/icon.png".into())
        );
    }
}

#[async_trait]
impl source::SourceFetcher for DualFetcher {
    async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        Ok(self.metadata.clone())
    }

    async fn compare(&self, _: &str, _: &str, head: &str) -> Result<Value, SourceError> {
        if head == "approved" {
            Ok(self.before.clone())
        } else if head == "repaired" {
            Ok(self.after.clone())
        } else {
            Err(SourceError::Incomplete(format!("unexpected compare head {head}")))
        }
    }

    async fn compare_diff(&self, repo: &str, base: &str, head: &str) -> Result<String, SourceError> {
        self.diff_requests
            .lock()
            .unwrap()
            .push((repo.to_owned(), base.to_owned(), head.to_owned()));
        self.diffs
            .get(&(base.to_owned(), head.to_owned()))
            .cloned()
            .ok_or_else(|| SourceError::Incomplete(format!("missing diff for {base}...{head}")))
    }
}

struct WorkspaceBackedVerifier {
    workspace_path: PathBuf,
    resolvers: Arc<dyn Fn(&str) -> ResolverRegistry + Send + Sync>,
    requests: Mutex<Vec<LockfileVerifyRequest>>,
}

#[async_trait]
impl LockfileVerifier for WorkspaceBackedVerifier {
    async fn verify(&self, request: &LockfileVerifyRequest) -> LockfileVerification {
        self.requests.lock().unwrap().push(request.clone());
        let registry = (self.resolvers)(&request.merge_base);
        verify_lockfiles_in_workspace(&self.workspace_path, &registry, &request.lockfiles).await
    }
}

struct ScriptedLockRunner {
    base_files: HashMap<String, Option<String>>,
    regenerated: HashMap<String, Result<String, String>>,
    side_effect_on_cargo: Option<(String, String)>,
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

#[async_trait]
impl CommandRunner for ScriptedLockRunner {
    async fn run(&self, program: &Path, args: &[OsString], cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        let cwd = cwd.expect("working directory supplied");
        let prog_name = program.file_name().unwrap().to_str().unwrap().to_owned();
        let argv: Vec<String> = args.iter().map(|a| a.to_str().unwrap().to_owned()).collect();
        self.calls.lock().unwrap().push((prog_name.clone(), argv.clone()));

        if prog_name == "jj" && argv.first().map(String::as_str) == Some("file") {
            let path = argv.last().unwrap();
            return match argv.get(1).map(String::as_str) {
                Some("show") => match self.base_files.get(path) {
                    Some(Some(contents)) => Ok(CommandOutput {
                        success: true,
                        code: Some(0),
                        stdout: contents.clone(),
                        stderr: String::new(),
                    }),
                    _ => Ok(CommandOutput {
                        success: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: "not in base".into(),
                    }),
                },
                Some("list") => Ok(CommandOutput {
                    success: true,
                    code: Some(0),
                    stdout: match self.base_files.get(path) {
                        Some(Some(_)) => format!("{path}\n"),
                        _ => String::new(),
                    },
                    stderr: String::new(),
                }),
                other => panic!("unexpected jj subcommand: {other:?}"),
            };
        }

        let target_lock = if argv.iter().any(|a| a == "--lockfile_mode=update") {
            "MODULE.bazel.lock"
        } else if argv.iter().any(|a| a == "--workspace") {
            if let Some((side_path, side_contents)) = &self.side_effect_on_cargo {
                std::fs::write(cwd.join(side_path), side_contents)?;
            }
            "Cargo.lock"
        } else if prog_name == "pnpm" {
            "pnpm-lock.yaml"
        } else {
            panic!("unexpected command: {prog_name} {argv:?}");
        };

        match self.regenerated.get(target_lock).expect("scripted lockfile outcome") {
            Ok(contents) => {
                std::fs::write(cwd.join(target_lock), contents)?;
                Ok(CommandOutput {
                    success: true,
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
            Err(stderr) => Ok(CommandOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: stderr.clone(),
            }),
        }
    }
}

/// Content-only unified diff for a patchless lockfile whose JSON inventory
/// omitted the patch. Used so the independent mode check can consult headers
/// without treating the add/delete as a mode change.
fn content_only_unified_diff(path: &str) -> String {
    format!(
        "diff --git a/{path} b/{path}\n\
--- a/{path}\n\
+++ b/{path}\n\
@@ -1 +1 @@\n\
-old\n\
+new\n"
    )
}

pub(super) fn pr_metadata(changed_files: u64) -> boss_github::pr_files::PrComparisonMetadata {
    boss_github::pr_files::PrComparisonMetadata::builder()
        .number(3839)
        .title("Fix retry backoff")
        .base_repository("spinyfin/mono")
        .head_repository("spinyfin/mono")
        .head_ref_name("boss/exec_retry")
        .base_sha("pinned-main")
        .head_sha("repaired")
        .changed_files(changed_files)
        .build()
}

pub(super) async fn run_gate(
    flag_enabled: bool,
    fetcher: &dyn source::SourceFetcher,
    verifier: Option<Arc<dyn LockfileVerifier>>,
    reviewer: &dyn SemanticReviewer,
) -> Result<Decision, TransientFailure> {
    let mut live = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(move || flag_enabled);
    if let Some(verifier) = verifier {
        live = live.with_lockfile_verifier(verifier);
    }
    match live
        .comparison_with(
            fetcher,
            "https://github.com/spinyfin/mono/pull/3839",
            "approved",
            "repaired",
        )
        .await
    {
        Ok(comparison) => assess_comparison(&comparison, reviewer).await,
        Err(err) => from_source_error(err),
    }
}

/// Patchless `MODULE.bazel.lock` on the approved head, omitted from the repaired
/// inventory after regeneration against `main`. Flag on: equal regeneration
/// verifies it. Flag off: the gate keeps the legacy `"no complete text patch
/// for MODULE.bazel.lock"` block and does not call the verifier.
#[tokio::test]
async fn module_bazel_lock_missing_patch_verifies_when_regenerated_equal_and_blocks_when_flag_off() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("MODULE.bazel"), "module(name = \"mono\")\n").unwrap();
    let expected_lock = "{\n  \"lockFileVersion\": 28,\n  \"facts\": {\"ok\": true}\n}\n";
    std::fs::write(ws.path().join("MODULE.bazel.lock"), expected_lock).unwrap();

    let runner = Arc::new(ScriptedLockRunner {
        base_files: HashMap::from([("MODULE.bazel.lock".into(), Some("{\n  \"base\": true\n}\n".into()))]),
        regenerated: HashMap::from([("MODULE.bazel.lock".into(), Ok(expected_lock.into()))]),
        side_effect_on_cargo: None,
        calls: Mutex::new(Vec::new()),
    });
    let runner_for_factory = runner.clone();
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(move |base: &str| {
            let mut reg = ResolverRegistry::empty();
            reg.register(Box::new(
                inject::bazel_module_lock(runner_for_factory.clone()).with_base_revision(base.to_owned()),
            ));
            reg
        }),
        requests: Mutex::new(Vec::new()),
    });

    let before = json!({
        "merge_base_commit": {"sha": "old-main"},
        "files": [
            {
                "filename": "MODULE.bazel.lock",
                "status": "modified",
                "additions": 5,
                "deletions": 5,
                "sha": "002e0ef7d0c614a5f9153cf811e696a554aa143d"
            },
            {
                "filename": "tools/checkleft/src/http_retry.rs",
                "status": "modified",
                "additions": 1,
                "deletions": 1,
                "patch": "@@ -10 +10 @@\n-old_timeout()\n+new_timeout()"
            }
        ]
    });
    let after = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [
            {
                "filename": "tools/checkleft/src/http_retry.rs",
                "status": "modified",
                "additions": 1,
                "deletions": 1,
                "patch": "@@ -22 +22 @@\n-old_timeout()\n+new_timeout()"
            }
        ]
    });
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before,
        after,
        diffs: HashMap::from([(
            ("old-main".into(), "approved".into()),
            content_only_unified_diff("MODULE.bazel.lock"),
        )]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let model = NoopReviewer::new();

    let flag_off = run_gate(false, &fetcher, Some(verifier.clone()), &model).await.unwrap();
    assert_eq!(
        flag_off,
        Decision::NeedsReview("no complete text patch for MODULE.bazel.lock".into())
    );
    assert!(verifier.requests.lock().unwrap().is_empty());
    assert!(runner.calls.lock().unwrap().is_empty());

    let flag_on = run_gate(true, &fetcher, Some(verifier.clone()), &model).await.unwrap();
    assert!(
        matches!(&flag_on, Decision::Equivalent(detail) if detail.contains("MODULE.bazel.lock")),
        "expected Equivalent naming MODULE.bazel.lock, got {flag_on:?}"
    );
    let requests = verifier.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].merge_base, "new-main");
    assert_eq!(requests[0].repaired_head, "repaired");
    assert_eq!(requests[0].lockfiles, vec!["MODULE.bazel.lock".to_owned()]);
    assert!(model.calls.lock().unwrap().is_empty());
}

/// A hand-edited lockfile whose committed content differs from regeneration is
/// blocked with a reason naming the lockfile and differing line, and the
/// workspace file is restored clean.
#[tokio::test]
async fn hand_edited_lockfile_is_blocked_with_specific_file_and_line_reason() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("MODULE.bazel"),
        "rules_rust = use_extension(\"@rules_rs//rs:rules_rust.bzl\", \"rules_rust\")\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let hand_edited_cargo =
        "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.228\"\nchecksum = \"000000_hand_edited\"\n";
    let regenerated_cargo =
        "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.228\"\nchecksum = \"9f8e7d_canonical\"\n";
    std::fs::write(ws.path().join("Cargo.lock"), hand_edited_cargo).unwrap();

    let runner = Arc::new(ScriptedLockRunner {
        base_files: HashMap::from([("Cargo.lock".into(), Some("version = 4\n".into()))]),
        regenerated: HashMap::from([("Cargo.lock".into(), Ok(regenerated_cargo.into()))]),
        side_effect_on_cargo: None,
        calls: Mutex::new(Vec::new()),
    });
    let runner_for_factory = runner.clone();
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(move |base: &str| {
            let mut reg = ResolverRegistry::empty();
            reg.register(Box::new(
                inject::cargo_lock(runner_for_factory.clone()).with_base_revision(base.to_owned()),
            ));
            reg
        }),
        requests: Mutex::new(Vec::new()),
    });

    let before = json!({
        "merge_base_commit": {"sha": "old-main"},
        "files": [{
            "filename": "Cargo.lock",
            "status": "modified",
            "additions": 1,
            "deletions": 1,
            "patch": "@@ -6 +6 @@\n-checksum = \"old\"\n+checksum = \"9f8e7d_canonical\""
        }]
    });
    let after = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [{
            "filename": "Cargo.lock",
            "status": "modified",
            "additions": 1,
            "deletions": 1,
            "patch": "@@ -6 +6 @@\n-checksum = \"old\"\n+checksum = \"000000_hand_edited\""
        }]
    });
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before,
        after,
        diffs: HashMap::new(),
        diff_requests: Mutex::new(Vec::new()),
    };

    let verdict = run_gate(true, &fetcher, Some(verifier.clone()), &NoopReviewer::new())
        .await
        .unwrap();
    let Decision::NeedsReview(reason) = verdict else {
        panic!("hand-edited lockfile must block merge, got {verdict:?}");
    };
    assert!(reason.contains("Cargo.lock"), "reason must name Cargo.lock: {reason}");
    assert!(
        reason.contains("line 6"),
        "reason must identify differing line: {reason}"
    );
    assert!(
        reason.contains("000000_hand_edited"),
        "reason must show committed line: {reason}"
    );
    assert!(
        reason.contains("9f8e7d_canonical"),
        "reason must show regenerated line: {reason}"
    );

    // Verify Bazel's hermetic Cargo wrapper was invoked because MODULE.bazel uses rules_rust.
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls[1].0, "bazel");
    assert_eq!(
        calls[1].1,
        vec![
            "run",
            "@rules_rust//tools/upstream_wrapper:cargo",
            "--",
            "update",
            "--workspace"
        ]
    );
    // Workspace file must be restored to its committed state so a leased cube workspace stays clean.
    assert_eq!(
        std::fs::read_to_string(ws.path().join("Cargo.lock")).unwrap(),
        hand_edited_cargo
    );
}

/// Pre-snapshot defense: if regenerating `Cargo.lock` via `bazel run` rewrites
/// `MODULE.bazel.lock` on disk as a side effect, a hand-edit in the committed
/// `MODULE.bazel.lock` is still caught because all target lockfiles are
/// snapshotted before any tool runs.
#[tokio::test]
async fn cargo_bazel_side_effect_cannot_mask_hand_edited_module_bazel_lock() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("MODULE.bazel"),
        "rules_rust = use_extension(\"@rules_rs//rs:rules_rust.bzl\", \"rules_rust\")\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let clean_cargo = "version = 4\n";
    let clean_bazel_lock = "{\n  \"lockFileVersion\": 28,\n  \"facts\": {}\n}\n";
    let tampered_bazel_lock = "{\n  \"lockFileVersion\": 28,\n  \"facts\": {\"tampered\": true}\n}\n";
    std::fs::write(ws.path().join("Cargo.lock"), clean_cargo).unwrap();
    std::fs::write(ws.path().join("MODULE.bazel.lock"), tampered_bazel_lock).unwrap();

    let runner = Arc::new(ScriptedLockRunner {
        base_files: HashMap::from([
            ("Cargo.lock".into(), Some(clean_cargo.into())),
            ("MODULE.bazel.lock".into(), Some(clean_bazel_lock.into())),
        ]),
        regenerated: HashMap::from([
            ("Cargo.lock".into(), Ok(clean_cargo.into())),
            ("MODULE.bazel.lock".into(), Ok(clean_bazel_lock.into())),
        ]),
        // Simulate `bazel run` rewriting MODULE.bazel.lock cleanly while updating Cargo.lock.
        side_effect_on_cargo: Some(("MODULE.bazel.lock".into(), clean_bazel_lock.into())),
        calls: Mutex::new(Vec::new()),
    });

    let mut reg = ResolverRegistry::empty();
    reg.register(Box::new(
        inject::cargo_lock(runner.clone()).with_base_revision("base".into()),
    ));
    reg.register(Box::new(
        inject::bazel_module_lock(runner.clone()).with_base_revision("base".into()),
    ));

    let outcome = verify_lockfiles_in_workspace(
        ws.path(),
        &reg,
        &["MODULE.bazel.lock".to_owned(), "Cargo.lock".to_owned()],
    )
    .await;
    match outcome {
        LockfileVerification::Rejected(reason) => {
            assert!(reason.contains("MODULE.bazel.lock"), "{reason}");
            assert!(reason.contains("tampered"), "{reason}");
        }
        other => panic!("expected Rejected on tampered MODULE.bazel.lock, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(ws.path().join("MODULE.bazel.lock")).unwrap(),
        tampered_bazel_lock
    );
}

/// When lockfile regeneration fails operationally, the gate blocks with
/// `Decision::NeedsReview` naming the lockfile and tool failure, and leaves
/// the workspace clean.
#[tokio::test]
async fn regeneration_failure_blocks_with_file_and_tool_reason() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("MODULE.bazel"), "module(name = \"mono\")\n").unwrap();
    let committed = "{\n  \"lockFileVersion\": 28\n}\n";
    std::fs::write(ws.path().join("MODULE.bazel.lock"), committed).unwrap();

    let runner = Arc::new(ScriptedLockRunner {
        base_files: HashMap::from([("MODULE.bazel.lock".into(), Some(committed.into()))]),
        regenerated: HashMap::from([(
            "MODULE.bazel.lock".into(),
            Err("ERROR: GhosttyKit.xcframework missing in workspace".into()),
        )]),
        side_effect_on_cargo: None,
        calls: Mutex::new(Vec::new()),
    });
    let runner_for_factory = runner;
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(move |base: &str| {
            let mut reg = ResolverRegistry::empty();
            reg.register(Box::new(
                inject::bazel_module_lock(runner_for_factory.clone()).with_base_revision(base.to_owned()),
            ));
            reg
        }),
        requests: Mutex::new(Vec::new()),
    });

    let patchless_lock = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [{
            "filename": "MODULE.bazel.lock",
            "status": "modified",
            "additions": 10,
            "deletions": 10,
            "sha": "blob-123"
        }]
    });
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: patchless_lock.clone(),
        after: patchless_lock,
        diffs: HashMap::new(),
        diff_requests: Mutex::new(Vec::new()),
    };

    let verdict = run_gate(true, &fetcher, Some(verifier.clone()), &NoopReviewer::new())
        .await
        .unwrap();
    let Decision::NeedsReview(reason) = verdict else {
        panic!("regeneration failure must block merge, got {verdict:?}");
    };
    assert!(reason.contains("MODULE.bazel.lock"), "{reason}");
    assert!(reason.contains("GhosttyKit.xcframework"), "{reason}");
    assert_eq!(
        std::fs::read_to_string(ws.path().join("MODULE.bazel.lock")).unwrap(),
        committed
    );
}

/// Runtime flag toggling and semantic review co-existence: when both a lockfile
/// (`pnpm-lock.yaml`) and a Rust source file change across the repair, verified
/// lockfiles stay out of the oversized patch budget while the model still
/// reviews the source change, and flipping the flag at runtime switches back to
/// today's block immediately.
#[tokio::test]
async fn verified_package_lockfile_combines_with_semantic_review_and_runtime_flag_flip() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("package.json"), "{\"name\":\"web\"}\n").unwrap();
    let lock_body = "lockfileVersion: '9.0'\npackages: {}\n";
    std::fs::write(ws.path().join("pnpm-lock.yaml"), lock_body).unwrap();

    let runner = Arc::new(ScriptedLockRunner {
        base_files: HashMap::from([("pnpm-lock.yaml".into(), Some("lockfileVersion: '9.0'\n".into()))]),
        regenerated: HashMap::from([("pnpm-lock.yaml".into(), Ok(lock_body.into()))]),
        side_effect_on_cargo: None,
        calls: Mutex::new(Vec::new()),
    });
    let runner_for_factory = runner;
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(move |base: &str| {
            let mut reg = ResolverRegistry::empty();
            reg.register(Box::new(
                inject::generated_lock(runner_for_factory.clone()).with_base_revision(base.to_owned()),
            ));
            reg
        }),
        requests: Mutex::new(Vec::new()),
    });

    let before = json!({
        "merge_base_commit": {"sha": "old-main"},
        "files": [
            {
                "filename": "pnpm-lock.yaml",
                "status": "modified",
                "additions": 400,
                "deletions": 350,
                "sha": "pnpm-before"
            },
            {
                "filename": "src/lib.rs",
                "status": "modified",
                "additions": 1,
                "deletions": 1,
                "patch": "@@ -1 +1 @@\n-run(a)\n+run(a, b)"
            }
        ]
    });
    let after = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [
            {
                "filename": "pnpm-lock.yaml",
                "status": "modified",
                "additions": 420,
                "deletions": 360,
                "sha": "pnpm-after"
            },
            {
                "filename": "src/lib.rs",
                "status": "modified",
                "additions": 1,
                "deletions": 1,
                "patch": "@@ -5 +5 @@\n-run(Context { a })\n+run(Context { a, b })"
            }
        ]
    });
    let fetcher = DualFetcher {
        metadata: pr_metadata(2),
        before,
        after,
        diffs: HashMap::from([
            (
                ("old-main".into(), "approved".into()),
                content_only_unified_diff("pnpm-lock.yaml"),
            ),
            (
                ("new-main".into(), "repaired".into()),
                content_only_unified_diff("pnpm-lock.yaml"),
            ),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let model = CannedReviewer {
        reply: Reply {
            decision: Verdict::Equivalent,
            verdict: "Adapts call to Context struct while keeping b.".into(),
            differences: vec![],
            primary_concern: String::new(),
            files: vec!["src/lib.rs".into(), "pnpm-lock.yaml".into()],
        },
        prompts: Mutex::new(Vec::new()),
    };

    let flag = Arc::new(AtomicBool::new(true));
    let flag_for_live = flag.clone();
    let live = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(move || flag_for_live.load(Ordering::SeqCst))
        .with_lockfile_verifier(verifier);
    let decision = match live
        .comparison_with(
            &fetcher,
            "https://github.com/spinyfin/mono/pull/3839",
            "approved",
            "repaired",
        )
        .await
    {
        Ok(comparison) => assess_comparison(&comparison, &model).await.unwrap(),
        Err(err) => from_source_error(err).unwrap(),
    };
    assert_eq!(
        decision,
        Decision::Equivalent("Adapts call to Context struct while keeping b. (src/lib.rs, pnpm-lock.yaml)".into())
    );
    assert_eq!(model.prompts.lock().unwrap().len(), 1);
    assert!(model.prompts.lock().unwrap()[0].contains("verified_lockfiles"));
    let comparison = live
        .comparison_with(
            &fetcher,
            "https://github.com/spinyfin/mono/pull/3839",
            "approved",
            "repaired",
        )
        .await
        .unwrap();
    let note = ending::explanation(
        boss_protocol::MergeRequestEndReason::OutsideScope,
        vec!["src/lib.rs".into()],
        &comparison,
        "Review the repair".into(),
    );
    let evidence = note.comparison.unwrap();
    let generated = evidence
        .files
        .iter()
        .find(|file| file.file == "pnpm-lock.yaml")
        .unwrap();
    assert!(generated.approved_patch.contains("Content identity:"));
    assert!(generated.repaired_patch.contains("Content identity:"));
    assert!(!serde_json::to_string(&comparison).unwrap().contains("verified_patches"));

    flag.store(false, Ordering::SeqCst);
    let off_decision = match live
        .comparison_with(
            &fetcher,
            "https://github.com/spinyfin/mono/pull/3839",
            "approved",
            "repaired",
        )
        .await
    {
        Ok(comparison) => assess_comparison(&comparison, &model).await.unwrap(),
        Err(err) => from_source_error(err).unwrap(),
    };
    assert_eq!(
        off_decision,
        Decision::NeedsReview("no complete text patch for pnpm-lock.yaml".into())
    );
}

/// Ordinary large text files whose `files[].patch` GitHub omitted in JSON
/// compare receive complete validated patches from
/// `Accept: application/vnd.github.diff`, including hunk lines containing
/// literal `diff --git ` text; mode-changed and truncated diffs still fail closed.
#[tokio::test]
async fn ordinary_large_text_files_recover_complete_patches_from_unified_diff_and_fail_closed_when_unsafe() {
    let patchless = |base: &str, sha: &str| {
        json!({
            "merge_base_commit": {"sha": base},
            "files": [{
                "filename": "fixtures/large_golden.txt",
                "status": "modified",
                "additions": 2,
                "deletions": 1,
                "sha": sha
            }]
        })
    };
    let unified = concat!(
        "diff --git a/fixtures/large_golden.txt b/fixtures/large_golden.txt\n",
        "index 1111111..2222222 100644\n",
        "--- a/fixtures/large_golden.txt\n",
        "+++ b/fixtures/large_golden.txt\n",
        "@@ -5000,3 +5000,4 @@ header\n",
        " context before\n",
        "-old golden line\n",
        "+new golden line\n",
        "+diff --git a/spoofed.rs b/spoofed.rs\n",
        " context after\n",
    );

    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: patchless("old-main", "sha-before"),
        after: patchless("new-main", "sha-after"),
        diffs: HashMap::from([
            (("old-main".into(), "approved".into()), unified.into()),
            (("new-main".into(), "repaired".into()), unified.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let model = NoopReviewer::new();
    let verdict = run_gate(true, &fetcher, None, &model).await.unwrap();
    assert_eq!(
        verdict,
        Decision::Equivalent("The PR's changes are unchanged after rebasing onto main.".into())
    );
    assert_eq!(fetcher.diff_requests.lock().unwrap().len(), 2);

    // Truncated unified diff (line count mismatch against JSON inventory) fails closed.
    let truncated_diff = "\
diff --git a/fixtures/large_golden.txt b/fixtures/large_golden.txt\n\
--- a/fixtures/large_golden.txt\n\
+++ b/fixtures/large_golden.txt\n\
@@ -5000,1 +5000,1 @@\n\
-old golden line\n\
+new golden line\n";
    let truncated_fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: patchless("old-main", "sha-before"),
        after: patchless("new-main", "sha-after"),
        diffs: HashMap::from([
            (("old-main".into(), "approved".into()), truncated_diff.into()),
            (("new-main".into(), "repaired".into()), truncated_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    assert!(matches!(
        run_gate(true, &truncated_fetcher, None, &model).await.unwrap(),
        Decision::NeedsReview(detail) if detail.contains("invalid or truncated")
    ));

    // Mode change on a patchless file fails closed instead of dropping mode evidence.
    let mode_diff = format!(
        "diff --git a/fixtures/large_golden.txt b/fixtures/large_golden.txt\n\
old mode 100644\n\
new mode 100755\n\
{}",
        unified
            .strip_prefix("diff --git a/fixtures/large_golden.txt b/fixtures/large_golden.txt\n")
            .unwrap()
    );
    let mode_fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: patchless("old-main", "sha-before"),
        after: patchless("new-main", "sha-after"),
        diffs: HashMap::from([
            (("old-main".into(), "approved".into()), mode_diff.clone()),
            (("new-main".into(), "repaired".into()), mode_diff),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    assert!(matches!(
        run_gate(true, &mode_fetcher, None, &model).await.unwrap(),
        Decision::NeedsReview(detail) if detail.contains("file mode changed")
    ));

    // The explicit binary marker also applies when inventory line counts are nonzero.
    // Changed blobs reach the model; an unavailable reviewer retains per-file evidence.
    let binary_diff = "diff --git a/fixtures/large_golden.txt b/fixtures/large_golden.txt\nBinary files a/fixtures/large_golden.txt and b/fixtures/large_golden.txt differ\n";
    let binary_fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: patchless("old-main", "sha-before"),
        after: patchless("new-main", "sha-after"),
        diffs: HashMap::from([
            (("old-main".into(), "approved".into()), binary_diff.into()),
            (("new-main".into(), "repaired".into()), binary_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let Decision::StructuredNeedsReview(review) = run_gate(true, &binary_fetcher, None, &model).await.unwrap() else {
        panic!("changed binary must reach semantic review");
    };
    assert!(review.items.iter().any(|item| item.file == "fixtures/large_golden.txt"));
    assert!(review.detail.contains("Binary change"));
}

/// Git always emits `new file mode` / `deleted file mode` for added and
/// removed files. Regular-file modes still recover complete patches from
/// `Accept: application/vnd.github.diff`; a non-regular mode fails closed.
#[tokio::test]
async fn added_and_removed_large_text_files_recover_from_unified_diff_regular_modes_only() {
    let model = NoopReviewer::new();
    let added_json = |base: &str, sha: &str| {
        json!({
            "merge_base_commit": {"sha": base},
            "files": [{
                "filename": "fixtures/large_golden.txt",
                "status": "added",
                "additions": 2,
                "deletions": 0,
                "sha": sha
            }]
        })
    };
    let added_diff = concat!(
        "diff --git a/fixtures/large_golden.txt b/fixtures/large_golden.txt\n",
        "new file mode 100644\n",
        "index 0000000..2222222\n",
        "--- /dev/null\n",
        "+++ b/fixtures/large_golden.txt\n",
        "@@ -0,0 +1,2 @@\n",
        "+new golden line\n",
        "+diff --git a/spoofed.rs b/spoofed.rs\n",
    );
    let added_fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: added_json("old-main", "sha-before"),
        after: added_json("new-main", "sha-after"),
        diffs: HashMap::from([
            (("old-main".into(), "approved".into()), added_diff.into()),
            (("new-main".into(), "repaired".into()), added_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    assert_eq!(
        run_gate(true, &added_fetcher, None, &model).await.unwrap(),
        Decision::Equivalent("The PR's changes are unchanged after rebasing onto main.".into())
    );

    let removed_json = |base: &str, sha: &str| {
        json!({
            "merge_base_commit": {"sha": base},
            "files": [{
                "filename": "fixtures/large_golden.txt",
                "status": "removed",
                "additions": 0,
                "deletions": 2,
                "sha": sha
            }]
        })
    };
    let removed_diff = concat!(
        "diff --git a/fixtures/large_golden.txt b/fixtures/large_golden.txt\n",
        "deleted file mode 100644\n",
        "index 1111111..0000000\n",
        "--- a/fixtures/large_golden.txt\n",
        "+++ /dev/null\n",
        "@@ -1,2 +0,0 @@\n",
        "-old golden line\n",
        "-diff --git a/spoofed.rs b/spoofed.rs\n",
    );
    let removed_fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: removed_json("old-main", "sha-before"),
        after: removed_json("new-main", "sha-after"),
        diffs: HashMap::from([
            (("old-main".into(), "approved".into()), removed_diff.into()),
            (("new-main".into(), "repaired".into()), removed_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    assert_eq!(
        run_gate(true, &removed_fetcher, None, &model).await.unwrap(),
        Decision::Equivalent("The PR's changes are unchanged after rebasing onto main.".into())
    );

    let symlink_diff = concat!(
        "diff --git a/fixtures/large_golden.txt b/fixtures/large_golden.txt\n",
        "new file mode 120000\n",
        "index 0000000..2222222\n",
        "--- /dev/null\n",
        "+++ b/fixtures/large_golden.txt\n",
        "@@ -0,0 +1,2 @@\n",
        "+new golden line\n",
        "+diff --git a/spoofed.rs b/spoofed.rs\n",
    );
    let symlink_fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: added_json("old-main", "sha-before"),
        after: added_json("new-main", "sha-after"),
        diffs: HashMap::from([
            (("old-main".into(), "approved".into()), symlink_diff.into()),
            (("new-main".into(), "repaired".into()), symlink_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    assert!(matches!(
        run_gate(true, &symlink_fetcher, None, &model).await.unwrap(),
        Decision::NeedsReview(detail) if detail.contains("file mode changed")
    ));
}

/// Security / fail-closed check: a rename into `MODULE.bazel.lock` must never
/// be treated as an eligible generated lockfile regeneration.
#[tokio::test]
async fn rename_into_lockfile_path_is_never_treated_as_generated_lockfile() {
    let renamed = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [{
            "filename": "MODULE.bazel.lock",
            "previous_filename": "src/sneaky.rs",
            "status": "renamed",
            "additions": 0,
            "deletions": 0,
            "sha": "blob-sha"
        }]
    });
    let rename_diff = "\
diff --git a/src/sneaky.rs b/MODULE.bazel.lock
similarity index 100%
rename from src/sneaky.rs
rename to MODULE.bazel.lock
";
    let ws = tempfile::tempdir().unwrap();
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(|_| ResolverRegistry::empty()),
        requests: Mutex::new(Vec::new()),
    });
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: renamed.clone(),
        after: renamed,
        diffs: HashMap::from([
            (("new-main".into(), "approved".into()), rename_diff.into()),
            (("new-main".into(), "repaired".into()), rename_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let verdict = run_gate(true, &fetcher, Some(verifier.clone()), &NoopReviewer::new())
        .await
        .unwrap();
    assert!(
        matches!(verdict, Decision::Equivalent(_)),
        "a rename into a lockfile path is compared as a rename, not regenerated: {verdict:?}"
    );
    assert!(verifier.requests.lock().unwrap().is_empty());
}

/// Security / fail-closed check: a repair that introduces a rename of a source
/// file onto a lockfile path (`src/sneaky.rs -> MODULE.bazel.lock`) must never
/// be filtered out of authored comparison as an eligible generated lockfile.
#[tokio::test]
async fn repair_only_rename_into_lockfile_path_is_never_filtered_out() {
    let before = json!({
        "merge_base_commit": {"sha": "old-main"},
        "files": [{
            "filename": "src/lib.rs",
            "status": "modified",
            "additions": 1,
            "deletions": 1,
            "patch": "@@ -1 +1 @@\n-old\n+approved"
        }]
    });
    let after = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [
            {
                "filename": "src/lib.rs",
                "status": "modified",
                "additions": 1,
                "deletions": 1,
                "patch": "@@ -1 +1 @@\n-old\n+approved"
            },
            {
                "filename": "MODULE.bazel.lock",
                "previous_filename": "src/sneaky.rs",
                "status": "renamed",
                "additions": 0,
                "deletions": 0,
                "sha": "sneaky-blob"
            }
        ]
    });
    let rename_diff = "\
diff --git a/src/sneaky.rs b/MODULE.bazel.lock
similarity index 100%
rename from src/sneaky.rs
rename to MODULE.bazel.lock
";
    let ws = tempfile::tempdir().unwrap();
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(|_| ResolverRegistry::empty()),
        requests: Mutex::new(Vec::new()),
    });
    let fetcher = DualFetcher {
        metadata: pr_metadata(2),
        before,
        after,
        diffs: HashMap::from([(("new-main".into(), "repaired".into()), rename_diff.into())]),
        diff_requests: Mutex::new(Vec::new()),
    };
    for lockfile_verification in [false, true] {
        let model = NoopReviewer::new();
        let verdict = run_gate(lockfile_verification, &fetcher, Some(verifier.clone()), &model)
            .await
            .unwrap();
        assert!(
            matches!(verdict, Decision::StructuredNeedsReview(ref review) if review.items.iter().any(|i| i.file == "MODULE.bazel.lock")),
            "repair-only rename onto MODULE.bazel.lock must not pass as Equivalent (flag={lockfile_verification}): {verdict:?}"
        );
        assert!(!model.calls.lock().unwrap().is_empty());
    }
    assert!(verifier.requests.lock().unwrap().is_empty());
}

/// A mode-only lockfile change regenerates equal bytes and still blocks:
/// content equality is not file-mode evidence.
#[tokio::test]
async fn mode_only_lockfile_change_regenerates_equal_and_still_blocks() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let lock_body = "version = 4\n";
    std::fs::write(ws.path().join("Cargo.lock"), lock_body).unwrap();

    let runner = Arc::new(ScriptedLockRunner {
        base_files: HashMap::from([("Cargo.lock".into(), Some(lock_body.into()))]),
        regenerated: HashMap::from([("Cargo.lock".into(), Ok(lock_body.into()))]),
        side_effect_on_cargo: None,
        calls: Mutex::new(Vec::new()),
    });
    let runner_for_factory = runner;
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(move |base: &str| {
            let mut reg = ResolverRegistry::empty();
            reg.register(Box::new(
                inject::cargo_lock(runner_for_factory.clone()).with_base_revision(base.to_owned()),
            ));
            reg
        }),
        requests: Mutex::new(Vec::new()),
    });

    let mode_only = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [{
            "filename": "Cargo.lock",
            "status": "modified",
            "additions": 0,
            "deletions": 0,
            "sha": "lock-blob"
        }]
    });
    let mode_diff = "\
diff --git a/Cargo.lock b/Cargo.lock\n\
old mode 100644\n\
new mode 100755\n";
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: mode_only.clone(),
        after: mode_only,
        diffs: HashMap::from([
            (("new-main".into(), "approved".into()), mode_diff.into()),
            (("new-main".into(), "repaired".into()), mode_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let verdict = run_gate(true, &fetcher, Some(verifier.clone()), &NoopReviewer::new())
        .await
        .unwrap();
    assert!(
        matches!(verdict, Decision::NeedsReview(ref detail) if detail.contains("file mode changed") && detail.contains("Cargo.lock")),
        "mode-only lockfile change must fail closed, got {verdict:?}"
    );
    assert_eq!(verifier.requests.lock().unwrap().len(), 1);
}

/// A patchless lockfile with non-zero additions/deletions that also flips
/// file mode still blocks: byte-equal regeneration is not mode evidence, and
/// the independent check must consult unified-diff headers for every
/// patchless lockfile, not only the 0/0 shape.
#[tokio::test]
async fn patchless_lockfile_with_content_and_mode_change_still_blocks() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let lock_body = "version = 4\n";
    std::fs::write(ws.path().join("Cargo.lock"), lock_body).unwrap();

    let runner = Arc::new(ScriptedLockRunner {
        base_files: HashMap::from([("Cargo.lock".into(), Some(lock_body.into()))]),
        regenerated: HashMap::from([("Cargo.lock".into(), Ok(lock_body.into()))]),
        side_effect_on_cargo: None,
        calls: Mutex::new(Vec::new()),
    });
    let runner_for_factory = runner;
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(move |base: &str| {
            let mut reg = ResolverRegistry::empty();
            reg.register(Box::new(
                inject::cargo_lock(runner_for_factory.clone()).with_base_revision(base.to_owned()),
            ));
            reg
        }),
        requests: Mutex::new(Vec::new()),
    });

    let patchless_content = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [{
            "filename": "Cargo.lock",
            "status": "modified",
            "additions": 5,
            "deletions": 5,
            "sha": "lock-blob"
        }]
    });
    let mode_and_content_diff = "\
diff --git a/Cargo.lock b/Cargo.lock\n\
old mode 100644\n\
new mode 100755\n\
--- a/Cargo.lock\n\
+++ b/Cargo.lock\n\
@@ -1,5 +1,5 @@\n\
-a\n\
-b\n\
-c\n\
-d\n\
-e\n\
+f\n\
+g\n\
+h\n\
+i\n\
+j\n";
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: patchless_content.clone(),
        after: patchless_content,
        diffs: HashMap::from([
            (("new-main".into(), "approved".into()), mode_and_content_diff.into()),
            (("new-main".into(), "repaired".into()), mode_and_content_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let verdict = run_gate(true, &fetcher, Some(verifier.clone()), &NoopReviewer::new())
        .await
        .unwrap();
    assert!(
        matches!(verdict, Decision::NeedsReview(ref detail) if detail.contains("file mode changed") && detail.contains("Cargo.lock")),
        "patchless lockfile with content and mode change must fail closed, got {verdict:?}"
    );
    assert_eq!(verifier.requests.lock().unwrap().len(), 1);
}

/// An unreachable remote-execution endpoint is a retryable infrastructure
/// failure, not a human review block.
#[tokio::test]
async fn remote_execution_outage_is_transient_not_rejected() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("MODULE.bazel"), "module(name = \"mono\")\n").unwrap();
    let committed = "{\n  \"lockFileVersion\": 28\n}\n";
    std::fs::write(ws.path().join("MODULE.bazel.lock"), committed).unwrap();

    let runner = Arc::new(ScriptedLockRunner {
        base_files: HashMap::from([("MODULE.bazel.lock".into(), Some(committed.into()))]),
        regenerated: HashMap::from([(
            "MODULE.bazel.lock".into(),
            Err("Failed to query remote execution capabilities: UNAVAILABLE: channel closed".into()),
        )]),
        side_effect_on_cargo: None,
        calls: Mutex::new(Vec::new()),
    });
    let runner_for_factory = runner;
    let verifier = Arc::new(WorkspaceBackedVerifier {
        workspace_path: ws.path().to_path_buf(),
        resolvers: Arc::new(move |base: &str| {
            let mut reg = ResolverRegistry::empty();
            reg.register(Box::new(
                inject::bazel_module_lock(runner_for_factory.clone()).with_base_revision(base.to_owned()),
            ));
            reg
        }),
        requests: Mutex::new(Vec::new()),
    });
    let patchless_lock = json!({
        "merge_base_commit": {"sha": "new-main"},
        "files": [{
            "filename": "MODULE.bazel.lock",
            "status": "modified",
            "additions": 10,
            "deletions": 10,
            "sha": "blob-123"
        }]
    });
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: patchless_lock.clone(),
        after: patchless_lock,
        diffs: HashMap::new(),
        diff_requests: Mutex::new(Vec::new()),
    };
    let result = run_gate(true, &fetcher, Some(verifier), &NoopReviewer::new()).await;
    match result {
        Err(TransientFailure(detail)) => {
            assert!(detail.contains("MODULE.bazel.lock"), "{detail}");
            assert!(detail.contains("remote execution"), "{detail}");
        }
        other => panic!("infrastructure failure must be Transient, got {other:?}"),
    }
}

#[test]
fn restore_committed_reports_failure_when_write_is_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("Cargo.lock");
    std::fs::create_dir(&lock).unwrap();
    let mut committed = std::collections::BTreeMap::new();
    committed.insert("Cargo.lock".to_owned(), Some(b"version = 4\n".to_vec()));
    assert!(!super::lockfile::restore_committed(dir.path(), &committed));
}

#[tokio::test]
async fn review_fix_lockfile_only_revision_requires_positive_verification() {
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: json!({"merge_base_commit": {"sha": "main"}, "files": [{
            "filename": "Cargo.lock", "status": "modified", "additions": 1, "deletions": 1,
            "patch": "@@ -1 +1 @@\n-old\n+approved"
        }]}),
        after: json!({"merge_base_commit": {"sha": "main"}, "files": [{
            "filename": "Cargo.lock", "status": "modified", "additions": 1, "deletions": 1,
            "patch": "@@ -1 +1 @@\n-old\n+changed"
        }]}),
        diffs: HashMap::new(),
        diff_requests: Mutex::new(Vec::new()),
    };
    let context = ReviewFixContext {
        finding_files: vec!["Cargo.lock".into()],
        finding_summaries: vec![],
    };
    let reviewer = NoopReviewer::new();
    for enabled in [false, true] {
        // No verifier is installed: test both the disabled flag and the
        // enabled-but-unavailable verifier through the production loader.
        let live = LiveRepairReview::new()
            .with_workspace_snapshots_enabled(|| false)
            .with_lockfile_verification_enabled(move || enabled);
        let result = match live
            .comparison_with(
                &fetcher,
                "https://github.com/spinyfin/mono/pull/3839",
                "approved",
                "repaired",
            )
            .await
        {
            Ok(comparison) => review_fix::assess_review_fix_comparison(&comparison, &context, &reviewer)
                .await
                .unwrap(),
            Err(error) => from_source_error(error).unwrap(),
        };
        assert!(!matches!(result, Decision::Equivalent(_)), "{result:?}");
    }
    assert!(reviewer.calls.lock().unwrap().is_empty());
}
