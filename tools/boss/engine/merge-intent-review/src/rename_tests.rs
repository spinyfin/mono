use super::*;
use crate::lockfile_tests::{DualFetcher, pr_metadata};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;

struct Reviewer {
    outcome: StructuredCallOutcome<Reply>,
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl SemanticReviewer for Reviewer {
    async fn review(&self, prompt: String) -> StructuredCallOutcome<Reply> {
        self.prompts.lock().unwrap().push(prompt);
        self.outcome.clone()
    }
}

fn silent_reviewer() -> Reviewer {
    Reviewer {
        outcome: StructuredCallOutcome::Success(Reply {
            decision: Verdict::NeedsReview,
            verdict: "must not be called".into(),
            differences: vec![Difference {
                file: "src/feature.rs".into(),
                kind: DifferenceKind::BehaviorChange,
                detail: "must not be called".into(),
            }],
            primary_concern: "must not be called".into(),
            files: vec!["src/feature.rs".into()],
        }),
        prompts: Mutex::new(vec![]),
    }
}

fn needs_review_model(file: &str) -> Reviewer {
    Reviewer {
        outcome: StructuredCallOutcome::Success(Reply {
            decision: Verdict::NeedsReview,
            verdict: "The conflict fix dropped an approved edit.".into(),
            differences: vec![Difference {
                file: file.into(),
                kind: DifferenceKind::BehaviorChange,
                detail: "The repair dropped the approved edit.".into(),
            }],
            primary_concern: "An approved edit is missing after the repair.".into(),
            files: vec![file.into()],
        }),
        prompts: Mutex::new(vec![]),
    }
}

fn rename_file(filename: &str, previous: &str, patch: Option<&str>, sha: &str) -> Value {
    let additions = patch.unwrap_or("").lines().filter(|line| line.starts_with('+')).count();
    let deletions = patch.unwrap_or("").lines().filter(|line| line.starts_with('-')).count();
    let mut file = json!({
        "filename": filename,
        "previous_filename": previous,
        "status": "renamed",
        "additions": additions,
        "deletions": deletions,
        "sha": sha,
    });
    match patch {
        Some(patch) => file["patch"] = json!(patch),
        None => file["patch"] = Value::Null,
    }
    file
}

fn side(base: &str, files: Vec<Value>) -> Value {
    json!({"merge_base_commit": {"sha": base}, "files": files})
}

fn comparison(before: Value, after: Value) -> RangeDiff {
    RangeDiff::new(
        source::parse_diff(&before, "approved").unwrap(),
        source::parse_diff(&after, "repaired").unwrap(),
    )
}

fn modified(filename: &str, patch: &str) -> Value {
    json!({
        "filename": filename,
        "status": "modified",
        "patch": patch,
        "additions": patch.lines().filter(|line| line.starts_with('+')).count(),
        "deletions": patch.lines().filter(|line| line.starts_with('-')).count(),
    })
}

fn add_delete(filename: &str, status: &str, patch: &str) -> Value {
    json!({
        "filename": filename,
        "status": status,
        "patch": patch,
        "additions": patch.lines().filter(|line| line.starts_with('+')).count(),
        "deletions": patch.lines().filter(|line| line.starts_with('-')).count(),
    })
}

#[tokio::test]
async fn a_pure_rename_preserved_on_both_sides_is_equivalent() {
    let inventory = side(
        "base",
        vec![rename_file("src/area/feature.rs", "src/feature.rs", None, "blob-same")],
    );
    let model = silent_reviewer();
    assert!(matches!(
        assess_comparison(&comparison(inventory.clone(), inventory), &model)
            .await
            .unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_rename_plus_edit_preserved_on_both_sides_is_equivalent() {
    let patch = "@@ -1 +1 @@\n-old\n+approved";
    let inventory = side(
        "base",
        vec![rename_file(
            "src/area/feature.rs",
            "src/feature.rs",
            Some(patch),
            "blob",
        )],
    );
    let model = silent_reviewer();
    assert!(matches!(
        assess_comparison(&comparison(inventory.clone(), inventory), &model)
            .await
            .unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_rename_whose_repair_dropped_the_edit_is_flagged() {
    let before = side(
        "old-main",
        vec![rename_file(
            "src/area/feature.rs",
            "src/feature.rs",
            Some("@@ -1 +1 @@\n-old\n+approved"),
            "approved-blob",
        )],
    );
    let after = side(
        "new-main",
        vec![rename_file(
            "src/area/feature.rs",
            "src/feature.rs",
            None,
            "repaired-blob",
        )],
    );
    let cmp = comparison(before, after);
    assert_eq!(authored_file_changes(&cmp), vec!["src/area/feature.rs"]);
    let model = needs_review_model("src/area/feature.rs");
    assert!(matches!(
        assess_comparison(&cmp, &model).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
    assert_eq!(model.prompts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_folder_move_of_many_files_is_equivalent() {
    let files = [
        ("src/work_db/progression.rs", "src/progression.rs"),
        ("src/work_db/progression_tests.rs", "src/progression_tests.rs"),
        ("src/work_db/ready.rs", "src/ready.rs"),
        ("src/work_db/ready_tests.rs", "src/ready_tests.rs"),
    ];
    let inventory = |base: &str| {
        side(
            base,
            files
                .iter()
                .map(|(dest, src)| rename_file(dest, src, None, "blob"))
                .collect(),
        )
    };
    let model = silent_reviewer();
    assert!(matches!(
        assess_comparison(&comparison(inventory("old-main"), inventory("new-main")), &model)
            .await
            .unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn identical_add_and_delete_pairs_are_ambiguous() {
    let before = side(
        "old-main",
        vec![
            rename_file("src/new/a.rs", "src/old/a.rs", None, "same-blob"),
            rename_file("src/new/b.rs", "src/old/b.rs", None, "same-blob"),
        ],
    );
    let after = side(
        "new-main",
        vec![
            add_delete("src/old/a.rs", "removed", "@@ -1 +0,0 @@\n-hello"),
            add_delete("src/old/b.rs", "removed", "@@ -1 +0,0 @@\n-hello"),
            add_delete("src/new/a.rs", "added", "@@ -0,0 +1 @@\n+hello"),
            add_delete("src/new/b.rs", "added", "@@ -0,0 +1 @@\n+hello"),
        ],
    );
    let model = silent_reviewer();
    let Decision::NeedsReview(detail) = assess_comparison(&comparison(before, after), &model).await.unwrap() else {
        panic!("expected an incomparable pairing");
    };
    assert!(detail.starts_with("rename pairing is ambiguous for "), "{detail}");
    assert!(detail.contains("src/new/"), "{detail}");
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_unique_add_and_delete_pairs_with_the_rename_on_the_other_side() {
    let before = side(
        "old-main",
        vec![rename_file("src/area/feature.rs", "src/feature.rs", None, "blob")],
    );
    let after = side(
        "new-main",
        vec![
            add_delete("src/feature.rs", "removed", "@@ -1 +0,0 @@\n-hello"),
            add_delete("src/area/feature.rs", "added", "@@ -0,0 +1 @@\n+hello"),
        ],
    );
    let model = silent_reviewer();
    assert!(matches!(
        assess_comparison(&comparison(before, after), &model).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn main_renaming_the_approved_path_still_matches_the_repair() {
    let patch = "@@ -1 +1 @@\n-old\n+approved";
    let mut cmp = comparison(
        side("old-main", vec![modified("src/old/feature.rs", patch)]),
        side("new-main", vec![modified("src/new/feature.rs", patch)]),
    );
    cmp.current_main = Some(
        source::parse_diff(
            &side(
                "old-main",
                vec![rename_file("src/new/feature.rs", "src/old/feature.rs", None, "blob")],
            ),
            "new-main",
        )
        .unwrap(),
    );
    let model = silent_reviewer();
    assert!(matches!(
        assess_comparison(&cmp, &model).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_patchless_rename_with_a_changed_blob_cannot_be_compared() {
    let before = side(
        "old-main",
        vec![rename_file(
            "src/area/feature.rs",
            "src/feature.rs",
            None,
            "approved-blob",
        )],
    );
    let after = side(
        "new-main",
        vec![rename_file(
            "src/area/feature.rs",
            "src/feature.rs",
            None,
            "repaired-blob",
        )],
    );
    let model = silent_reviewer();
    let Decision::NeedsReview(detail) = assess_comparison(&comparison(before, after), &model).await.unwrap() else {
        panic!("expected a closed comparison");
    };
    assert!(
        detail.starts_with("could not compare renamed file src/area/feature.rs"),
        "{detail}"
    );
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disabling_rename_comparison_restores_the_patchless_rename_hold() {
    let inventory = side(
        "pinned-main",
        vec![rename_file("src/area/feature.rs", "src/feature.rs", None, "blob-same")],
    );
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: inventory.clone(),
        after: inventory,
        diffs: HashMap::new(),
        diff_requests: Mutex::new(Vec::new()),
    };
    let url = "https://github.com/spinyfin/mono/pull/3839";
    let enabled = LiveRepairReview::new()
        .with_main_aware_enabled(|| false)
        .with_rename_comparison_enabled(|| true)
        .assess_with(&fetcher, url, "approved", "repaired")
        .await
        .unwrap();
    assert!(matches!(enabled, Decision::Equivalent(_)), "{enabled:?}");
    let disabled = LiveRepairReview::new()
        .with_main_aware_enabled(|| false)
        .with_rename_comparison_enabled(|| false)
        .assess_with(&fetcher, url, "approved", "repaired")
        .await
        .unwrap();
    assert!(
        matches!(
            disabled,
            Decision::NeedsReview(ref detail) if detail.contains("Patchless renames")
        ),
        "{disabled:?}"
    );
}
