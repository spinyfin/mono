use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct LargeMainFetcher {
    unavailable: AtomicBool,
    calls: AtomicUsize,
    diff: String,
}

impl LargeMainFetcher {
    fn new() -> Self {
        let mut diff = String::new();
        for index in 0..431 {
            let path = if index == 430 {
                "src/feature.rs".into()
            } else {
                format!("unrelated/{index}.txt")
            };
            diff.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+approved\n"
            ));
        }
        Self {
            unavailable: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            diff,
        }
    }
}

#[async_trait]
impl SourceFetcher for LargeMainFetcher {
    async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(1)
            .title("Rebased PR")
            .base_repository("acme/widget")
            .head_repository("acme/widget")
            .head_ref_name("feature")
            .base_sha("newer-unincorporated-main")
            .head_sha("repaired")
            .changed_files(0)
            .build())
    }

    async fn compare(&self, _: &str, base: &str, head: &str) -> Result<Value, SourceError> {
        match head {
            "approved" => Ok(files_diff(
                "base-old",
                &[("src/feature.rs", "@@ -1 +1 @@\n-old\n+approved")],
            )),
            "repaired" => Ok(files_diff("base-new", &[])),
            "base-new" | "newer-unincorporated-main" => {
                assert_eq!(base, "base-old");
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.unavailable.load(Ordering::SeqCst) {
                    return Err(SourceError::Fetch("503 Service Unavailable".into()));
                }
                Ok(
                    json!({"merge_base_commit": {"sha": "base-old"}, "files": (0..300).map(|index| {
                    json!({"filename": format!("unrelated/{index}.txt")})
                }).collect::<Vec<_>>()}),
                )
            }
            _ => panic!("unexpected comparison {base}...{head}"),
        }
    }

    async fn compare_diff(&self, _: &str, base: &str, head: &str) -> Result<String, SourceError> {
        assert_eq!(
            (base, head),
            ("base-old", "base-new"),
            "snapshot must be pinned to incorporated main"
        );
        Ok(self.diff.clone())
    }
}

#[tokio::test]
async fn main_beyond_json_cap_recovers_pr_path_and_preserves_approval() {
    let fetcher = LargeMainFetcher::new();
    let review = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false);
    let model = reviewer("needs_review", "must not be called", &["src/feature.rs"]);
    let comparison = review
        .repair_comparison_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    let main = comparison.current_main.as_ref().unwrap();
    assert_eq!(
        main.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(),
        ["src/feature.rs"]
    );
    assert_eq!(main.head, "base-new");
    let decision = review
        .assess_for_ready_with_reviewer(
            &fetcher,
            &model,
            "url",
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "{decision:?}");
    assert!(
        model.prompts.lock().unwrap().is_empty(),
        "incorporated main accounts for the dropped contribution"
    );
}

#[tokio::test]
async fn main_fetch_failure_is_precise_and_a_later_assessment_refetches() {
    let fetcher = LargeMainFetcher::new();
    let review = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false);
    fetcher.unavailable.store(true, Ordering::SeqCst);
    let result = review
        .assess_for_ready_with(&fetcher, "url", "approved", "repaired", &RepairReviewContext::default())
        .await
        .unwrap();
    assert!(
        matches!(result, Decision::AwaitingMainSnapshot(detail) if detail.contains("base-old..base-new") && detail.contains("503 Service Unavailable"))
    );
    fetcher.unavailable.store(false, Ordering::SeqCst);
    let result = review
        .assess_for_ready_with(&fetcher, "url", "approved", "repaired", &RepairReviewContext::default())
        .await
        .unwrap();
    assert!(matches!(result, Decision::Equivalent(_)));
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn snapshot_recovery_runtime_switch_restores_missing_main_ending() {
    let enabled = Arc::new(AtomicBool::new(true));
    let flag = enabled.clone();
    let review = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_main_snapshot_recovery_enabled(move || flag.load(Ordering::SeqCst));
    let fetcher = LargeMainFetcher::new();
    assert!(matches!(
        review
            .assess_for_ready_with(&fetcher, "url", "approved", "repaired", &RepairReviewContext::default())
            .await
            .unwrap(),
        Decision::Equivalent(_)
    ));
    enabled.store(false, Ordering::SeqCst);
    let result = review
        .assess_for_ready_with(&fetcher, "url", "approved", "repaired", &RepairReviewContext::default())
        .await
        .unwrap();
    let Decision::NeedsOwnerJudgement(ending) = result else {
        panic!("{result:?}");
    };
    assert_eq!(
        ending.ending.unwrap().reason,
        boss_protocol::MergeRequestEndReason::MissingMainSnapshot
    );
}

#[tokio::test]
async fn binary_pr_path_beyond_json_cap_is_recorded_like_the_capped_path() {
    let mut fetcher = LargeMainFetcher::new();
    let start = fetcher.diff.find("diff --git a/src/feature.rs").unwrap();
    fetcher.diff.truncate(start);
    fetcher.diff.push_str(
        "diff --git a/src/feature.rs b/src/feature.rs\nBinary files a/src/feature.rs and b/src/feature.rs differ\n",
    );
    let comparison = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false)
        .repair_comparison_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    let main = comparison.current_main.unwrap();
    assert_eq!(main.files.len(), 1);
    assert!(main.files[0].evidence.binary.is_some());
    assert!(main.files[0].patch.is_empty());
    assert!(main.positioned_patches.is_empty());
}

#[tokio::test]
async fn incomplete_or_unsupported_main_diff_never_grants_approval() {
    for suffix in ["@@ -1 +1 @@\n-old\n", "old mode 100644\nnew mode 100755\n"] {
        let mut fetcher = LargeMainFetcher::new();
        let start = fetcher.diff.find("diff --git a/src/feature.rs").unwrap();
        fetcher.diff.truncate(start);
        fetcher.diff.push_str("diff --git a/src/feature.rs b/src/feature.rs\n");
        fetcher.diff.push_str(suffix);
        let result = LiveRepairReview::new()
            .with_workspace_snapshots_enabled(|| false)
            .assess_for_ready_with(&fetcher, "url", "approved", "repaired", &RepairReviewContext::default())
            .await
            .unwrap();
        assert!(matches!(result, Decision::AwaitingMainSnapshot(_)), "{result:?}");
    }
    let mut fetcher = LargeMainFetcher::new();
    fetcher.diff = fetcher
        .diff
        .split("diff --git a/unrelated/299.txt")
        .next()
        .unwrap()
        .into();
    let result = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .assess_for_ready_with(&fetcher, "url", "approved", "repaired", &RepairReviewContext::default())
        .await
        .unwrap();
    assert!(
        matches!(result, Decision::AwaitingMainSnapshot(detail) if detail.contains("omits known file unrelated/299.txt"))
    );
}
