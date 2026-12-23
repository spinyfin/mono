//! Prompt composition tests for `review_fix_evidence_v1`: multi-file pinned
//! evidence, stale HEAD warnings, missing/untrusted evidence, non-review-finding
//! revision exclusions, and byte-for-byte control parity.

use super::*;
use boss_review_fix_brief::{
    AnchoredHunk, CheckOutcomeSummary, FileHunkEvidence, FileHunkState, HeadFreshness, PinnedFindingRef,
    ReviewFixEvidence, TargetOutcomeSummary, TestOutcomeEvidence,
};

const REVIEWED_SHA: &str = "2222222222222222222222222222222222222222";
const BASE_SHA: &str = "1111111111111111111111111111111111111111";
const MOVED_SHA: &str = "3333333333333333333333333333333333333333";

fn sample_review_fix_task() -> WorkItem {
    let mut item = revision_task_with_created_via(None, "pr_review:prp_verdict_1");
    if let WorkItem::Task(ref mut task) = item {
        task.description = "\
Automated PR review of PR #77 found 2 finding(s) requiring attention.
Address ALL findings before finalising this revision.

## HARD RULE: no punting — do the actual work

### [high] Unchecked slice indexing
**Finding id:** `C1`  
**Sources:** `claude-1`  
**File:** `src/cache.rs` (fn get_entry, ~L42)  
**Category:** correctness  
**Confidence:** high

FULL_DETAIL_BODY_C1_ONLY_ONCE

### [medium] Missing expiry check
**Finding id:** `C2`  
**Sources:** `codex-1`  
**File:** `src/evict.rs` (L10-L12)  
**Category:** tests  
**Confidence:** high

FULL_DETAIL_BODY_C2_ONLY_ONCE

**Review summary:** Two defects need fixes."
            .to_owned();
    }
    item
}

fn sample_evidence(freshness: HeadFreshness) -> ReviewFixEvidence {
    ReviewFixEvidence::builder()
        .reviewed_sha(REVIEWED_SHA)
        .merge_base_sha(BASE_SHA)
        .freshness(freshness)
        .findings(vec![
            PinnedFindingRef::builder()
                .label("C1")
                .severity("high")
                .category("correctness")
                .file("src/cache.rs")
                .location("fn get_entry, ~L42")
                .title("Unchecked slice indexing")
                .build(),
            PinnedFindingRef::builder()
                .label("C2")
                .severity("medium")
                .category("tests")
                .file("src/evict.rs")
                .location("L10-L12")
                .title("Missing expiry check")
                .build(),
        ])
        .files(vec![
            FileHunkEvidence::builder()
                .path("src/cache.rs")
                .finding_labels(vec!["C1".into()])
                .state(FileHunkState::Available {
                    hunks: vec![
                        AnchoredHunk::builder()
                            .anchor_label("reviewed commit L40-L43")
                            .numbered_diff("@@ -40,2 +40,3 @@ fn get_entry\n   40 |  fn get_entry() {\n   41 | +    let x = 1;\n   42 |  }")
                            .build(),
                    ],
                    outside_hunks_note: None,
                })
                .build(),
            FileHunkEvidence::builder()
                .path("src/evict.rs")
                .finding_labels(vec!["C2".into()])
                .state(FileHunkState::Available {
                    hunks: vec![
                        AnchoredHunk::builder()
                            .anchor_label("reviewed commit L10-L12")
                            .numbered_diff("@@ -10,2 +10,2 @@ fn is_expired\n    - | -    now >= deadline\n   10 | +    now > deadline")
                            .build(),
                    ],
                    outside_hunks_note: None,
                })
                .build(),
        ])
        .test_outcomes(TestOutcomeEvidence::Recorded {
            overall_state: "fail".into(),
            failing_checks: vec![
                CheckOutcomeSummary::builder()
                    .name("buildkite/mono/bazel-test")
                    .status("FAILURE")
                    .build(),
            ],
            pending_checks: Vec::new(),
            passed_check_count: 3,
            failing_targets: vec![
                TargetOutcomeSummary::builder()
                    .label("//src:cache_test")
                    .status("FAIL")
                    .build(),
            ],
            untrusted_note: None,
        })
        .build()
}

#[test]
fn control_and_disabled_paths_are_byte_for_byte_identical_to_baseline() {
    let work_item = sample_review_fix_task();
    let execution = revision_execution("https://github.com/org/repo/pull/77");
    let evidence = sample_evidence(HeadFreshness::Current);

    let baseline = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .review_finding_ids(vec!["C1".into(), "C2".into()])
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );

    let control_with_evidence_present = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .review_fix_evidence_v1(false)
            .review_fix_evidence(&evidence)
            .review_finding_ids(vec!["C1".into(), "C2".into()])
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );

    assert_eq!(
        baseline, control_with_evidence_present,
        "control / disabled path must be byte-for-byte unchanged even when evidence is supplied"
    );
    assert!(!baseline.contains("## Pinned review-fix evidence"));
}

#[test]
fn non_review_finding_revisions_never_render_pinned_review_evidence() {
    let execution = revision_execution("https://github.com/org/repo/pull/77");
    let evidence = sample_evidence(HeadFreshness::Current);

    for created_via in [
        "ci-fix:crm_1",
        "merge-conflict:crz_1",
        "pr_review:post_merge:prp_1",
        "guide-comment:gc_1",
        "cli",
    ] {
        let work_item = revision_task_with_created_via(None, created_via);
        let control = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&work_item)
                .workspace_path(std::path::Path::new("/tmp/workspace"))
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .build(),
        );
        let treated = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&work_item)
                .workspace_path(std::path::Path::new("/tmp/workspace"))
                .review_fix_evidence_v1(true)
                .review_fix_evidence(&evidence)
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .build(),
        );
        assert_eq!(
            control, treated,
            "non-review-finding revision ({created_via}) must remain byte-for-byte unchanged"
        );
    }
}

#[test]
fn treated_review_finding_revision_renders_multi_file_evidence_without_duplicating_findings() {
    let work_item = sample_review_fix_task();
    let execution = revision_execution("https://github.com/org/repo/pull/77");
    let evidence = sample_evidence(HeadFreshness::Current);

    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .review_fix_evidence_v1(true)
            .review_fix_evidence(&evidence)
            .review_finding_ids(vec!["C1".into(), "C2".into()])
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );

    assert!(prompt.contains("## Pinned review-fix evidence"), "{prompt}");
    assert!(prompt.contains(REVIEWED_SHA), "{prompt}");
    assert!(prompt.contains("**HEAD status:** current"), "{prompt}");
    assert!(prompt.contains("`src/cache.rs` (findings: `C1`)"), "{prompt}");
    assert!(prompt.contains("`src/evict.rs` (findings: `C2`)"), "{prompt}");
    assert!(prompt.contains("reviewed commit L40-L43"), "{prompt}");
    assert!(prompt.contains("`//src:cache_test` (FAIL)"), "{prompt}");
    // Full finding bodies appear once (in Task description) and are never duplicated.
    assert_eq!(prompt.matches("FULL_DETAIL_BODY_C1_ONLY_ONCE").count(), 1, "{prompt}");
    assert_eq!(prompt.matches("FULL_DETAIL_BODY_C2_ONLY_ONCE").count(), 1, "{prompt}");
    // Review outcomes gate and full instructions remain preserved.
    assert!(prompt.contains("propose review-outcomes"), "{prompt}");
    assert!(prompt.contains("## HARD RULE: no punting"), "{prompt}");
    for hidden in ["treatment", "control arm", "review_fix_evidence_v1"] {
        assert!(!prompt.contains(hidden), "prompt must not name {hidden}:\n{prompt}");
    }
}

#[test]
fn treated_review_finding_revision_distinguishes_stale_head_and_missing_sub_evidence() {
    let work_item = sample_review_fix_task();
    let execution = revision_execution("https://github.com/org/repo/pull/77");
    let mut evidence = sample_evidence(HeadFreshness::StaleMoved {
        current_head: MOVED_SHA.into(),
        recovered_local_work: false,
    });
    evidence.files[1].state = FileHunkState::Unavailable {
        reason: "no patch recorded for file".into(),
    };
    evidence.test_outcomes = TestOutcomeEvidence::Unavailable {
        reason: "no CI/test observation recorded for reviewed commit".into(),
    };

    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .review_fix_evidence_v1(true)
            .review_fix_evidence(&evidence)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );

    assert!(prompt.contains("**STALE (HEAD MOVED)**"), "{prompt}");
    assert!(prompt.contains(MOVED_SHA), "{prompt}");
    assert!(prompt.contains("STALE — historical lines only"), "{prompt}");
    assert!(
        prompt.contains("`src/evict.rs` (findings: `C2`): **diff hunks unavailable**"),
        "{prompt}"
    );
    assert!(
        prompt.contains("**Unavailable:** no CI/test observation recorded for reviewed commit"),
        "{prompt}"
    );
}
