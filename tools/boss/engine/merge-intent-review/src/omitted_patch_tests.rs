//! A stacked PR rebased onto a new base, carrying one source file large
//! enough that GitHub's JSON compare leaves its `patch` out.
//!
//! The fixture is modelled on a real comparison: 23 changed files on the
//! approved head, one of them a `modified` source file with 181 additions and
//! 183 deletions across 36 hunks whose JSON entry has no `patch` key, while
//! every other file carried its patch inline and the unified diff media type
//! returns the whole section. The gate recovers the omitted source patch
//! from that section instead of reporting "no complete text patch".

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{Value, json};

use super::lockfile_tests::{CannedReviewer, DualFetcher, NoopReviewer, pr_metadata, run_gate};
use super::*;

const LARGE: &str = "packages/contracts/src/lesson-plan.ts";
const SMALL: &str = "packages/contracts/src/index.ts";
const ADDED: &str = "packages/contracts/src/lesson-plan.test.ts";
const HUNKS: usize = 36;
const UNCHANGED: &str = "The PR's changes are unchanged after rebasing onto main.";

/// Where a head sits: its own merge base, and how far that base moved the
/// lines above each hunk.
struct Side<'a> {
    merge_base: &'a str,
    head: &'a str,
    line_shift: usize,
    /// Replaces the first added line of this hunk, so the PR's own
    /// contribution differs from the other side's.
    edited_hunk: Option<usize>,
}

fn large_hunks(side: &Side<'_>) -> String {
    let mut out = String::new();
    for hunk in 0..HUNKS {
        let old_start = 40 + hunk * 60;
        let new_start = old_start + side.line_shift;
        out.push_str(&format!(
            "@@ -{old_start},9 +{new_start},9 @@ export function step{hunk}(): Step {{\n"
        ));
        out.push_str("   const plan = base();\n   plan.open();\n");
        for line in 0..5 {
            out.push_str(&format!("-  plan.add(legacyStep({hunk}, {line}));\n"));
        }
        for line in 0..5 {
            if line == 0 && side.edited_hunk == Some(hunk) {
                out.push_str(&format!("+  plan.add(skippedStep({hunk}));\n"));
            } else {
                out.push_str(&format!("+  plan.add(step({hunk}, {line}, options));\n"));
            }
        }
        out.push_str("   plan.close();\n   return plan;\n");
    }
    out
}

const SMALL_PATCH: &str = "@@ -3 +3 @@\n-export * from './legacy-plan';\n+export * from './lesson-plan';";
const ADDED_PATCH: &str = "@@ -0,0 +1,2 @@\n+import { step0 } from './lesson-plan';\n+test('opens', () => step0());";

/// GitHub's JSON compare: inline patches for the small files, none for the
/// large one.
fn compare_json(side: &Side<'_>) -> Value {
    json!({
        "merge_base_commit": {"sha": side.merge_base},
        "files": [
            {"filename": SMALL, "status": "modified", "additions": 1, "deletions": 1, "patch": SMALL_PATCH},
            {
                "filename": LARGE,
                "status": "modified",
                "additions": HUNKS * 5,
                "deletions": HUNKS * 5,
                "sha": format!("blob-at-{}", side.head)
            },
            {"filename": ADDED, "status": "added", "additions": 2, "deletions": 0, "patch": ADDED_PATCH}
        ]
    })
}

/// The same comparison through the unified diff media type, which carries
/// every file in full.
fn compare_diff(side: &Side<'_>) -> String {
    format!(
        "diff --git a/{SMALL} b/{SMALL}\n\
index 1111111..2222222 100644\n\
--- a/{SMALL}\n\
+++ b/{SMALL}\n\
@@ -3 +3 @@\n\
-export * from './legacy-plan';\n\
+export * from './lesson-plan';\n\
diff --git a/{LARGE} b/{LARGE}\n\
index 3333333..{head} 100644\n\
--- a/{LARGE}\n\
+++ b/{LARGE}\n\
{hunks}\
diff --git a/{ADDED} b/{ADDED}\n\
new file mode 100644\n\
index 0000000..4444444\n\
--- /dev/null\n\
+++ b/{ADDED}\n\
@@ -0,0 +1,2 @@\n\
+import {{ step0 }} from './lesson-plan';\n\
+test('opens', () => step0());\n",
        head = side.head,
        hunks = large_hunks(side),
    )
}

/// The approved head sat on the stack parent's old tip; the repaired head sits
/// on its new tip, 17 lines further down the large file.
const APPROVED: Side<'static> = Side {
    merge_base: "stack-parent-before-rebase",
    head: "approved",
    line_shift: 0,
    edited_hunk: None,
};
const REPAIRED: Side<'static> = Side {
    merge_base: "stack-parent-after-rebase",
    head: "repaired",
    line_shift: 17,
    edited_hunk: None,
};

fn fetcher(approved: &Side<'_>, repaired: &Side<'_>, repaired_diff: String) -> DualFetcher {
    DualFetcher {
        metadata: pr_metadata(3),
        before: compare_json(approved),
        after: compare_json(repaired),
        diffs: HashMap::from([
            (
                (approved.merge_base.into(), approved.head.into()),
                compare_diff(approved),
            ),
            ((repaired.merge_base.into(), repaired.head.into()), repaired_diff),
        ]),
        diff_requests: Mutex::new(Vec::new()),
    }
}

async fn comparison(flag_enabled: bool, fetcher: &DualFetcher) -> source::RangeDiff {
    LiveRepairReview::new()
        .with_lockfile_verification_enabled(move || flag_enabled)
        .comparison_with(
            fetcher,
            "https://github.com/spinyfin/mono/pull/3839",
            "approved",
            "repaired",
        )
        .await
        .unwrap()
}

fn patch_of<'a>(diff: &'a source::PrDiff, path: &str) -> &'a source::FilePatch {
    diff.files.iter().find(|file| file.path == path).unwrap()
}

/// With generated-lockfile verification on or off, each head's omitted
/// source patch is recovered from its own unified diff, and an unchanged
/// contribution is recognised as unchanged after rebasing.
#[tokio::test]
async fn stacked_rebase_onto_a_new_base_recovers_the_omitted_source_patch() {
    for flag_enabled in [true, false] {
        let fetcher = fetcher(&APPROVED, &REPAIRED, compare_diff(&REPAIRED));
        let model = NoopReviewer::new();

        let verdict = run_gate(flag_enabled, &fetcher, None, &model).await.unwrap();

        assert_eq!(
            verdict,
            Decision::Equivalent(UNCHANGED.into()),
            "flag_enabled={flag_enabled}"
        );
        assert!(model.calls.lock().unwrap().is_empty());
        // Each head is diffed against its own merge base, never the other's.
        assert_eq!(
            *fetcher.diff_requests.lock().unwrap(),
            vec![
                (
                    "spinyfin/mono".to_owned(),
                    "stack-parent-before-rebase".to_owned(),
                    "approved".to_owned()
                ),
                (
                    "spinyfin/mono".to_owned(),
                    "stack-parent-after-rebase".to_owned(),
                    "repaired".to_owned()
                ),
            ],
            "flag_enabled={flag_enabled}"
        );
    }
}

/// The recovered patch is the whole change, hunk for hunk, and reads the same
/// on both heads once the moved line numbers are normalized away.
#[tokio::test]
async fn recovered_patch_is_complete_and_position_independent() {
    for flag_enabled in [true, false] {
        let fetcher = fetcher(&APPROVED, &REPAIRED, compare_diff(&REPAIRED));
        let result = comparison(flag_enabled, &fetcher).await;

        assert_eq!(result.before.merge_base, "stack-parent-before-rebase");
        assert_eq!(result.after.merge_base, "stack-parent-after-rebase");
        let before = patch_of(&result.before, LARGE);
        let after = patch_of(&result.after, LARGE);
        assert_eq!(before, after);
        assert_eq!(before.evidence.blob_sha, None);
        let lines: Vec<&str> = before.patch.lines().collect();
        assert_eq!(lines.iter().filter(|line| line.starts_with("@@")).count(), HUNKS);
        assert_eq!(lines.iter().filter(|line| line.starts_with('+')).count(), HUNKS * 5);
        assert_eq!(lines.iter().filter(|line| line.starts_with('-')).count(), HUNKS * 5);
        assert!(before.patch.contains("+  plan.add(step(35, 4, options));"));
        // The inline patches are untouched by the recovery.
        assert_eq!(patch_of(&result.before, SMALL), patch_of(&result.after, SMALL));
        assert_eq!(patch_of(&result.before, ADDED), patch_of(&result.after, ADDED));
    }
}

/// A recovered patch is evidence, not a pass: when the repair changed the
/// large file's contribution, the difference reaches the review with both
/// full patches, and the review's finding blocks the merge.
#[tokio::test]
async fn a_changed_large_source_file_still_reaches_the_review() {
    let changed = Side {
        edited_hunk: Some(20),
        ..REPAIRED
    };
    for flag_enabled in [true, false] {
        let fetcher = fetcher(&APPROVED, &changed, compare_diff(&changed));
        let model = CannedReviewer {
            reply: Reply {
                decision: Verdict::NeedsReview,
                verdict: "The repair replaced a lesson step with a skipped step.".into(),
                differences: vec![Difference {
                    file: LARGE.into(),
                    kind: DifferenceKind::BehaviorChange,
                    detail: "The repair replaced a lesson step with a skipped step.".into(),
                }],
                primary_concern: "`step20` no longer adds its first step.".into(),
                files: vec![LARGE.into()],
            },
            prompts: Mutex::new(Vec::new()),
        };

        let verdict = run_gate(flag_enabled, &fetcher, None, &model).await.unwrap();

        assert!(
            matches!(&verdict, Decision::StructuredNeedsReview(review)
            if review.summary.contains("skipped step")
                && review.items == vec![MergeRepairReviewItem {
                    file: LARGE.into(),
                    description: "The repair replaced a lesson step with a skipped step.".into(),
                }]),
            "flag_enabled={flag_enabled}: {verdict:?}"
        );
        let prompts = model.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("plan.add(skippedStep(20));"));
        assert!(prompts[0].contains("plan.add(step(20, 0, options));"));
    }
}

/// What cannot be recovered completely never passes for "no change": a
/// truncated unified diff, a changed file mode, and inconsistent line counts each
/// stop the merge for a person, on both flag settings.
#[tokio::test]
async fn unrecoverable_patches_fail_closed() {
    let model = NoopReviewer::new();
    for flag_enabled in [true, false] {
        // The diff stops one hunk short of the counts the inventory reports.
        let full = compare_diff(&REPAIRED);
        let last_hunk = full.rfind("@@ -2140,9 ").unwrap();
        let after_large = full.find(&format!("diff --git a/{ADDED}")).unwrap();
        let truncated = format!("{}{}", &full[..last_hunk], &full[after_large..]);
        let verdict = run_gate(flag_enabled, &fetcher(&APPROVED, &REPAIRED, truncated), None, &model)
            .await
            .unwrap();
        assert!(
            matches!(&verdict, Decision::NeedsReview(_)),
            "truncated, flag_enabled={flag_enabled}: {verdict:?}"
        );

        let mode_changed = full.replacen(
            &format!("diff --git a/{LARGE} b/{LARGE}\n"),
            &format!("diff --git a/{LARGE} b/{LARGE}\nold mode 100644\nnew mode 100755\n"),
            1,
        );
        let verdict = run_gate(flag_enabled, &fetcher(&APPROVED, &REPAIRED, mode_changed), None, &model)
            .await
            .unwrap();
        assert!(
            matches!(&verdict, Decision::NeedsReview(detail) if detail.contains("file mode changed")),
            "mode, flag_enabled={flag_enabled}: {verdict:?}"
        );

        // Zero counts contradict the nonempty text diff. Recovering the text
        // must validate those counts rather than treating the file as binary.
        let mut inconsistent_counts = fetcher(&APPROVED, &REPAIRED, compare_diff(&REPAIRED));
        for side in [&mut inconsistent_counts.before, &mut inconsistent_counts.after] {
            side["files"][1]["additions"] = json!(0);
            side["files"][1]["deletions"] = json!(0);
        }
        let verdict = run_gate(flag_enabled, &inconsistent_counts, None, &model)
            .await
            .unwrap();
        assert_eq!(
            verdict,
            Decision::NeedsReview("invalid or truncated unified patch".into()),
            "inconsistent counts, flag_enabled={flag_enabled}"
        );
    }
    assert!(model.calls.lock().unwrap().is_empty());
}
