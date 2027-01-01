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

fn pure_rename_unified_diff(side: &Value) -> String {
    let mut diff = String::new();
    let Some(files) = side["files"].as_array() else {
        return diff;
    };
    for file in files {
        let status = file["status"].as_str().unwrap_or_default();
        let patch_missing = file.get("patch").is_none_or(Value::is_null);
        let is_binary = file.get("binary").and_then(Value::as_bool) == Some(true);
        if matches!(status, "renamed" | "copied")
            && patch_missing
            && !is_binary
            && let (Some(prev), Some(name)) = (file["previous_filename"].as_str(), file["filename"].as_str())
        {
            let verb = if status == "copied" { "copy" } else { "rename" };
            diff.push_str(&format!(
                "diff --git a/{prev} b/{name}\nsimilarity index 100%\n{verb} from {prev}\n{verb} to {name}\n"
            ));
        }
    }
    diff
}

fn parse_side(value: &Value, head: &str) -> source::PrDiff {
    let unified = pure_rename_unified_diff(value);
    if unified.is_empty() {
        source::parse_diff(value, head).unwrap()
    } else {
        source::parse_diff_with_unified(value, head, &unified).unwrap()
    }
}

fn comparison(before: Value, after: Value) -> RangeDiff {
    RangeDiff::new(parse_side(&before, "approved"), parse_side(&after, "repaired"))
}

fn copy_file(filename: &str, previous: &str, patch: Option<&str>, sha: &str) -> Value {
    let mut file = rename_file(filename, previous, patch, sha);
    file["status"] = json!("copied");
    file
}

fn binary_file(filename: &str, status: &str, previous: Option<&str>, sha: &str) -> Value {
    let mut file = json!({
        "filename": filename,
        "status": status,
        "additions": 0,
        "deletions": 0,
        "sha": sha,
        "binary": true,
        "size": 128,
    });
    if let Some(prev) = previous {
        file["previous_filename"] = json!(prev);
    }
    file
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
    cmp.current_main = Some(parse_side(
        &side(
            "old-main",
            vec![rename_file("src/new/feature.rs", "src/old/feature.rs", None, "blob")],
        ),
        "new-main",
    ));
    let model = silent_reviewer();
    assert!(matches!(
        assess_comparison(&cmp, &model).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_patchless_rename_with_a_changed_blob_on_same_base_cannot_be_compared() {
    let before = side(
        "same-main",
        vec![rename_file(
            "src/area/feature.rs",
            "src/feature.rs",
            None,
            "approved-blob",
        )],
    );
    let after = side(
        "same-main",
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
async fn a_pure_rename_across_different_bases_is_equivalent_when_main_edited_the_moved_file() {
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
            "repaired-blob-after-main-edit",
        )],
    );
    let model = silent_reviewer();
    assert!(matches!(
        assess_comparison(&comparison(before, after), &model).await.unwrap(),
        Decision::Equivalent(_)
    ));
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn binary_rename_across_different_bases_still_compares_blobs() {
    let before = side(
        "old-main",
        vec![binary_file(
            "assets/new.png",
            "renamed",
            Some("assets/old.png"),
            "blob-before",
        )],
    );
    let after = side(
        "new-main",
        vec![binary_file(
            "assets/new.png",
            "renamed",
            Some("assets/old.png"),
            "blob-after",
        )],
    );
    let model = needs_review_model("assets/new.png");
    assert!(matches!(
        assess_comparison(&comparison(before, after), &model).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
    assert_eq!(model.prompts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn disabling_rename_comparison_restores_the_patchless_rename_hold() {
    let inventory = side(
        "pinned-main",
        vec![rename_file("src/area/feature.rs", "src/feature.rs", None, "blob-same")],
    );
    let unified = pure_rename_unified_diff(&inventory);
    let fetcher = DualFetcher {
        metadata: pr_metadata(1),
        before: inventory.clone(),
        after: inventory,
        diffs: HashMap::from([
            (("pinned-main".into(), "approved".into()), unified.clone()),
            (("pinned-main".into(), "repaired".into()), unified),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let url = "https://github.com/spinyfin/mono/pull/3839";
    let enabled = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_main_aware_enabled(|| false)
        .with_rename_comparison_enabled(|| true)
        .assess_for_ready_with(&fetcher, url, "approved", "repaired", &RepairReviewContext::default())
        .await
        .unwrap();
    assert!(matches!(enabled, Decision::Equivalent(_)), "{enabled:?}");
    let disabled = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_main_aware_enabled(|| false)
        .with_rename_comparison_enabled(|| false)
        .assess_for_ready_with(&fetcher, url, "approved", "repaired", &RepairReviewContext::default())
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

#[tokio::test]
async fn wrong_source_rename_copy_and_status_changes_are_not_equivalent() {
    // Wrong-source rename: a.rs -> area/f.rs vs b.rs -> area/f.rs
    let wrong_source = comparison(
        side("old-main", vec![rename_file("area/f.rs", "a.rs", None, "same-blob")]),
        side("new-main", vec![rename_file("area/f.rs", "b.rs", None, "same-blob")]),
    );
    assert_eq!(authored_file_changes(&wrong_source), vec!["area/f.rs"]);
    let model = needs_review_model("area/f.rs");
    assert!(matches!(
        assess_comparison(&wrong_source, &model).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
    assert_eq!(model.prompts.lock().unwrap().len(), 1);

    // Rename turned into copy (and reverse)
    let rename_vs_copy = comparison(
        side("old-main", vec![rename_file("area/f.rs", "a.rs", None, "same-blob")]),
        side("new-main", vec![copy_file("area/f.rs", "a.rs", None, "same-blob")]),
    );
    assert_eq!(authored_file_changes(&rename_vs_copy), vec!["area/f.rs"]);
    let model = needs_review_model("area/f.rs");
    assert!(matches!(
        assess_comparison(&rename_vs_copy, &model).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));

    // Added vs modified with identical authored lines
    let patch = "@@ -0,0 +1 @@\n+hello";
    let added_vs_modified = comparison(
        side("old-main", vec![add_delete("src/f.rs", "added", patch)]),
        side("new-main", vec![modified("src/f.rs", patch)]),
    );
    assert_eq!(authored_file_changes(&added_vs_modified), vec!["src/f.rs"]);
    let model = needs_review_model("src/f.rs");
    assert!(matches!(
        assess_comparison(&added_vs_modified, &model).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
}

#[test]
fn review_fix_rejects_wrong_source_rename_copy_and_status_changes() {
    let patch = "@@ -1 +1 @@\n-old\n+approved";
    let ctx = ReviewFixContext {
        finding_files: vec!["area/f.rs".into(), "src/f.rs".into()],
        finding_summaries: vec!["Fix wording".into()],
    };

    // Wrong-source rename with inline patch
    let wrong_source = comparison(
        side("base", vec![rename_file("area/f.rs", "a.rs", Some(patch), "b1")]),
        side("base", vec![rename_file("area/f.rs", "b.rs", Some(patch), "b1")]),
    );
    let decision = review_fix::classify_deterministic(&wrong_source, &ctx);
    assert!(
        matches!(decision, Some(Decision::StructuredNeedsReview(_))),
        "wrong-source rename must trigger review-fix hard disqualifier: {decision:?}"
    );

    // Rename vs copy with inline patch
    let rename_vs_copy = comparison(
        side("base", vec![rename_file("area/f.rs", "a.rs", Some(patch), "b1")]),
        side("base", vec![copy_file("area/f.rs", "a.rs", Some(patch), "b1")]),
    );
    let decision = review_fix::classify_deterministic(&rename_vs_copy, &ctx);
    assert!(
        matches!(decision, Some(Decision::StructuredNeedsReview(_))),
        "rename vs copy must trigger review-fix hard disqualifier: {decision:?}"
    );

    // Added vs modified with identical authored lines
    let add_patch = "@@ -0,0 +1 @@\n+hello";
    let added_vs_modified = comparison(
        side("base", vec![add_delete("src/f.rs", "added", add_patch)]),
        side("base", vec![modified("src/f.rs", add_patch)]),
    );
    let decision = review_fix::classify_deterministic(&added_vs_modified, &ctx);
    assert!(
        matches!(decision, Some(Decision::StructuredNeedsReview(_))),
        "added vs modified must trigger review-fix hard disqualifier: {decision:?}"
    );
}

#[tokio::test]
async fn patchless_rename_fails_closed_without_positive_diff_evidence() {
    let inventory = side(
        "pinned-main",
        vec![rename_file("src/area/feature.rs", "src/feature.rs", None, "blob-same")],
    );
    let url = "https://github.com/spinyfin/mono/pull/3839";

    // 1. Unavailable unified diff
    let unavailable = DualFetcher {
        metadata: pr_metadata(1),
        before: inventory.clone(),
        after: inventory.clone(),
        diffs: HashMap::new(),
        diff_requests: Mutex::new(Vec::new()),
    };
    let decision = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_main_aware_enabled(|| false)
        .assess_for_ready_with(
            &unavailable,
            url,
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(
        matches!(decision, Decision::ComparisonUnavailable { retryable: false, .. }),
        "{decision:?}"
    );

    // 2. Unified diff succeeds but omits the renamed file's section
    let other_file_diff = "diff --git a/other.rs b/other.rs\n--- a/other.rs\n+++ b/other.rs\n@@ -1 +1 @@\n-a\n+b\n";
    let missing_section = DualFetcher {
        metadata: pr_metadata(1),
        before: inventory.clone(),
        after: inventory.clone(),
        diffs: HashMap::from([
            (("pinned-main".into(), "approved".into()), other_file_diff.into()),
            (("pinned-main".into(), "repaired".into()), other_file_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let decision = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_main_aware_enabled(|| false)
        .assess_for_ready_with(
            &missing_section,
            url,
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(
        matches!(decision, Decision::ComparisonUnavailable { ref detail, retryable: false } if detail.contains("missing unified diff evidence")),
        "{decision:?}"
    );

    // 3. Mode-changed rename
    let mode_changed_diff = "\
diff --git a/src/feature.rs b/src/area/feature.rs
old mode 100644
new mode 100755
similarity index 100%
rename from src/feature.rs
rename to src/area/feature.rs
";
    let mode_changed = DualFetcher {
        metadata: pr_metadata(1),
        before: inventory.clone(),
        after: inventory,
        diffs: HashMap::from([
            (("pinned-main".into(), "approved".into()), mode_changed_diff.into()),
            (("pinned-main".into(), "repaired".into()), mode_changed_diff.into()),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    };
    let decision = LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_main_aware_enabled(|| false)
        .assess_for_ready_with(
            &mode_changed,
            url,
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
        .unwrap();
    assert!(
        matches!(decision, Decision::ComparisonUnavailable { ref detail, retryable: false } if detail.contains("file mode changed")),
        "{decision:?}"
    );

    // 4. Even on the equality shortcut, an unverified patchless rename fails closed.
    let unverified_file = source::FilePatch {
        path: "src/area/feature.rs".into(),
        previous_path: Some("src/feature.rs".into()),
        status: "renamed".into(),
        patch: String::new(),
        evidence: source::FileEvidence {
            blob_sha: Some("same-blob".into()),
            binary: None,
            pure_rename_verified: false,
        },
    };
    let cmp = RangeDiff::new(
        source::PrDiff {
            merge_base: "base".into(),
            head: "approved".into(),
            files: vec![source::FilePatch {
                path: unverified_file.path.clone(),
                previous_path: unverified_file.previous_path.clone(),
                status: unverified_file.status.clone(),
                patch: String::new(),
                evidence: source::FileEvidence {
                    blob_sha: unverified_file.evidence.blob_sha.clone(),
                    binary: None,
                    pure_rename_verified: false,
                },
            }],
            positioned_patches: Default::default(),
        },
        source::PrDiff {
            merge_base: "base".into(),
            head: "repaired".into(),
            files: vec![unverified_file],
            positioned_patches: Default::default(),
        },
    );
    let model = silent_reviewer();
    let decision = assess_comparison(&cmp, &model).await.unwrap();
    assert!(
        matches!(decision, Decision::NeedsReview(ref d) if d.contains("missing unified diff evidence")),
        "{decision:?}"
    );
    assert!(model.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disabling_rename_comparison_turns_off_inline_rename_coalescing_and_main_remap() {
    let patch = "@@ -1 +1 @@\n-old\n+approved";

    // 1. Inline-patch rename with main-remapped origin
    let mut inline_rename = comparison(
        side(
            "old-main",
            vec![rename_file(
                "src/area/feature.rs",
                "src/old/feature.rs",
                Some(patch),
                "b1",
            )],
        ),
        side(
            "new-main",
            vec![rename_file(
                "src/area/feature.rs",
                "src/moved/feature.rs",
                Some(patch),
                "b2",
            )],
        ),
    );
    inline_rename.current_main = Some(parse_side(
        &side(
            "old-main",
            vec![rename_file("src/moved/feature.rs", "src/old/feature.rs", None, "bm")],
        ),
        "new-main",
    ));
    let on = assess_comparison_with_context(
        &inline_rename,
        &silent_reviewer(),
        &RepairReviewContext::default(),
        true,
    )
    .await
    .unwrap();
    assert!(matches!(on, Decision::Equivalent(_)), "{on:?}");
    let model = needs_review_model("src/area/feature.rs");
    let off = assess_comparison_with_context(&inline_rename, &model, &RepairReviewContext::default(), false)
        .await
        .unwrap();
    assert!(matches!(off, Decision::StructuredNeedsReview(_)), "{off:?}");
    assert_eq!(model.prompts.lock().unwrap().len(), 1);

    // 2. Add+delete coalescing (inline-patch rename vs add+delete)
    let coalesce = comparison(
        side(
            "old-main",
            vec![rename_file(
                "src/area/feature.rs",
                "src/feature.rs",
                Some("@@ -1 +1 @@\n-hello\n+hello"),
                "b1",
            )],
        ),
        side(
            "new-main",
            vec![
                add_delete("src/feature.rs", "removed", "@@ -1 +0,0 @@\n-hello"),
                add_delete("src/area/feature.rs", "added", "@@ -0,0 +1 @@\n+hello"),
            ],
        ),
    );
    let model = needs_review_model("src/area/feature.rs");
    let off = assess_comparison_with_context(&coalesce, &model, &RepairReviewContext::default(), false)
        .await
        .unwrap();
    assert!(matches!(off, Decision::StructuredNeedsReview(_)), "{off:?}");
    assert_eq!(model.prompts.lock().unwrap().len(), 1);
    assert_eq!(
        authored_file_changes_with(&coalesce, false),
        vec!["src/area/feature.rs", "src/feature.rs"]
    );

    // 3. Main-remapped edit
    let mut main_remap = comparison(
        side("old-main", vec![modified("src/old/feature.rs", patch)]),
        side("new-main", vec![modified("src/new/feature.rs", patch)]),
    );
    main_remap.current_main = Some(parse_side(
        &side(
            "old-main",
            vec![rename_file("src/new/feature.rs", "src/old/feature.rs", None, "bm")],
        ),
        "new-main",
    ));
    let on = assess_comparison_with_context(&main_remap, &silent_reviewer(), &RepairReviewContext::default(), true)
        .await
        .unwrap();
    assert!(matches!(on, Decision::Equivalent(_)), "{on:?}");
    let model = needs_review_model("src/new/feature.rs");
    let off = assess_comparison_with_context(&main_remap, &model, &RepairReviewContext::default(), false)
        .await
        .unwrap();
    assert!(matches!(off, Decision::StructuredNeedsReview(_)), "{off:?}");
    assert_eq!(model.prompts.lock().unwrap().len(), 1);
    assert_eq!(
        authored_file_changes_with(&main_remap, false),
        vec!["src/new/feature.rs", "src/old/feature.rs"]
    );
}

#[tokio::test]
async fn stale_main_renames_are_ignored_when_repair_lacks_them() {
    let patch = "@@ -1 +1 @@\n-old\n+approved";
    let mut cmp = comparison(
        side("old-main", vec![modified("src/a.rs", patch)]),
        side("mid-main", vec![modified("src/b.rs", patch)]),
    );
    // current_main advanced past mid-main to newer-main, which the repair has not incorporated.
    cmp.current_main = Some(parse_side(
        &side("old-main", vec![rename_file("src/b.rs", "src/a.rs", None, "blob")]),
        "newer-main",
    ));
    assert_eq!(authored_file_changes(&cmp), vec!["src/a.rs", "src/b.rs"]);
    let model = needs_review_model("src/b.rs");
    assert!(matches!(
        assess_comparison(&cmp, &model).await.unwrap(),
        Decision::NeedsOwnerJudgement(_)
    ));
    assert_eq!(model.prompts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn add_delete_coalescing_handles_binaries_and_unchanged_identical_files() {
    // 1. Unrelated removed and added binaries with different blobs are not fused into a rename.
    let binaries = comparison(
        side(
            "old-main",
            vec![
                binary_file("assets/old.bin", "removed", None, "old-blob"),
                binary_file("assets/new.bin", "added", None, "new-blob"),
            ],
        ),
        side(
            "new-main",
            vec![binary_file(
                "assets/new.bin",
                "renamed",
                Some("assets/old.bin"),
                "new-blob",
            )],
        ),
    );
    let model = needs_review_model("assets/new.bin");
    assert!(matches!(
        assess_comparison(&binaries, &model).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
    assert_eq!(model.prompts.lock().unwrap().len(), 1);

    // 2. Identical add+delete pairs that are unchanged on both sides do not raise false ambiguity
    // when an unrelated file differs.
    let shared_files = |other_patch: &str| {
        vec![
            add_delete("src/old/a.rs", "removed", "@@ -1 +0,0 @@\n-hello"),
            add_delete("src/old/b.rs", "removed", "@@ -1 +0,0 @@\n-hello"),
            add_delete("src/new/a.rs", "added", "@@ -0,0 +1 @@\n+hello"),
            add_delete("src/new/b.rs", "added", "@@ -0,0 +1 @@\n+hello"),
            modified("src/other.rs", other_patch),
        ]
    };
    let cmp = comparison(
        side("old-main", shared_files("@@ -1 +1 @@\n-old\n+approved")),
        side("new-main", shared_files("@@ -1 +1 @@\n-old\n+changed")),
    );
    assert_eq!(authored_file_changes(&cmp), vec!["src/other.rs"]);
    let model = needs_review_model("src/other.rs");
    assert!(matches!(
        assess_comparison(&cmp, &model).await.unwrap(),
        Decision::StructuredNeedsReview(_)
    ));
    assert_eq!(model.prompts.lock().unwrap().len(), 1);
}
