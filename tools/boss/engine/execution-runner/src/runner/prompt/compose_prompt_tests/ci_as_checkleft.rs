//! The `ci_as_checkleft` treatment: CI's checkleft step replaces the pre-push
//! `checkleft run` gate for Standard worker runs in eligible local repos.

use super::{
    ExecutionPromptParams, base_execution, chore_with_pr, chore_without_pr, compose_prompt_with_rules, design_task,
    revision_execution, revision_task_with_created_via, sample_conflict_attempt,
};
use crate::prose_vocabulary::assert_no_forbidden_prose;
use crate::work::{WorkExecution, WorkItem};
use boss_protocol::ExecutionKind;
use std::path::Path;

const PR: &str = "https://github.com/org/repo/pull/77";
const HEADING: &str = "## CI is your checkleft gate";
const CONTROL_BAZEL_GATE: &str = "## Pre-push build gate (Bazel workspace)";
const CONTROL_FOOTPRINT_RECHECK: &str =
    "The cube push gate runs `checkleft run` for every revision push; do not run a separate pre-push pass.";
const TREATED_FOOTPRINT_RECHECK: &str =
    "before every push, compare the cumulative non-deleted file count from `jj diff --stat` against the PR base";

fn workspace(buildkite: bool, checks_file: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("MODULE.bazel"), "").unwrap();
    if buildkite {
        std::fs::create_dir(dir.path().join(".buildkite")).unwrap();
    }
    if let Some(name) = checks_file {
        std::fs::write(dir.path().join(name), "checks: []\n").unwrap();
    }
    dir
}

fn compose(
    execution: &WorkExecution,
    work_item: &WorkItem,
    workspace_path: &Path,
    ci_as_checkleft: bool,
    remote_workspace: bool,
) -> String {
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
        .bazel_workspace(workspace_path.join("MODULE.bazel").exists())
        .remote_workspace(remote_workspace)
        .run_done_proposals_seam_enabled(true)
        .pr_template_set(&templates)
        .ci_as_checkleft(ci_as_checkleft);
    compose_prompt_with_rules(if is_conflict {
        builder.conflict_attempt(&conflict).build()
    } else {
        builder.build()
    })
}

#[test]
fn control_arm_omits_ci_as_checkleft_section_and_keeps_footprint_recheck() {
    let ws = workspace(true, Some("CHECKS.yaml"));
    for (exec, item) in [
        (base_execution(), chore_without_pr()),
        (revision_execution(PR), chore_with_pr(PR)),
    ] {
        let prompt = compose(&exec, &item, ws.path(), false, false);
        assert!(
            !prompt.contains(HEADING),
            "control must omit treated section:\n{prompt}"
        );
        assert!(
            !prompt.contains(TREATED_FOOTPRINT_RECHECK),
            "control must omit CI footprint override:\n{prompt}"
        );
        assert_eq!(
            prompt.contains(CONTROL_FOOTPRINT_RECHECK),
            exec.kind == ExecutionKind::RevisionImplementation,
            "control must retain the revision checkleft rule"
        );
    }
}

#[test]
fn treated_standard_runs_combine_checkleft_with_the_default_ci_build_workflow() {
    for checks_file in ["CHECKS.yaml", "CHECKS.toml"] {
        let ws = workspace(true, Some(checks_file));
        let mut task_exec = base_execution();
        task_exec.kind = ExecutionKind::TaskImplementation;
        let chore_exec = base_execution();
        let revision_exec = revision_execution(PR);
        let conflict_item = revision_task_with_created_via(None, "merge-conflict:crz_chk_01");
        let mut design_exec = base_execution();
        design_exec.kind = ExecutionKind::ProjectDesign;

        for (label, exec, item, expects_ci_build) in [
            ("task", task_exec, chore_without_pr(), true),
            ("chore", chore_exec, chore_without_pr(), true),
            ("revision", revision_exec.clone(), chore_with_pr(PR), true),
            ("conflict", revision_exec, conflict_item, true),
            ("design", design_exec, design_task(), false),
        ] {
            let prompt = compose(&exec, &item, ws.path(), true, false);
            assert_eq!(
                prompt
                    .matches(if expects_ci_build {
                        "## CI is your build and checkleft gate"
                    } else {
                        HEADING
                    })
                    .count(),
                1,
                "{label} ({checks_file}): treated prompt must include heading once"
            );
            assert!(
                prompt.contains("check once with `gh pr checks <pr-number>`") && !prompt.contains("--watch"),
                "{label}: treated prompt must instruct waiting on CI in the same run"
            );
            assert!(
                prompt
                    .to_lowercase()
                    .contains("treat ci's checkleft results like local lint output"),
                "{label}: treated prompt must instruct treating CI checkleft output as lint"
            );
            assert!(
                prompt.contains("individual checkleft checks locally"),
                "{label}: treated prompt must allow running individual checks locally while fixing"
            );
            assert!(
                prompt.contains(super::super::ci_as_build::RULES_FILE_NO_CI_WAIT_PHRASE),
                "{label}: treated prompt must quote and supersede the rules file no-CI-wait sentence"
            );
            assert_eq!(
                prompt.contains(TREATED_FOOTPRINT_RECHECK),
                exec.kind == ExecutionKind::RevisionImplementation,
                "{label}: CI footprint override must apply to revisions"
            );
            assert!(
                prompt.contains(CONTROL_FOOTPRINT_RECHECK) == (exec.kind == ExecutionKind::RevisionImplementation),
                "{label}: revision rules must remain present with the explicit CI override"
            );
            if expects_ci_build {
                assert!(
                    !prompt.contains(CONTROL_BAZEL_GATE),
                    "{label}: eligible CI-build workers must not receive the local build gate"
                );
            }
            assert_no_forbidden_prose(label, &prompt);
        }
    }
}

#[test]
fn non_bazel_repositories_keep_the_checkleft_only_workflow() {
    let ws = workspace(true, Some("CHECKS.yaml"));
    std::fs::remove_file(ws.path().join("MODULE.bazel")).unwrap();
    let prompt = compose(&base_execution(), &chore_without_pr(), ws.path(), true, false);
    assert_eq!(prompt.matches(HEADING).count(), 1);
    assert!(!prompt.contains("## CI is your build"));
    assert!(prompt.contains("The pre-push build and test gate is unchanged"));
}

#[test]
fn ineligible_repos_remote_workspaces_and_non_standard_kinds_keep_control_prompt() {
    let eligible = workspace(true, Some("CHECKS.yaml"));
    let no_buildkite = workspace(false, Some("CHECKS.yaml"));
    let no_checks = workspace(true, None);
    let exec = base_execution();
    let item = chore_without_pr();

    // Missing Buildkite or missing CHECKS.* fails closed to exact control text.
    for dir in [no_buildkite.path(), no_checks.path()] {
        let control = compose(&exec, &item, dir, false, false);
        let treated = compose(&exec, &item, dir, true, false);
        assert_eq!(treated, control);
        assert!(!treated.contains(HEADING));
    }

    // Remote workspaces fail closed.
    let remote_control = compose(&exec, &item, eligible.path(), false, true);
    let remote_treated = compose(&exec, &item, eligible.path(), true, true);
    assert_eq!(remote_treated, remote_control);
    assert!(!remote_treated.contains(HEADING));

    // Non-Standard kinds and CiRemediation never get the treatment section.
    for kind in [
        ExecutionKind::PrReview,
        ExecutionKind::AutomationTriage,
        ExecutionKind::AnswerAgent,
        ExecutionKind::PrReviewGuide,
        ExecutionKind::Progression,
        ExecutionKind::CiRemediation,
    ] {
        let mut non_standard = base_execution();
        non_standard.kind = kind.clone();
        let control = compose(&non_standard, &item, eligible.path(), false, false);
        let treated = compose(&non_standard, &item, eligible.path(), true, false);
        assert_eq!(treated, control, "{kind:?} must keep control prompt byte-for-byte");
        assert!(!treated.contains(HEADING), "{kind:?}");
    }
}

#[test]
fn revision_footprint_override_coexists_with_standard_rules_for_both_build_systems() {
    let ws = workspace(true, Some("CHECKS.yaml"));
    let execution = revision_execution(PR);
    let item = chore_with_pr(PR);
    let templates = crate::pr_template::PrTemplateSet::default();
    for bazel in [false, true] {
        let marker = ws.path().join("MODULE.bazel");
        if bazel {
            std::fs::write(&marker, "").unwrap();
        } else {
            std::fs::remove_file(&marker).unwrap();
        }
        for seam in [false, true] {
            for treated in [false, true] {
                let prompt = super::compose_prompt_with_rules(
                    ExecutionPromptParams::builder()
                        .review_signal_checks(|_| &[])
                        .execution(&execution)
                        .work_item(&item)
                        .workspace_path(ws.path())
                        .bazel_workspace(bazel)
                        .worker_terminal_protocol(crate::worker_setup::WorkerTerminalProtocol::Normal)
                        .run_done_proposals_seam_enabled(seam)
                        .pr_template_set(&templates)
                        .ci_as_checkleft(treated)
                        .build(),
                );
                assert_eq!(prompt.contains(TREATED_FOOTPRINT_RECHECK), treated);
                assert!(prompt.contains(CONTROL_FOOTPRINT_RECHECK));
            }
        }
    }
}
