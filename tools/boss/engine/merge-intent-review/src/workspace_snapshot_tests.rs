use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct Snapshot(Result<String, SourceError>);

#[async_trait]
impl MainSnapshotSource for Snapshot {
    async fn snapshot(&self, request: &SnapshotRequest<'_>) -> Result<String, SourceError> {
        assert_eq!((request.base, request.head), ("old-main", "incorporated-main"));
        self.0.clone()
    }
}

struct Fetcher;

#[async_trait]
impl SourceFetcher for Fetcher {
    async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(1)
            .title("Rebased feature")
            .base_repository("acme/repo")
            .head_repository("acme/repo")
            .head_ref_name("feature")
            .base_sha("later-main")
            .head_sha("repaired")
            .changed_files(0)
            .build())
    }

    async fn compare(&self, _: &str, _: &str, head: &str) -> Result<Value, SourceError> {
        match head {
            "approved" => Ok(json!({"merge_base_commit":{"sha":"old-main"},"files":[{
                "filename":"feature.rs","status":"modified","additions":1,"deletions":1,
                "patch":"@@ -1 +1 @@\n-old\n+approved"
            }]})),
            "repaired" => Ok(json!({"merge_base_commit":{"sha":"incorporated-main"},"files":[]})),
            _ => Err(SourceError::Incomplete("recorded compare response is truncated".into())),
        }
    }
}

fn live(snapshot: Result<String, SourceError>) -> LiveRepairReview {
    LiveRepairReview::new()
        .with_lockfile_verification_enabled(|| false)
        .with_main_snapshot_source(Arc::new(Snapshot(snapshot)))
}

async fn assess(review: &LiveRepairReview) -> Decision {
    review
        .assess_for_ready_with(&Fetcher, "url", "approved", "repaired", &RepairReviewContext::default())
        .await
        .unwrap()
}

#[tokio::test]
async fn workspace_evidence_survives_truncated_compare_and_runtime_switch_restores_legacy() {
    let enabled = Arc::new(AtomicBool::new(true));
    let flag = enabled.clone();
    let mut diff = String::new();
    for index in 0..400 {
        diff.push_str(&format!("diff --git a/unrelated/{index} b/unrelated/{index}\n--- a/unrelated/{index}\n+++ b/unrelated/{index}\n@@ -1 +1 @@\n-before\n+after\n"));
    }
    diff.push_str(
        "diff --git a/feature.rs b/feature.rs\n--- a/feature.rs\n+++ b/feature.rs\n@@ -1 +1 @@\n-old\n+approved\n",
    );
    let review = live(Ok(diff)).with_workspace_snapshots_enabled(move || flag.load(Ordering::SeqCst));
    assert!(matches!(assess(&review).await, Decision::Equivalent(_)));
    enabled.store(false, Ordering::SeqCst);
    assert!(matches!(assess(&review).await, Decision::AwaitingMainSnapshot(detail) if detail.contains("truncated")));
}

#[tokio::test]
async fn deterministic_snapshot_failures_are_permanent_and_network_failures_retry() {
    for error in [
        SourceError::Incomplete("missing object".into()),
        SourceError::Incomplete("invalid or truncated unified patch".into()),
    ] {
        assert!(matches!(
            assess(&live(Err(error))).await,
            Decision::CannotVerifyRebase(_)
        ));
    }
    let truncated = "diff --git a/feature.rs b/feature.rs\n--- a/feature.rs\n+++ b/feature.rs\n@@ -1 +1 @@\n-old\n";
    assert!(matches!(
        assess(&live(Ok(truncated.into()))).await,
        Decision::CannotVerifyRebase(_)
    ));
    assert!(matches!(
        assess(&live(Err(SourceError::Fetch("503".into())))).await,
        Decision::AwaitingMainSnapshot(_)
    ));
}

fn git(path: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(path)
        .args([
            "-c",
            "user.name=Snapshot test",
            "-c",
            "user.email=snapshot@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[tokio::test]
async fn real_objects_preserve_renames_binary_empty_and_embedded_patches() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    boss_engine_test_git::init_repo_with_branch(root, "main");
    std::fs::write(root.join("old.txt"), "preserved\n").unwrap();
    std::fs::write(root.join("binary.dat"), [0, 1, 2]).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "Baseline"]);
    let base = git(root, &["rev-parse", "HEAD"]);
    std::fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
    std::fs::write(root.join("binary.dat"), [0, 3, 4]).unwrap();
    std::fs::write(root.join("added.dat"), [0, 5, 6]).unwrap();
    std::fs::write(root.join("empty.txt"), "").unwrap();
    let embedded = "diff --git a/nested b/nested\n--- a/nested\n+++ b/nested\n@@ -1 +1 @@\n-old\n+new\n";
    std::fs::write(root.join("change.patch"), embedded).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "Main changes"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    let paths: BTreeSet<&str> = ["old.txt", "binary.dat", "added.dat", "empty.txt", "change.patch"]
        .into_iter()
        .collect();
    let text = read_workspace_snapshot(root, &base, &head, &paths).await.unwrap();
    let snapshot = workspace_snapshot::parse_snapshot(&text, &base, &head, &paths).unwrap();
    let renamed = snapshot.files.iter().find(|file| file.path == "new.txt").unwrap();
    assert_eq!(renamed.previous_path.as_deref(), Some("old.txt"));
    assert!(renamed.evidence.pure_rename_verified);
    let binary = snapshot.files.iter().find(|file| file.path == "binary.dat").unwrap();
    assert!(binary.evidence.binary.is_some());
    assert_eq!(
        binary.evidence.blob_sha.as_deref(),
        Some(git(root, &["rev-parse", "HEAD:binary.dat"]).as_str())
    );
    assert!(
        snapshot
            .files
            .iter()
            .any(|file| file.path == "empty.txt" && file.patch.is_empty() && file.status == "added")
    );
    assert!(
        snapshot
            .files
            .iter()
            .any(|file| file.path == "added.dat" && file.evidence.binary.is_some() && file.status == "added")
    );
    assert!(
        snapshot
            .files
            .iter()
            .any(|file| file.path == "change.patch" && file.patch.contains("+@@ -1 +1 @@"))
    );
    assert!(matches!(
        read_workspace_snapshot(root, &head, &base, &paths).await,
        Err(SourceError::Incomplete(_))
    ));
    assert!(matches!(
        read_workspace_snapshot(root, &"0".repeat(40), &head, &paths).await,
        Err(SourceError::Incomplete(_))
    ));
}

#[tokio::test]
async fn unrelated_spaced_typechange_and_non_utf8_files_do_not_break_relevant_spaced_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    boss_engine_test_git::init_repo_with_branch(root, "main");
    std::fs::create_dir_all(root.join("dir with spaces")).unwrap();
    std::fs::write(root.join("dir with spaces/my file.txt"), "old\n").unwrap();
    std::fs::write(root.join("dir with spaces/old name.txt"), "same content\n").unwrap();
    std::fs::write(root.join("unrelated spaced file.txt"), "a\n").unwrap();
    std::fs::write(root.join("unrelated-typechange.txt"), "regular\n").unwrap();
    std::fs::write(root.join("unrelated-latin1.txt"), b"cafe\xe9\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "Baseline"]);
    let base = git(root, &["rev-parse", "HEAD"]);

    // Relevant spaced modification + spaced pure rename.
    std::fs::write(root.join("dir with spaces/my file.txt"), "new\n").unwrap();
    std::fs::rename(
        root.join("dir with spaces/old name.txt"),
        root.join("dir with spaces/new name.txt"),
    )
    .unwrap();
    // Unrelated spaced file, unrelated typechange (regular -> symlink), unrelated non-UTF-8 text.
    std::fs::write(root.join("unrelated spaced file.txt"), "b\n").unwrap();
    std::fs::remove_file(root.join("unrelated-typechange.txt")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("unrelated spaced file.txt", root.join("unrelated-typechange.txt")).unwrap();
    std::fs::write(root.join("unrelated-latin1.txt"), b"caf\xe9 updated\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "Main with tricky unrelated and spaced files"]);
    let head = git(root, &["rev-parse", "HEAD"]);

    let paths: BTreeSet<&str> = ["dir with spaces/my file.txt", "dir with spaces/old name.txt"]
        .into_iter()
        .collect();
    let text = read_workspace_snapshot(root, &base, &head, &paths).await.unwrap();
    let snapshot = workspace_snapshot::parse_snapshot(&text, &base, &head, &paths).unwrap();
    let modified = snapshot
        .files
        .iter()
        .find(|file| file.path == "dir with spaces/my file.txt")
        .unwrap();
    assert!(modified.patch.contains("+new"));
    assert_eq!(modified.evidence.blob_sha, None);
    let renamed = snapshot
        .files
        .iter()
        .find(|file| file.path == "dir with spaces/new name.txt")
        .unwrap();
    assert_eq!(renamed.previous_path.as_deref(), Some("dir with spaces/old name.txt"));
    assert!(renamed.evidence.pure_rename_verified);
    assert_eq!(snapshot.files.len(), 2);
}

#[tokio::test]
async fn real_git_full_index_snapshot_proves_absorbed_change_without_model_call() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    boss_engine_test_git::init_repo_with_branch(root, "main");
    std::fs::write(root.join("feature.rs"), "old\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "Old main"]);
    let base = git(root, &["rev-parse", "HEAD"]);
    std::fs::write(root.join("feature.rs"), "approved\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "Main absorbed PR change"]);
    let head = git(root, &["rev-parse", "HEAD"]);

    struct RealGitSource(std::path::PathBuf);
    #[async_trait]
    impl MainSnapshotSource for RealGitSource {
        async fn snapshot(&self, request: &SnapshotRequest<'_>) -> Result<String, SourceError> {
            read_workspace_snapshot(&self.0, request.base, request.head, request.paths).await
        }
    }
    struct RealShasFetcher {
        base: String,
        head: String,
    }
    #[async_trait]
    impl SourceFetcher for RealShasFetcher {
        async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
            Ok(boss_github::pr_files::PrComparisonMetadata::builder()
                .number(1)
                .title("Rebased feature")
                .base_repository("acme/repo")
                .head_repository("acme/repo")
                .head_ref_name("feature")
                .base_sha(&self.head)
                .head_sha("repaired")
                .changed_files(0)
                .build())
        }
        async fn compare(&self, _: &str, _: &str, head: &str) -> Result<Value, SourceError> {
            match head {
                "approved" => Ok(json!({"merge_base_commit":{"sha":self.base},"files":[{
                    "filename":"feature.rs","status":"modified","additions":1,"deletions":1,
                    "patch":"@@ -1 +1 @@\n-old\n+approved"
                }]})),
                "repaired" => Ok(json!({"merge_base_commit":{"sha":self.head},"files":[]})),
                _ => unreachable!(),
            }
        }
    }

    struct PanicReviewer;
    #[async_trait]
    impl SemanticReviewer for PanicReviewer {
        async fn review(&self, _: String) -> StructuredCallOutcome<Reply> {
            panic!("real git snapshot with --full-index must prove equivalence without calling the model");
        }
    }

    let review = LiveRepairReview::new()
        .with_lockfile_verification_enabled(|| false)
        .with_main_snapshot_source(Arc::new(RealGitSource(root.to_path_buf())));
    let decision = review
        .assess_for_ready_with_reviewer(
            &RealShasFetcher { base, head },
            &PanicReviewer,
            "url",
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "{decision:?}");
}

#[tokio::test]
async fn same_merge_base_skips_workspace_snapshot_source() {
    struct PanicSnapshotSource;
    #[async_trait]
    impl MainSnapshotSource for PanicSnapshotSource {
        async fn snapshot(&self, _: &SnapshotRequest<'_>) -> Result<String, SourceError> {
            panic!("workspace snapshot source must not be called when main did not move");
        }
    }
    struct SameBaseFetcher;
    #[async_trait]
    impl SourceFetcher for SameBaseFetcher {
        async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
            Ok(boss_github::pr_files::PrComparisonMetadata::builder()
                .number(1)
                .title("CI fix without rebase")
                .base_repository("acme/repo")
                .head_repository("acme/repo")
                .head_ref_name("feature")
                .base_sha("same-main")
                .head_sha("repaired")
                .changed_files(1)
                .build())
        }
        async fn compare(&self, _: &str, _: &str, head: &str) -> Result<Value, SourceError> {
            let patch = match head {
                "approved" => "@@ -1 +1 @@\n-old\n+v1",
                "repaired" => "@@ -1 +1 @@\n-old\n+v2",
                _ => unreachable!(),
            };
            Ok(json!({"merge_base_commit":{"sha":"same-main"},"files":[{
                "filename":"feature.rs","status":"modified","additions":1,"deletions":1,"patch":patch
            }]}))
        }
    }

    let review = LiveRepairReview::new()
        .with_lockfile_verification_enabled(|| false)
        .with_main_snapshot_source(Arc::new(PanicSnapshotSource));
    let comparison = review
        .repair_comparison_with(&SameBaseFetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    let main = comparison.current_main.expect("empty main diff populated");
    assert_eq!(main.merge_base, "same-main");
    assert_eq!(main.head, "same-main");
    assert!(main.files.is_empty());
}
