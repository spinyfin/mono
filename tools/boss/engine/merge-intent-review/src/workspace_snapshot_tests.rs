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
    let text = read_workspace_snapshot(root, &base, &head).await.unwrap();
    let paths = ["old.txt", "binary.dat", "added.dat", "empty.txt", "change.patch"]
        .into_iter()
        .collect();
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
        read_workspace_snapshot(root, &head, &base).await,
        Err(SourceError::Incomplete(_))
    ));
    assert!(matches!(
        read_workspace_snapshot(root, &"0".repeat(40), &head).await,
        Err(SourceError::Incomplete(_))
    ));
}
