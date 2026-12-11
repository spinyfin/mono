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
async fn dropped_hunk_whose_target_main_deleted_is_equivalent() {
    equivalent(&comparison(APPROVED, Some(DELETED), None)).await;
}

#[tokio::test]
async fn remaining_feature_in_same_file_is_preserved() {
    equivalent(&comparison(
        &format!("{APPROVED}\n{FEATURE}"),
        Some(DELETED),
        Some(FEATURE),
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
    let live = LiveRepairReview::new().with_main_aware_enabled(move || flag.load(Ordering::Relaxed));
    let fetcher = Fetcher {
        upstream: Ok(diff("old-main", Some(DELETED))),
        requests: Mutex::new(vec![]),
    };
    let comparison = live
        .repair_comparison_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    equivalent(&comparison).await;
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
    for upstream in [
        Err(SourceError::Fetch("upstream unavailable".into())),
        Ok(diff("rewritten-base", Some(DELETED))),
        Ok(diff("old-main", Some("@@ -10,3 +9,0 @@\n-truncated"))),
    ] {
        let fetcher = Fetcher {
            upstream,
            requests: Mutex::new(vec![]),
        };
        assert!(
            LiveRepairReview::new()
                .repair_comparison_with(&fetcher, "url", "approved", "repaired")
                .await
                .is_err()
        );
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
        .repair_comparison_with(&fetcher, "url", "approved", "repaired")
        .await
        .unwrap();
    equivalent(&comparison).await;
}
