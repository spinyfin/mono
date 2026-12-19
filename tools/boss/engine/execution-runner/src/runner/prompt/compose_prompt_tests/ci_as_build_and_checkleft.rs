//! Combined `ci_as_build` + `ci_as_checkleft` treatment: one coherent gate
//! when both apply to the same run.

use super::{
    ExecutionPromptParams, base_execution, chore_with_pr, chore_without_pr, compose_prompt_with_rules, design_task,
    revision_execution, revision_task_with_created_via, sample_conflict_attempt,
};
use crate::prose_vocabulary::assert_no_forbidden_prose;
use crate::work::{WorkExecution, WorkItem};
use boss_protocol::ExecutionKind;
use std::path::Path;

const PR: &str = "https://github.com/org/repo/pull/77";
const COMBINED_HEADING: &str = "## CI is your build and checkleft gate";
const BUILD_HEADING: &str = "## CI is your build (Bazel workspace with Buildkite CI)";
const CHECKLEFT_HEADING: &str = "## CI is your checkleft gate";
const CONTROL_BAZEL_GATE: &str = "## Pre-push build gate (Bazel workspace)";
const CONTROL_CONFLICT_GATE: &str = "merge correctness";
const CONTROL_FOOTPRINT_RECHECK: &str =
    "The cube push gate runs `checkleft run` for every revision push; do not run a separate pre-push pass.";
const TREATED_FOOTPRINT_RECHECK: &str =
    "before every push, compare the cumulative non-deleted file count from `jj diff --stat` against the PR base";
const UNCHANGED_LINT_GATE: &str = "The pre-push lint gate is unchanged: cube runs `checkleft run`";
const UNCHANGED_BUILD_GATE: &str = "The pre-push build and test gate is unchanged";

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(dir.path().join(".buildkite")).unwrap();
    std::fs::write(dir.path().join("CHECKS.yaml"), "checks: []\n").unwrap();
    dir
}

fn compose(execution: &WorkExecution, work_item: &WorkItem, workspace_path: &Path, ci_as_checkleft: bool) -> String {
    let conflict = crate::work::ConflictResolution {
        ..sample_conflict_attempt()
    };
    let is_conflict = matches!(work_item, WorkItem::Task(task) | WorkItem::Chore(task)
        if task.created_via.starts_with("merge-conflict:"));
    let templates = crate::pr_template::PrTemplateSet::default();
    let builder = ExecutionPromptParams::builder()
        .review_signal_checks(|_| &[])
        .execution(execution)
        .work_item(work_item)
        .workspace_path(workspace_path)
        .bazel_workspace(true)
        .run_done_proposals_seam_enabled(true)
        .pr_template_set(&templates)
        .ci_as_checkleft(ci_as_checkleft);
    compose_prompt_with_rules(if is_conflict {
        builder.conflict_attempt(&conflict).build()
    } else {
        builder.build()
    })
}

fn implementation_cases() -> Vec<(WorkExecution, WorkItem)> {
    let mut task = base_execution();
    task.kind = ExecutionKind::TaskImplementation;
    let chore = base_execution();
    let revision = revision_execution(PR);
    vec![
        (task, chore_without_pr()),
        (chore, chore_without_pr()),
        (revision, chore_with_pr(PR)),
    ]
}

fn conflict_case() -> (WorkExecution, WorkItem) {
    (
        revision_execution(PR),
        revision_task_with_created_via(None, "merge-conflict:crz_combined_01"),
    )
}

fn assert_combined_gate(label: &str, prompt: &str) {
    assert_eq!(
        prompt.matches(COMBINED_HEADING).count(),
        1,
        "{label}: combined heading once:\n{prompt}"
    );
    assert!(
        !prompt.contains(BUILD_HEADING),
        "{label}: must not also emit the build-only heading"
    );
    assert!(
        !prompt.contains(CHECKLEFT_HEADING),
        "{label}: must not also emit the checkleft-only heading"
    );
    assert!(
        !prompt.contains(CONTROL_BAZEL_GATE),
        "{label}: control build gate must go"
    );
    assert!(
        !prompt.contains(UNCHANGED_LINT_GATE),
        "{label}: must not keep the build-only lint-gate sentence"
    );
    assert!(
        !prompt.contains(UNCHANGED_BUILD_GATE),
        "{label}: must not keep the checkleft-only build-gate sentence"
    );
    assert!(
        !prompt.contains("you MUST run a clean local build and test"),
        "{label}: control requirement must go"
    );
    for wanted in [
        "check once with `gh pr checks <pr-number>`",
        "The run does not end at the push",
        "treat CI's checkleft results like local lint output",
        "individual checkleft checks locally",
        "Do not hold the push back for a local build or a pre-push `checkleft run`",
        "without a full local rebuild or a pre-push `checkleft run`",
        super::super::ci_as_build::RULES_FILE_NO_CI_WAIT_PHRASE,
        super::super::ci_as_build::RULES_FILE_AFTER_REBASE_PHRASE,
        "except a mechanical file-count refactor the target repo documents",
    ] {
        assert!(prompt.contains(wanted), "{label}: missing {wanted}");
    }
    assert_no_forbidden_prose(label, prompt);
}

#[test]
fn both_treatments_compose_one_combined_gate_for_implementation_and_revision_runs() {
    let dir = workspace();
    for (execution, work_item) in implementation_cases() {
        let prompt = compose(&execution, &work_item, dir.path(), true);
        let kind = execution.kind.clone();
        assert_combined_gate(&format!("{kind:?}"), &prompt);
        assert!(
            prompt.contains(TREATED_FOOTPRINT_RECHECK) == (kind == ExecutionKind::RevisionImplementation),
            "{kind:?}: combined must override the revision footprint check"
        );
        assert!(
            prompt.contains(CONTROL_FOOTPRINT_RECHECK) == (kind == ExecutionKind::RevisionImplementation),
            "{kind:?}: revision rules must remain present with the explicit CI override"
        );
    }
}

#[test]
fn both_treatments_compose_one_combined_gate_for_conflict_resolution() {
    let dir = workspace();
    let (execution, work_item) = conflict_case();
    let prompt = compose(&execution, &work_item, dir.path(), true);
    assert_combined_gate("conflict", &prompt);
    assert!(
        !prompt.contains(CONTROL_CONFLICT_GATE),
        "the merge-correctness local build must go"
    );
    assert!(
        prompt.contains(
            "the merge-correctness build and affected-test run you would otherwise do before pushing the resolution"
        ),
        "combined conflict gate must name the merge-correctness work it replaces"
    );
    assert!(
        prompt.contains("then push the resolution"),
        "combined conflict gate must tell the worker to push the resolution"
    );
    assert!(
        prompt.contains("CI is your build and checkleft gate"),
        "conflict Step C must point at the combined section"
    );
    assert!(
        !prompt.contains("run the full build and test gate before"),
        "treated conflict revisions must not be told to run the full gate"
    );
}

#[test]
fn design_runs_keep_the_checkleft_section_when_both_flags_are_on() {
    let dir = workspace();
    let mut design = base_execution();
    design.kind = ExecutionKind::ProjectDesign;
    let prompt = compose(&design, &design_task(), dir.path(), true);
    assert!(
        !prompt.contains(COMBINED_HEADING),
        "design never receives the build treatment section"
    );
    assert!(
        !prompt.contains(BUILD_HEADING),
        "design must not receive the build-only heading"
    );
    assert_eq!(
        prompt.matches(CHECKLEFT_HEADING).count(),
        1,
        "design still receives the checkleft-only section"
    );
}
