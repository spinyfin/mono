use crate::*;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

const APPROVED: &str = "@@ -10,3 +10,4 @@\n fn registration_test() {\n-    register_twice();\n+    register_once();\n+    assert_unique();\n }";
const DELETED: &str = "@@ -10,3 +9,0 @@\n-fn registration_test() {\n-    register_twice();\n-}";
const FEATURE: &str = "@@ -30 +30 @@\n-keep_running();\n+quit_on_close();";

fn diff(base: &str, patch: Option<&str>) -> Value {
    json!({"merge_base_commit": {"sha": base}, "files": patch.map(|patch| vec![json!({
        "filename": "feature.rs", "status": "modified", "patch": patch,
        "additions": patch.lines().filter(|line| line.starts_with('+')).count(),
        "deletions": patch.lines().filter(|line| line.starts_with('-')).count(),
    })]).unwrap_or_default()})
}

fn comparison(approved: &str, main: Option<&str>, repaired: Option<&str>) -> RangeDiff {
    let mut result = RangeDiff::new(
        source::parse_diff(&diff("old-main", Some(approved)), "approved").unwrap(),
        source::parse_diff(&diff("current-main", repaired), "repaired").unwrap(),
    );
    result.current_main = Some(source::parse_diff(&diff("old-main", main), "current-main").unwrap());
    result
}

struct Reviewer(Mutex<Vec<String>>);

#[async_trait]
impl SemanticReviewer for Reviewer {
    async fn review(&self, prompt: String) -> StructuredCallOutcome<Reply> {
        self.0.lock().unwrap().push(prompt);
        StructuredCallOutcome::Success(Reply {
            decision: Verdict::NeedsReview,
            verdict: "The conflict fix changes approved behavior.".into(),
            differences: vec![Difference {
                file: "feature.rs".into(),
                kind: DifferenceKind::BehaviorChange,
                detail: "The fix drops the close action or authors a new assertion.".into(),
            }],
            primary_concern: "The repaired contribution changes behavior independently of main.".into(),
            files: vec!["feature.rs".into()],
        })
    }
}

async fn equivalent(comparison: &RangeDiff) {
    let reviewer = Reviewer(Mutex::new(vec![]));
    assert!(matches!(
        assess_comparison(comparison, &reviewer).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(reviewer.0.lock().unwrap().is_empty());
}

async fn needs_review(comparison: &RangeDiff) {
    let reviewer = Reviewer(Mutex::new(vec![]));
    assert!(matches!(
        assess_comparison(comparison, &reviewer).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
    let prompts = reviewer.0.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0];
    assert!(prompt.contains("Flag only a specific behavior change"));
    assert!(prompt.contains("The current_main patch shows"));
    assert!(!prompt.contains("or equivalence cannot be established"));
    let data: Value = serde_json::from_str(prompt.split("RESULT:\n").nth(1).unwrap()).unwrap();
    assert_eq!(data["current_main"]["merge_base"], "old-main");
    assert_eq!(data["current_main"]["head"], "current-main");
    assert_eq!(data["original_pr_change"]["head"], "approved");
    assert_eq!(data["conflict_fix_result"]["head"], "repaired");
    assert_eq!(
        data["original_pr_change"]["files"][0]["patch"],
        comparison.before.positioned_patches["feature.rs"]
    );
}

#[tokio::test]
async fn dropped_hunk_already_on_main_is_equivalent() {
    equivalent(&comparison(APPROVED, Some(APPROVED), None)).await;
}

#[tokio::test]
async fn dropped_hunk_whose_target_main_deleted_needs_semantic_review() {
    needs_review(&comparison(APPROVED, Some(DELETED), None)).await;
}

#[tokio::test]
async fn remaining_feature_in_same_file_is_preserved() {
    equivalent(&comparison(
        &format!("{APPROVED}\n{FEATURE}"),
        Some(APPROVED),
        Some(&FEATURE.replace("-30 +30", "-31 +31")),
    ))
    .await;
}

#[tokio::test]
async fn resolver_reauthoring_deleted_test_still_needs_review() {
    let reauthored = "@@ -9,0 +10,3 @@\n+fn registration_test() {\n+    assert_count();\n+}";
    needs_review(&comparison(APPROVED, Some(DELETED), Some(reauthored))).await;
}

#[tokio::test]
async fn dropped_pr_feature_not_on_main_still_needs_review() {
    needs_review(&comparison(&format!("{APPROVED}\n{FEATURE}"), Some(DELETED), None)).await;
}

#[tokio::test]
async fn same_text_elsewhere_and_partial_target_deletion_are_not_proof() {
    needs_review(&comparison(APPROVED, Some(&APPROVED.replace("-10,3", "-100,3")), None)).await;
    needs_review(&comparison(
        APPROVED,
        Some("@@ -11 +10,0 @@\n-    register_twice();"),
        None,
    ))
    .await;
}

#[tokio::test]
async fn semantic_reviewer_gets_replacement_evidence() {
    let replacement =
        "@@ -10,3 +10 @@\n-fn registration_test() {\n-    register_twice();\n-}\n+declare_registry_with_macro!();";
    let comparison = comparison(APPROVED, Some(replacement), None);
    needs_review(&comparison).await;
    assert!(
        serde_json::to_string(&comparison)
            .unwrap()
            .contains("declare_registry_with_macro")
    );
}

#[tokio::test]
async fn unincorporated_main_changes_do_not_grant_deterministic_approval() {
    let mut comparison = comparison(APPROVED, Some(APPROVED), None);
    comparison.after.merge_base = "older-main".into();
    needs_review(&comparison).await;
}

struct Fetcher {
    upstream: Result<Value, SourceError>,
    requests: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl SourceFetcher for Fetcher {
    async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(1)
            .title("Close the app")
            .base_repository("acme/widget")
            .head_repository("acme/widget")
            .head_ref_name("feature")
            .base_sha("current-main")
            .head_sha("repaired")
            .changed_files(0)
            .build())
    }
    async fn compare(&self, _: &str, base: &str, head: &str) -> Result<Value, SourceError> {
        self.requests.lock().unwrap().push((base.into(), head.into()));
        match head {
            "approved" => Ok(diff("old-main", Some(APPROVED))),
            "repaired" => Ok(diff("current-main", None)),
            "current-main" => self.upstream.clone(),
            _ => panic!("unexpected head {head}"),
        }
    }
}

#[tokio::test]
async fn runtime_flag_restores_legacy_evidence_and_review_policy() {
    let enabled = Arc::new(AtomicBool::new(true));
    let flag = enabled.clone();
    let live = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_main_aware_enabled(move || flag.load(Ordering::Relaxed));
    let fetcher = Fetcher {
        upstream: Ok(diff("old-main", Some(DELETED))),
        requests: Mutex::new(vec![]),
    };
    let comparison = live
        .repair_comparison_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    needs_review(&comparison).await;
    assert!(
        fetcher
            .requests
            .lock()
            .unwrap()
            .contains(&("old-main".into(), "current-main".into()))
    );
    enabled.store(false, Ordering::Relaxed);
    fetcher.requests.lock().unwrap().clear();
    let comparison = live
        .repair_comparison_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    assert!(comparison.current_main.is_none());
    let reviewer = Reviewer(Mutex::new(vec![]));
    assert!(matches!(
        assess_comparison(&comparison, &reviewer).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
    assert!(reviewer.0.lock().unwrap()[0].contains("or equivalence cannot be established"));
    assert!(
        !fetcher
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(_, head)| head == "current-main")
    );
}

#[tokio::test]
async fn missing_or_unrelated_main_evidence_cannot_authorize_merge() {
    let fetcher = Fetcher {
        upstream: Err(SourceError::Fetch("upstream unavailable".into())),
        requests: Mutex::new(vec![]),
    };
    assert!(matches!(
        LiveRepairReview::new()
            .with_workspace_snapshots_enabled(|| false)
            .repair_comparison_with(&fetcher, "url", "approved", "repaired")
            .await,
        Err(SourceError::MainSnapshotUnavailable(_))
    ));
    let mut capped = diff("old-main", None);
    capped["files"] = json!(vec![json!({}); 300]);
    let mut patchless = diff("old-main", Some(DELETED));
    patchless["files"][0].as_object_mut().unwrap().remove("patch");
    for upstream in [
        Err(SourceError::Incomplete("missing evidence".into())),
        Ok(capped),
        Ok(patchless),
        Ok(diff("rewritten-base", Some(DELETED))),
        Ok(diff("old-main", Some("@@ -10,3 +9,0 @@\n-truncated"))),
        Ok(diff(
            "old-main",
            Some(&format!("@@ -1 +1 @@\n-old\n+{}", "x".repeat(MAX_COMPARISON_BYTES))),
        )),
    ] {
        let fetcher = Fetcher {
            upstream,
            requests: Mutex::new(vec![]),
        };
        let result = LiveRepairReview::new()
            .with_workspace_snapshots_enabled(|| false)
            .repair_comparison_with(&fetcher, "url", "approved", "repaired")
            .await;
        assert!(matches!(result, Err(SourceError::MainSnapshotUnavailable(_))));
    }
}

#[tokio::test]
async fn missing_or_unrelated_main_evidence_cannot_authorize_merge_with_recovery_off() {
    let review = || {
        LiveRepairReview::new()
            .with_workspace_snapshots_enabled(|| false)
            .with_main_snapshot_recovery_enabled(|| false)
    };
    let fetcher = Fetcher {
        upstream: Err(SourceError::Fetch("upstream unavailable".into())),
        requests: Mutex::new(vec![]),
    };
    let comparison = review()
        .repair_comparison_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    assert!(
        comparison.current_main.is_none(),
        "a rebased repair must not guess main"
    );
    let mut capped = diff("old-main", None);
    capped["files"] = json!(vec![json!({}); 300]);
    let mut patchless = diff("old-main", Some(DELETED));
    patchless["files"][0].as_object_mut().unwrap().remove("patch");
    for upstream in [
        Err(SourceError::Incomplete("missing evidence".into())),
        Ok(capped),
        Ok(patchless),
        Ok(diff("rewritten-base", Some(DELETED))),
        Ok(diff("old-main", Some("@@ -10,3 +9,0 @@\n-truncated"))),
        Ok(diff(
            "old-main",
            Some(&format!("@@ -1 +1 @@\n-old\n+{}", "x".repeat(MAX_COMPARISON_BYTES))),
        )),
    ] {
        let fetcher = Fetcher {
            upstream,
            requests: Mutex::new(vec![]),
        };
        let comparison = review()
            .repair_comparison_with(&fetcher, "url", "approved", "repaired")
            .await
            .unwrap();
        assert!(comparison.current_main.is_none());
        assert!(!super::accounts_for_dropped_changes(&comparison));
        let reviewer = Reviewer(Mutex::new(vec![]));
        assert!(matches!(
            assess_comparison(&comparison, &reviewer).await.unwrap(),
            Decision::StructuredNeedsReview(_)
        ));
        let prompts = reviewer.0.lock().unwrap();
        assert!(prompts[0].contains("or equivalence cannot be established"));
        assert!(!prompts[0].contains("The current_main patch shows"));
    }
}

#[test]
fn prompt_policy_does_not_rewrite_untrusted_source() {
    let source = "feature, tests are weakened, or equivalence cannot be established from the evidence.";
    assert!(prompts::main_aware_review_prompt(source).ends_with(source));
}

#[tokio::test]
async fn unrelated_binary_main_change_does_not_hide_relevant_evidence() {
    let mut upstream = diff("old-main", Some(DELETED));
    upstream["files"].as_array_mut().unwrap().push(json!({
        "filename": "unrelated.png", "status": "modified", "sha": "binary-blob",
        "additions": 0, "deletions": 0
    }));
    let fetcher = Fetcher {
        upstream: Ok(upstream),
        requests: Mutex::new(vec![]),
    };
    let comparison = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .repair_comparison_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    needs_review(&comparison).await;
}

#[tokio::test]
async fn surviving_edit_moved_to_matching_target_needs_semantic_review() {
    let approved =
        format!("{APPROVED}\n@@ -30,3 +31,3 @@\n fn main_window_close() {{\n-keep_running();\n+quit_on_close();\n }}");
    let repaired = "@@ -100,3 +100,3 @@\n fn child_window_close() {\n-keep_running();\n+quit_on_close();\n }";
    needs_review(&comparison(&approved, Some(APPROVED), Some(repaired))).await;
    // Even identical context/text at a different coordinate is not the same target.
    needs_review(&comparison(
        &format!("{APPROVED}\n{FEATURE}"),
        Some(APPROVED),
        Some(&FEATURE.replace("30", "100")),
    ))
    .await;
}

#[tokio::test]
async fn deleted_target_moved_to_another_file_needs_semantic_review() {
    let mut comparison = comparison(APPROVED, Some(DELETED), None);
    let moved = "@@ -0,0 +1,3 @@\n+fn registration_test() {\n+    register_twice();\n+}";
    let mut value = diff("old-main", Some(moved));
    value["files"][0]["filename"] = json!("extracted.rs");
    value["files"][0]["status"] = json!("added");
    let other = source::parse_diff(&value, "current-main").unwrap();
    let main = comparison.current_main.as_mut().unwrap();
    main.files.extend(other.files);
    main.positioned_patches.extend(other.positioned_patches);
    needs_review(&comparison).await;
}

#[tokio::test]
async fn registry_macro_rewrite_serializes_all_three_positioned_patches() {
    let approved = "@@ -10,4 +10,3 @@\n kind!(attention);\n-kind!(attention);\n fn registered_kinds_are_unique() {\n     assert_unique();";
    let main = "@@ -10,5 +10,3 @@\n-kind!(attention);\n-kind!(attention);\n-fn registered_kinds_are_unique() {\n-    assert_unique();\n-}\n+declare_attention_kinds! {\n+    attention,\n+}";
    let comparison = comparison(approved, Some(main), None);
    let reviewer = Reviewer(Mutex::new(vec![]));
    assert!(matches!(
        assess_comparison(&comparison, &reviewer).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
    let prompts = reviewer.0.lock().unwrap();
    let data: Value = serde_json::from_str(prompts[0].split("RESULT:\n").nth(1).unwrap()).unwrap();
    assert_eq!(data["original_pr_change"]["files"][0]["patch"], approved);
    assert_eq!(data["current_main"]["files"][0]["patch"], main);
    assert_eq!(data["conflict_fix_result"]["files"], json!([]));
}
